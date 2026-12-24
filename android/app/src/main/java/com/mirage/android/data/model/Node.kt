package com.mirage.android.data.model

/**
 * Mirage 节点模型。
 */
data class Node(
    val uri: String,
    val name: String = "",
    val latencyMs: Long? = null,
    val isTesting: Boolean = false,
    val testError: String? = null,
    /**
     * 本次 [latencyMs] 是否只量了 TCP 连通性（没做 Mirage 协议握手）。
     *
     * 必须跟着延迟值一起存：TCP 测法量不出协议故障，节点 TCP 可达而握手失败时
     * 它照样给出一个漂亮的小数字。界面必须能把这种数字和完整握手测出来的数字
     * 区分开，否则又回到「显示绿色但其实不可用」。
     */
    val latencyTcpOnly: Boolean = false,
) {
    /** 本 URI 的结构化拆分结果 (拆分规则见 [splitUriParts])。 */
    private val uriParts: UriParts get() = splitUriParts(uri)

    val server: String get() {
        val hp = uriParts.authority
        return hp.substringBeforeLast(":").removePrefix("[").removeSuffix("]")
    }

    val port: String get() = uriParts.authority.substringAfterLast(":").trimEnd('/')

    /** 密码 (百分号解码); 无凭据形态时为空串。 */
    val password: String get() = uriParts.rawCred?.let { percentDecode(it) } ?: ""

    val sni: String get() {
        val q = uriParts.query
        return q.split("&").firstOrNull { it.startsWith("sni=") }
            ?.substringAfter("=")?.let { percentDecode(it) } ?: ""
    }

    /**
     * 是否启用前向保密 (PFS)。解析 query 中的 `pfs=` 参数:
     * `1` / `true` / `yes` / `on` (大小写不敏感) 视为启用, 其余 (含缺省) 视为未启用。
     * 基于 [splitUriParts] 的结构化拆分: query 段已剥掉 `#fragment`, 且密码中的
     * 字面 `#`/`?` 不会被误认作结构分隔符。与上游 `node_uri` 的解析口径对齐。
     */
    val pfs: Boolean get() {
        val q = uriParts.query
        val v = q.split("&").firstOrNull { it.startsWith("pfs=", ignoreCase = true) }
            ?.substringAfter("=") ?: return false
        return when (v.lowercase()) {
            "1", "true", "yes", "on" -> true
            else -> false
        }
    }

    val displayName: String get() = if (name.isNotBlank()) name else "$server:$port"

    companion object {
        /**
         * `mirage://` URI 的结构化拆分结果, 对齐上游 `NodeUri::parse` 的拆分口径:
         *
         * 1. 凭据以**最后一个** `@` 为界 —— 密码可能含字面 `@`/`:`/`?`/`#`
         *    (如 `mirage://p#ss?x@host:443?...`), 按首个任一分隔符拆会把密码内
         *    的字符误当结构分隔符, 截断密码并错认 host/sni;
         * 2. host 段内先按**首个** `#` 拆掉 `fragment`, 再按**首个** `?` 拆出
         *    `authority` 与 `query`;
         * 3. 无 `@` (无凭据形态) 时 [rawCred] 为 null, 其余部分整体视作 host 段
         *    (兼容兜底)。
         */
        private data class UriParts(
            /** 最后一个 `@` 之前的凭据 (百分号编码形态; 无 `@` 时为 null)。 */
            val rawCred: String?,
            /** `host:port` 段 (可能是带方括号的 IPv6 字面量)。 */
            val authority: String,
            /** query 段 (不含前导 `?` 与尾部 `#fragment`)。 */
            val query: String,
            /** fragment 段 (不含前导 `#`; 无 fragment 时为空串)。 */
            val fragment: String,
        )

        /** 按 [UriParts] 所述规则做结构化拆分。 */
        private fun splitUriParts(uri: String): UriParts {
            val body = uri.removePrefix(SCHEME)
            val at = body.lastIndexOf('@')
            val rawCred = if (at >= 0) body.substring(0, at) else null
            val hostPortQueryFrag = if (at >= 0) body.substring(at + 1) else body
            val hash = hostPortQueryFrag.indexOf('#')
            val fragment = if (hash >= 0) hostPortQueryFrag.substring(hash + 1) else ""
            val head = if (hash >= 0) hostPortQueryFrag.substring(0, hash) else hostPortQueryFrag
            val q = head.indexOf('?')
            val authority = if (q >= 0) head.substring(0, q) else head
            val query = if (q >= 0) head.substring(q + 1) else ""
            return UriParts(rawCred, authority, query, fragment)
        }

        fun percentDecode(s: String): String {
            if (!s.contains('%')) return s
            val sb = StringBuilder(s.length)
            val byteBuf = java.io.ByteArrayOutputStream()
            var i = 0
            while (i < s.length) {
                if (s[i] == '%' && i + 2 < s.length) {
                    val d1 = Character.digit(s[i + 1], 16)
                    val d2 = Character.digit(s[i + 2], 16)
                    if (d1 >= 0 && d2 >= 0) {
                        byteBuf.write((d1 shl 4) or d2)
                        i += 3
                        continue
                    }
                }
                if (byteBuf.size() > 0) {
                    sb.append(byteBuf.toByteArray().toString(Charsets.UTF_8))
                    byteBuf.reset()
                }
                sb.append(s[i])
                i += 1
            }
            if (byteBuf.size() > 0) {
                sb.append(byteBuf.toByteArray().toString(Charsets.UTF_8))
            }
            return sb.toString()
        }

        fun percentEncode(s: String): String {
            val sb = StringBuilder()
            for (b in s.toByteArray(Charsets.UTF_8)) {
                val v = b.toInt() and 0xFF
                val c = v.toChar()
                if ((c in 'a'..'z') || (c in 'A'..'Z') || (c in '0'..'9') || c in "-_.~") {
                    sb.append(c)
                } else {
                    sb.append('%').append(String.format("%02X", v))
                }
            }
            return sb.toString()
        }

        fun uriOf(server: String, port: String, password: String, sni: String, pfs: Boolean = false): String {
            // [ANDROID-12] 先剥用户可能已输入的方括号再判断是否补括号:
            // 防止输入 `[2001:db8::1]` 生成 `[[2001:db8::1]]` 双括号非法 host。
            val cleanServer = server.trim().removePrefix("[").removeSuffix("]")
            val host = if (cleanServer.contains(":")) "[$cleanServer]" else cleanServer
            // 端口合法性校验: 非数字/越界回退 443 (对齐上游 u16 且非 0 的口径)。
            val p = port.trim().toIntOrNull()?.takeIf { it in 1..65535 }?.toString() ?: "443"
            val s = sni.trim().ifEmpty { "www.apple.com" }
            val base = "mirage://${percentEncode(password)}@$host:$p?sni=${percentEncode(s)}"
            return if (pfs) "$base&pfs=1" else base
        }

        /** query 中是否显式包含 `pfs=` 参数 (大小写不敏感)。`#fragment` 里的不算。 */
        fun hasExplicitPfsParam(uri: String): Boolean {
            val q = splitUriParts(uri).query
            return q.split("&").any { it.startsWith("pfs=", ignoreCase = true) }
        }

        /**
         * 在 URI 上开启 / 关闭 `pfs` 参数: 保留协议头、凭据、host:port、其余 query
         * 参数以及末尾 `#fragment`; 先移除已有的 `pfs=` 参数, [enabled] 为 true 时
         * 再追加 `pfs=1`。用于保存粘贴链接时把用户勾选的开关落到 URI 上。
         *
         * [ANDROID-12] 凭据按最后一个 `@` 拆开, 只在 host 段的 query 上操作:
         * 密码含字面 `#`/`?` 时不再被误认作 fragment/query 分隔符。
         */
        fun withPfs(uri: String, enabled: Boolean): String {
            val scheme = if (uri.startsWith(SCHEME)) SCHEME else ""
            val parts = splitUriParts(uri)
            val params = parts.query
                .split("&")
                .filter { it.isNotEmpty() && !it.startsWith("pfs=", ignoreCase = true) }
            val kept = if (enabled) params + "pfs=1" else params
            val qs = if (kept.isEmpty()) "" else "?" + kept.joinToString("&")
            val cred = parts.rawCred?.let { "$it@" } ?: ""
            val frag = if (parts.fragment.isEmpty()) "" else "#" + parts.fragment
            return scheme + cred + parts.authority + qs + frag
        }

        /**
         * 节点 URI 的日志脱敏: 只保留 scheme 与 host:port, 口令位置写成三个星号。
         *
         * **前缀截断不是脱敏。** scheme 本身就占 9 个字符, 紧随其后的就是口令,
         * 所以 `uri.take(30)` 会把口令的前 21 个字符原样写进 `core.log` —— 而那个
         * 文件用户可以导出分享。2026-11-09 审计发现外壳两处 + 内核一处都是这个形状。
         *
         * 注意本段**刻意不写出** scheme 后面紧跟星号的字面形式: Kotlin 块注释可嵌套,
         * 斜杠紧跟星号会开一层嵌套注释, 把后面的代码整段吃掉 (编译器报的错会出现在
         * 几十行之外)。这正是 `LocalizationTest` 的注释里记过的同一个坑。
         *
         * 解析不出 host/port 时不回落到打印原文或前缀, 给不含原文的占位。
         * 与内核侧 `mirage-jni` 的 `redact_uri` 输出同一形状, 便于两边日志对照。
         */
        fun redact(uri: String): String {
            // 刻意不复用 [server] / [port] 这两个 getter: 它们很宽松, 对畸形输入会
            // 原样返回整串 (substringBeforeLast 找不到分隔符时返回全文), 结果是把
            // 口令当成 host 打进日志 —— 单测 `无法解析时不回落到打印原文` 钉的就是这个。
            if (!uri.startsWith(SCHEME)) return REDACT_UNPARSABLE
            val afterScheme = uri.removePrefix(SCHEME).substringBefore("#").substringBefore("?")
            val at = afterScheme.lastIndexOf('@')
            if (at < 0) return REDACT_UNPARSABLE
            val hostPort = afterScheme.substring(at + 1)
            if (hostPort.isBlank()) return REDACT_UNPARSABLE
            val (hostPart, rawPort) = if (hostPort.startsWith("[")) {
                val closeIdx = hostPort.indexOf("]:")
                if (closeIdx <= 1) return REDACT_UNPARSABLE
                val ipv6Host = hostPort.substring(1, closeIdx)
                if (ipv6Host.isBlank()) return REDACT_UNPARSABLE
                "[$ipv6Host]" to hostPort.substring(closeIdx + 2)
            } else {
                val colonIdx = hostPort.lastIndexOf(':')
                if (colonIdx <= 0) return REDACT_UNPARSABLE
                val h = hostPort.substring(0, colonIdx)
                if (h.isBlank() || h.contains(':')) return REDACT_UNPARSABLE
                h to hostPort.substring(colonIdx + 1)
            }
            val portNum = rawPort.trimEnd('/').toIntOrNull()
            if (portNum == null || portNum !in 1..65535) return REDACT_UNPARSABLE
            return SCHEME + "***@" + hostPart + ":" + portNum
        }

        private const val SCHEME = "mirage://"

        /** 解析失败时的占位。不含输入的任何片段。 */
        private const val REDACT_UNPARSABLE = SCHEME + "<unparsable>"

        fun defaultName(uri: String): String {
            val fragment = uri.substringAfter("#", "").trim()
            if (fragment.isNotEmpty()) {
                val decoded = percentDecode(fragment).trim()
                if (decoded.isNotEmpty()) return decoded
            }
            val body = uri.removePrefix(SCHEME).substringBefore("#").substringBefore("?")
            if (!body.contains("@")) return ""
            val hostPort = body.substringAfterLast("@")
            val host = if (hostPort.contains(":")) hostPort.substringBeforeLast(":") else hostPort
            return host.removePrefix("[").removeSuffix("]")
        }
    }
}
