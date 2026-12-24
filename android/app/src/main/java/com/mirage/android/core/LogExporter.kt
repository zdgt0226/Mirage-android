package com.mirage.android.core

import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.Uri
import android.os.Build
import android.os.Process
import androidx.core.content.FileProvider
import com.mirage.android.BuildConfig
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

/**
 * 诊断日志与系统度量导出管理器。
 * 具备高等级的隐私安全与脱敏体系 (解决 AI 审计 S1/S3 纰漏)：
 * 1. 节点 URI 全字段脱敏 (掩码密码、服务器 IP、端口及 SNI 伪装域名)；
 * 2. 诊断包中的活跃连接与规则命中历史进行域名脱敏 (如 g*****.com)，杜绝浏览隐私泄露；
 * 3. 词边界防护，避免正则误伤正常日志；
 * 4. 汇聚 Native/Kotlin 日志、系统环境与度量快照，生成一键诊断包 (.zip)。
 */
object LogExporter {

    // 匹配 mirage:// 完整 URI token (至空白/引号/尖括号为止); 逐字段结构化解析由 redactMirageUri 完成。
    // 旧正则无法处理密码含 : 或 @ 的合法 URI、IPv6 authority 与 #fragment, 已废弃。
    private val MIRAGE_URI_TOKEN_REGEX = Regex("mirage://[^\\s\"'<>]+")
    // 匹配特定敏感字段 (带词边界)
    private val TOKEN_REGEX = Regex("\\b(?i)(password|token|bearer|key|secret)\\b\\s*[:=]\\s*['\"]?([^'\"\\s,]+)['\"]?")
    // 匹配日志中独立出现的 sni 参数
    private val SNI_PARAM_REGEX = Regex("(?i)sni=([^&\\s,\"']+)")
    // 匹配日志中独立出现的 server= 参数
    private val SERVER_PARAM_REGEX = Regex("(?i)server=([^&\\s,\"']+)")
    // 纯十六进制+点+冒号形态 (判定 IPv6 字面量用), 避免把 example.com:443 这类 host:port 复合串误判成 IPv6
    private val IPV6_LIKE_REGEX = Regex("[0-9a-fA-F:.]+")
    // IPv4 CIDR (如 203.0.113.0/24)
    private val IPV4_CIDR_REGEX = Regex("^\\d{1,3}\\.\\d{1,3}\\.\\d{1,3}\\.\\d{1,3}/\\d{1,3}$")
    // 纯数字端口尾巴 (如 ":443")
    private val PORT_TAIL_REGEX = Regex("^:[0-9]{1,5}$")
    // mirage:// URI 内的敏感 query 键: sni 走主机掩码外, 其余整值掩码
    private val SENSITIVE_QUERY_KEYS = setOf("password", "token", "secret", "key", "auth", "psk")
    // fail-closed 占位: 解析失败绝不回吐原文 (原文含访问域名/凭据/节点名)
    private const val REDACTED_URI_PLACEHOLDER = "mirage://<redacted>"
    private const val RULE_HITS_REDACTION_FAILED = """[{"error":"redaction_failed"}]"""
    private const val CONNECTIONS_REDACTION_FAILED = """[{"error":"redaction_failed"}]"""

    /**
     * 对域名或主机进行部分掩码 (如 google.com -> g*****.com)。
     * 支持 IPv4、域名与 IPv6 字面量 (含/不含外层方括号):
     * IPv6 只保留首段、其余替换为 `:****`, 杜绝泄露地址后半段。
     */
    fun maskHost(host: String): String {
        if (host.isBlank()) return host
        val bracketed = host.startsWith("[") && host.endsWith("]")
        val bare = if (bracketed) host.removePrefix("[").removeSuffix("]") else host
        // IPv6 字面量: 须为纯十六进制+冒号形态且至少两个冒号,
        // 避免把 host:port 复合串 (仅一个冒号) 误判成 IPv6 而把整个域名当「首段」放行
        if (bare.contains(':') && bare.count { it == ':' } >= 2 && IPV6_LIKE_REGEX.matches(bare)) {
            val first = bare.substringBefore(":")
            val masked = (if (first.isNotEmpty()) first else "***") + ":****"
            return if (bracketed) "[$masked]" else masked
        }
        // 如果是 IPv4 地址
        if (host.matches(Regex("^\\d{1,3}\\.\\d{1,3}\\.\\d{1,3}\\.\\d{1,3}$"))) {
            val parts = host.split(".")
            return "${parts[0]}.${parts[1]}.*.*"
        }
        val dotIdx = host.lastIndexOf('.')
        if (dotIdx > 0) {
            val name = host.substring(0, dotIdx)
            val tld = host.substring(dotIdx)
            val maskedName = if (name.length > 2) {
                name.first() + "*****" + name.last()
            } else {
                "***"
            }
            return maskedName + tld
        }
        return if (host.length > 2) host.first() + "***" + host.last() else "***"
    }

    /**
     * 对 target 字符串 (如 domain.com:443) 进行脱敏。
     * 覆盖内核侧产生的三种形态:
     * 1. 方括号 IPv6: `[2001:db8::1]:443` -> `[2001:****]:443`, `[2001:db8::1]` -> `[2001:****]`;
     * 2. Rust `format!("{}:{}", ip, port)` 拼出的裸 IPv6+端口 (多个冒号、尾段为数字端口):
     *    `2001:db8::1:443` -> `2001:****:443`; 无端口的裸 IPv6 走 [maskHost] -> `2001:****`;
     * 3. 常规 `host:port` (单个冒号) 与裸 host 保持原行为。
     */
    fun maskTarget(target: String): String {
        if (target.isBlank()) return target
        // 方括号 IPv6 字面量: [addr] 或 [addr]:port
        if (target.startsWith("[")) {
            val close = target.indexOf("]")
            if (close > 0) {
                val hostPart = target.substring(0, close + 1)
                val tail = target.substring(close + 1)
                // 仅当尾巴是合法纯数字端口时保留其结构, 否则连同残段一起丢弃 (fail-safe)
                return maskHost(hostPart) + if (PORT_TAIL_REGEX.matches(tail)) tail else ""
            }
            // 方括号畸形 (无闭括号): 落入下方通用分支, 绝不原样回吐
        }
        val colonCount = target.count { it == ':' }
        if (colonCount == 0) return maskHost(target)
        if (colonCount == 1) {
            val idx = target.indexOf(":")
            return maskHost(target.substring(0, idx)) + target.substring(idx)
        }
        // 多个冒号: 裸 IPv6, 或 Rust format!("{}:{}", ip, port) 拼出的裸 IPv6+端口 (无括号)。
        // 冒号数 >= 4 且尾段为 1..65535 数字端口时才拆出端口; 否则整体按裸 IPv6 字面量走
        // [maskHost] (如 2001:db8::1 -> 2001:****)。IPv6 与端口的拼接本身存在歧义
        // (内核无括号格式所致), 但两种解释下输出都只暴露首段, 不泄露后半地址。
        val lastColon = target.lastIndexOf(":")
        val lastSeg = target.substring(lastColon + 1)
        val port = lastSeg.toIntOrNull()
        if (colonCount >= 4 && port != null && port in 1..65535) {
            return maskHost(target.substring(0, lastColon)) + ":" + port
        }
        return maskHost(target)
    }

    /** 对日志内容进行全方位隐私脱敏处理 (密码、服务器 IP、SNI、Token 自动掩码)。 */
    fun sanitize(raw: String): String {
        // 1. 脱敏完整 mirage:// URI (结构化解析: 凭据/authority/端口/SNI/fragment 全链路 fail-closed)
        var s = MIRAGE_URI_TOKEN_REGEX.replace(raw) { match ->
            redactMirageUri(match.value)
        }

        // 2. 脱敏独立 server=
        s = SERVER_PARAM_REGEX.replace(s) { match ->
            "server=" + maskTarget(match.groupValues[1])
        }

        // 3. 脱敏独立 sni=
        s = SNI_PARAM_REGEX.replace(s) { match ->
            "sni=" + maskHost(match.groupValues[1])
        }

        // 4. 脱敏常见 Token/Password/Key
        s = TOKEN_REGEX.replace(s) { match ->
            val key = match.groupValues[1]
            "$key=********"
        }

        return s
    }

    /**
     * 结构化脱敏单个 mirage:// URI token。
     *
     * 与旧正则的粗糙整串替换不同, 这里逐字段解析:
     * - 先剥 `#fragment` (锚点可含节点名或口令, 绝不进日志);
     * - 按**最后一个** `@` 拆分凭据与 hostPortQueryFrag (兼容密码中含字面 `:` 或 `@` 的合法 URI);
     * - authority 主机走 [maskHost], 端口掩码为 `:***`;
     * - query 中 `sni=` 走 [maskHost], 常见敏感 query 键整值掩码。
     *
     * 解析不出合法 host 时 **fail-closed** 返回 `mirage://<redacted>`, 绝不把原文留进日志。
     */
    private fun redactMirageUri(token: String): String {
        // 先剥 scheme 并按最后一个 `@` 拆分凭据与 hostPortQueryFrag (与 Node.splitUriParts /
        // Rust NodeUri::parse 一致): 密码允许含字面 `#` / `?` / `:` / `@`, 绝不可先截 `#`
        // 否则会把密码前段当 host 掩码输出导致口令片段泄露。
        val withoutScheme = token.removePrefix("mirage://")
        val atIdx = withoutScheme.lastIndexOf("@")
        val afterCred = if (atIdx >= 0) withoutScheme.substring(atIdx + 1) else withoutScheme
        // 仅在 host 段剥离 fragment: 防 #SecretTag 泄露节点名或密码
        val hostPortQuery = afterCred.substringBefore("#")
        val qIdx = hostPortQuery.indexOf("?")
        val authority = if (qIdx >= 0) hostPortQuery.substring(0, qIdx) else hostPortQuery
        val query = if (qIdx >= 0) hostPortQuery.substring(qIdx + 1) else ""

        val maskedAuthority = maskUriAuthority(authority) ?: return REDACTED_URI_PLACEHOLDER
        val maskedQuery = if (query.isEmpty()) "" else "?" + query.split("&").joinToString("&") { pair ->
            val eq = pair.indexOf("=")
            if (eq <= 0) {
                pair
            } else {
                val key = pair.substring(0, eq)
                val value = pair.substring(eq + 1)
                when {
                    key.equals("sni", ignoreCase = true) -> "sni=" + maskHost(value)
                    SENSITIVE_QUERY_KEYS.any { key.equals(it, ignoreCase = true) } -> "$key=********"
                    else -> pair
                }
            }
        }
        val credPart = if (atIdx >= 0) "***@" else ""
        return "mirage://$credPart$maskedAuthority$maskedQuery"
    }

    /** 解析并掩码 mirage:// URI 的 authority 段; 解析不出合法 host 时返回 null (调用方 fail-closed)。 */
    private fun maskUriAuthority(authority: String): String? {
        if (authority.isEmpty()) return null
        // [IPv6]:port 或 [IPv6]
        if (authority.startsWith("[")) {
            val close = authority.indexOf("]")
            if (close <= 1) return null
            val host = authority.substring(0, close + 1)
            val tail = authority.substring(close + 1)
            if (tail.isNotEmpty() && !PORT_TAIL_REGEX.matches(tail)) return null
            return maskHost(host) + if (tail.isEmpty()) "" else ":***"
        }
        // host:port 或裸 IPv6 (多冒号): 按最后一个冒号拆分, 与 Node 的解析口径一致
        if (authority.contains(":")) {
            val idx = authority.lastIndexOf(":")
            val host = authority.substring(0, idx)
            if (host.isEmpty()) return null
            return maskHost(host) + ":***"
        }
        // 裸 host
        return maskHost(authority)
    }

    /** 脱敏活跃连接 JSON 快照中的访问目标。解析失败 fail-closed, 绝不回吐原文。 */
    internal fun sanitizeConnectionsJson(jsonStr: String): String {
        return runCatching {
            val array = JSONArray(jsonStr)
            for (i in 0 until array.length()) {
                val obj = array.getJSONObject(i)
                val target = obj.optString("target", "")
                if (target.isNotEmpty()) {
                    obj.put("target", maskTarget(target))
                }
            }
            array.toString(2)
        }.getOrDefault(CONNECTIONS_REDACTION_FAILED)
    }

    /**
     * 脱敏规则命中统计 JSON 中的目标 pattern。
     *
     * 内核 `get_rule_hits()` 现行返回 **JSON 数组**:
     * `[{"kind":"DOMAIN-SUFFIX","pattern":"example.com","action":"proxy","hits":N}, ...]`。
     * 数组形态只掩码 `pattern` 字段 (域名/IPv4/IPv6/CIDR), 保留结构与其余字段;
     * 兼容旧 `{"pattern": hits}` 对象形态 (对 key 做同样掩码)。
     *
     * **fail-closed**: 任何解析失败返回固定占位, 绝不回吐原文 ——
     * 规则 pattern 含用户访问域名, 失败回原文等同泄露浏览历史。
     */
    internal fun sanitizeRuleHitsJson(jsonStr: String): String {
        val trimmed = jsonStr.trim()
        return runCatching {
            if (trimmed.startsWith("[")) {
                val array = JSONArray(trimmed)
                val out = JSONArray()
                for (i in 0 until array.length()) {
                    val obj = array.getJSONObject(i)
                    val item = JSONObject()
                    val keys = obj.keys()
                    while (keys.hasNext()) {
                        val k = keys.next()
                        val v = obj.get(k)
                        item.put(k, if (k == "pattern" && v is String) maskRulePattern(v) else v)
                    }
                    out.put(item)
                }
                out.toString(2)
            } else {
                // 旧对象形态兼容: key 即 pattern, value 为命中数
                val obj = JSONObject(trimmed)
                val out = JSONObject()
                val keys = obj.keys()
                while (keys.hasNext()) {
                    val k = keys.next()
                    out.put(maskRulePattern(k), obj.getLong(k))
                }
                out.toString(2)
            }
        }.getOrDefault(RULE_HITS_REDACTION_FAILED)
    }

    /** 掩码单个规则 pattern: IPv4 CIDR 保留前两段与前缀长度, 其余走 [maskHost] (含 host:port 兼容)。 */
    private fun maskRulePattern(pattern: String): String {
        if (pattern.isBlank()) return pattern
        // IPv4 CIDR: 203.0.113.0/24 -> 203.0.*.*/24
        if (IPV4_CIDR_REGEX.matches(pattern)) {
            val slash = pattern.indexOf('/')
            val parts = pattern.substring(0, slash).split(".")
            return "${parts[0]}.${parts[1]}.*.*/${pattern.substring(slash + 1)}"
        }
        // IPv6 CIDR: 剥掉前缀长度后走 maskHost 只留首段 (2001:db8::/32 -> 2001:****)
        val v6Slash = pattern.indexOf('/')
        if (v6Slash > 0 && pattern.substring(0, v6Slash).contains(':')) {
            return maskHost(pattern.substring(0, v6Slash))
        }
        // host:port (仅一个冒号且尾段为纯数字): 只掩主机, 保留端口结构
        if (pattern.count { it == ':' } == 1) {
            val idx = pattern.indexOf(':')
            if (idx > 0 && pattern.substring(idx + 1).toIntOrNull() != null) {
                return maskHost(pattern.substring(0, idx)) + pattern.substring(idx)
            }
        }
        return maskHost(pattern)
    }

    /** 默认日志文件名 (SAF 保存入口用)。 */
    fun defaultLogFileName(): String =
        "mirage_log_${SimpleDateFormat("yyyyMMdd_HHmmss", Locale.US).format(Date())}.log"

    /**
     * 汇聚可见日志并逐行脱敏。
     *
     * 优先经 AIDL 拉取 `:core` 进程的内存日志; 若为空 (如 VPN 已停止且 `:core` 已解绑),
     * 回退读取落盘的 `filesDir/core.log`。再与 UI 进程的 [LogStore] 合并,
     * 保留顺序去重、过滤空行后逐行 [sanitize]。
     */
    fun collectSanitizedLogs(context: Context): String {
        val coreLogs = runCatching { CoreController.recentLogs().toList() }
            .getOrDefault(emptyList())
            .ifEmpty {
                val persisted = File(context.filesDir, "core.log")
                if (persisted.exists() && persisted.canRead()) {
                    runCatching { persisted.readLines() }.getOrDefault(emptyList())
                } else {
                    emptyList()
                }
            }
        return (LogStore.all() + coreLogs)
            .filter { it.isNotBlank() }
            .distinct()
            .map { sanitize(it) }
            .joinToString("\n")
    }

    /** 将脱敏后的纯文本日志写入用户经 SAF 选择的目标 Uri。 */
    suspend fun savePlainLogToUri(context: Context, destUri: Uri): Boolean = withContext(Dispatchers.IO) {
        runCatching {
            context.contentResolver.openOutputStream(destUri)?.use { out ->
                out.write(collectSanitizedLogs(context).toByteArray(Charsets.UTF_8))
            } != null
        }.getOrDefault(false)
    }

    /** 收集当前运行环境系统信息 JSON。 */
    fun collectSystemInfo(context: Context): String {
        val cm = context.getSystemService(Context.CONNECTIVITY_SERVICE) as? ConnectivityManager
        val activeNetwork = cm?.activeNetwork
        val caps = cm?.getNetworkCapabilities(activeNetwork)
        val netType = when {
            caps == null -> "None/Disconnected"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "Wi-Fi"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "Cellular (Mobile Data)"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "Ethernet"
            caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> "VPN Active"
            else -> "Other"
        }

        val json = JSONObject()
        val dev = JSONObject()
        dev.put("manufacturer", Build.MANUFACTURER)
        dev.put("model", Build.MODEL)
        dev.put("device", Build.DEVICE)
        dev.put("product", Build.PRODUCT)
        dev.put("brand", Build.BRAND)
        dev.put("supported_abis", Build.SUPPORTED_ABIS.joinToString(","))
        json.put("device", dev)

        val os = JSONObject()
        os.put("release", Build.VERSION.RELEASE)
        os.put("sdk_int", Build.VERSION.SDK_INT)
        os.put("display_build", Build.DISPLAY)
        os.put("fingerprint", Build.FINGERPRINT)
        json.put("os", os)

        val app = JSONObject()
        app.put("app_id", BuildConfig.APPLICATION_ID)
        app.put("version_name", BuildConfig.VERSION_NAME)
        app.put("version_code", BuildConfig.VERSION_CODE)
        app.put("build_type", BuildConfig.BUILD_TYPE)
        app.put("build_time", BuildConfig.BUILD_TIME)
        app.put("build_tag", BuildConfig.BUILD_TAG)
        json.put("app", app)

        val runtime = JSONObject()
        runtime.put("main_pid", Process.myPid())
        runtime.put("network_type", netType)
        runtime.put("is_running", CoreController.isRunning())
        runtime.put("direct_dns", runCatching { CoreController.getDirectDns() }.getOrDefault("Unknown"))
        runtime.put("remote_dns", runCatching { CoreController.getRemoteDns() }.getOrDefault("Unknown"))
        runtime.put("block_quic", runCatching { CoreController.isBlockQuic() }.getOrDefault(false))
        runtime.put("udp_mux", runCatching { CoreController.isUdpMux() }.getOrDefault(false))
        runtime.put("pool_size", runCatching { CoreController.getPoolSize() }.getOrDefault(0))
        runtime.put("core_version", runCatching { CoreController.getCoreVersion() }.getOrDefault(""))
        json.put("runtime", runtime)

        return json.toString(2)
    }

    /** 打包生成完整的诊断 Zip 文件 (全方位脱敏保护隐私)。 */
    suspend fun createDiagnosticZip(context: Context): File = withContext(Dispatchers.IO) {
        val diagDir = File(context.cacheDir, "diagnostics").apply { mkdirs() }
        val timeTag = SimpleDateFormat("yyyyMMdd_HHmmss", Locale.US).format(Date())
        val zipFile = File(diagDir, "mirage_diag_$timeTag.zip")

        // 汇聚 Native + Kotlin 日志 (统一脱敏; :core 不可用时回退读 core.log, 见 collectSanitizedLogs)
        val combinedLogs = collectSanitizedLogs(context)

        val sysInfo = collectSystemInfo(context)
        val statsSnapshot = runCatching { CoreController.getDiagnosticSnapshotJson() }.getOrDefault("{}")
        val rawConnections = runCatching { CoreController.getConnectionsJson() }.getOrDefault("[]")
        val rawRuleHits = runCatching { CoreController.getRuleHits() }.getOrDefault("{}")

        // 对连接列表与规则命中中的域名进行脱敏
        val sanitizedConnections = sanitizeConnectionsJson(rawConnections)
        val sanitizedRuleHits = sanitizeRuleHitsJson(rawRuleHits)

        ZipOutputStream(FileOutputStream(zipFile)).use { zos ->
            fun addZipEntry(name: String, content: String) {
                zos.putNextEntry(ZipEntry(name))
                zos.write(content.toByteArray(Charsets.UTF_8))
                zos.closeEntry()
            }

            addZipEntry("mirage_core.log", combinedLogs)
            addZipEntry("system_info.json", sysInfo)
            addZipEntry("stats_snapshot.json", statsSnapshot)
            addZipEntry("active_connections.json", sanitizedConnections)
            addZipEntry("rule_hits.json", sanitizedRuleHits)
        }

        zipFile
    }

    /** 导出并通过系统 Intent 分享诊断 Zip 包。 */
    suspend fun shareDiagnosticZip(context: Context) {
        val zipFile = createDiagnosticZip(context)
        val uri: Uri = FileProvider.getUriForFile(
            context,
            "${context.packageName}.fileprovider",
            zipFile
        )

        val intent = Intent(Intent.ACTION_SEND).apply {
            type = "application/zip"
            putExtra(Intent.EXTRA_STREAM, uri)
            putExtra(Intent.EXTRA_SUBJECT, "Mirage 诊断日志包 (${zipFile.name})")
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }

        val chooser = Intent.createChooser(intent, "导出并分享 Mirage 诊断包").apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
        context.startActivity(chooser)
    }

    /** 将诊断包直接保存到用户指定的 SAF 目标 Uri (如 Downloads)。 */
    suspend fun saveToUri(context: Context, destUri: Uri): Boolean = withContext(Dispatchers.IO) {
        runCatching {
            val zipFile = createDiagnosticZip(context)
            context.contentResolver.openOutputStream(destUri)?.use { out ->
                zipFile.inputStream().use { input ->
                    input.copyTo(out)
                }
            }
            true
        }.getOrDefault(false)
    }
}
