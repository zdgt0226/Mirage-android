package com.mirage.android.core

import android.content.Context
import android.os.Build
import android.util.Log
import com.mirage.android.data.model.CoreInfo
import com.mirage.android.data.model.OnlineReleaseInfo
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.InputStream
import java.security.MessageDigest
import java.util.UUID

/**
 * 内核管理与动态加载器。
 * 支持用户导入自定义 libmirage_jni.so 内核或从 GitHub Releases 下载，
 * 并支持动态切换、回滚到内置默认内核。
 */
class CoreManager private constructor(private val context: Context) {

    private val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
    private val coresDir = File(context.filesDir, "cores").apply { if (!exists()) mkdirs() }

    private val _cores = MutableStateFlow<List<CoreInfo>>(emptyList())
    val cores: StateFlow<List<CoreInfo>> = _cores.asStateFlow()

    private val _activeCoreId = MutableStateFlow<String>(CoreInfo.BUILTIN_ID)
    val activeCoreId: StateFlow<String> = _activeCoreId.asStateFlow()

    init {
        loadCustomCores()
    }

    private fun loadCustomCores() {
        val jsonStr = prefs.getString(KEY_CORES_JSON, null)
        val customList = runCatching {
            if (jsonStr.isNullOrBlank()) emptyList<CoreInfo>()
            else {
                val arr = JSONArray(jsonStr)
                (0 until arr.length()).mapNotNull { i ->
                    val o = arr.getJSONObject(i)
                    val path = o.getString("file_path")
                    val file = File(path)
                    if (file.exists()) {
                        CoreInfo(
                            id = o.getString("id"),
                            name = o.getString("name"),
                            version = o.optString("version", "自定义版本"),
                            abi = o.optString("abi", "arm64-v8a"),
                            filePath = path,
                            fileSize = file.length(),
                            sha256 = o.optString("sha256").takeIf { it.isNotBlank() },
                            isBuiltin = false,
                            addedTime = o.optLong("added_time", System.currentTimeMillis())
                        )
                    } else null
                }
            }
        }.getOrDefault(emptyList())

        val all = listOf(CoreInfo.builtin()) + customList
        _cores.value = all

        val savedActiveId = prefs.getString(KEY_ACTIVE_CORE, CoreInfo.BUILTIN_ID) ?: CoreInfo.BUILTIN_ID
        _activeCoreId.value = if (all.any { it.id == savedActiveId }) savedActiveId else CoreInfo.BUILTIN_ID
    }

    private fun saveCustomCores(list: List<CoreInfo>) {
        val arr = JSONArray()
        for (c in list.filter { !it.isBuiltin }) {
            arr.put(
                JSONObject()
                    .put("id", c.id)
                    .put("name", c.name)
                    .put("version", c.version)
                    .put("abi", c.abi)
                    .put("file_path", c.filePath)
                    .put("sha256", c.sha256 ?: "")
                    .put("added_time", c.addedTime)
            )
        }
        prefs.edit().putString(KEY_CORES_JSON, arr.toString()).apply()
    }

    fun getActiveCore(): CoreInfo {
        val id = _activeCoreId.value
        return _cores.value.firstOrNull { it.id == id } ?: CoreInfo.builtin()
    }

    fun setActiveCore(id: String): Boolean {
        if (_cores.value.any { it.id == id }) {
            _activeCoreId.value = id
            prefs.edit().putString(KEY_ACTIVE_CORE, id).apply()
            return true
        }
        return false
    }

    /**
     * 计算文件的 SHA-256 哈希值
     */
    private fun calculateSha256(file: File): String {
        return file.inputStream().use { input ->
            val md = MessageDigest.getInstance("SHA-256")
            val buf = ByteArray(8192)
            var len: Int
            while (input.read(buf).also { len = it } != -1) {
                md.update(buf, 0, len)
            }
            md.digest().joinToString("") { "%02x".format(it) }
        }
    }

    /**
     * 导入外部 .so 文件。
     */
    fun importCore(
        inputStream: InputStream,
        displayName: String,
        expectedSha256: String? = null
    ): Result<CoreInfo> {
        val tempFile = File(coresDir, "temp_${System.currentTimeMillis()}.so")
        try {
            tempFile.outputStream().use { output ->
                inputStream.copyTo(output)
            }

            // 完整性校验: 若传入 expectedSha256, 严格比对
            val computedSha256 = calculateSha256(tempFile)
            if (!expectedSha256.isNullOrBlank()) {
                if (!computedSha256.equals(expectedSha256, ignoreCase = true)) {
                    tempFile.delete()
                    Log.e("Mirage", "[loader] 内核 SHA-256 完整性校验失败! 期望: $expectedSha256, 实际: $computedSha256")
                    return Result.failure(
                        SecurityException(
                            "内核 SHA-256 完整性校验失败 (文件可能损坏或被篡改)！\n" +
                            "期望: ${expectedSha256.take(16)}...\n实际: ${computedSha256.take(16)}..."
                        )
                    )
                }
                Log.i("Mirage", "[loader] 内核 SHA-256 完整性校验通过: $computedSha256")
            }

            // 检查 ELF ABI 兼容性
            val abiResult = ElfChecker.checkAbi(tempFile)
            if (abiResult.isFailure) {
                tempFile.delete()
                return Result.failure(abiResult.exceptionOrNull() ?: IllegalArgumentException("非法 ELF 文件"))
            }

            val abi = abiResult.getOrThrow()
            if (!ElfChecker.isDeviceCompatible(abi)) {
                tempFile.delete()
                val devAbis = ElfChecker.supportedProcessAbis().ifEmpty { Build.SUPPORTED_ABIS.toList() }.joinToString(", ")
                return Result.failure(
                    IllegalArgumentException("架构不兼容！该内核为 $abi，但当前进程支持: $devAbis")
                )
            }

            // JNI 符号集门禁 (fail-closed)。
            // 架构对但接口面偏旧的 .so 能 System.load 成功, 之后每次调用缺失方法都抛
            // UnsatisfiedLinkError 被守卫兜住 —— 静默降级, 不崩但功能整段失效。
            // 解析不出符号表不等于"没有缺符号", 因此任何失败都按拒绝处理。
            val symbolCheck = NativeSymbolPolicy.verify(tempFile, CoreManager::class.java.classLoader)
            if (symbolCheck != null) {
                tempFile.delete()
                Log.e("Mirage", "[loader] 内核 JNI 接口面校验失败: $symbolCheck")
                return Result.failure(IllegalArgumentException(symbolCheck))
            }

            val coreName = displayName.ifBlank { "Mirage 内核 ($abi)" }

            // 查重检测: 若已存在相同 SHA-256 或同名的非内置内核，进行复用或原子替换更新，避免冗余文件与重复条目
            val existing = _cores.value.firstOrNull { 
                !it.isBuiltin && (
                    it.sha256?.equals(computedSha256, ignoreCase = true) == true ||
                    it.name.equals(coreName, ignoreCase = true)
                )
            }

            if (existing != null) {
                val existingFile = existing.file
                // SHA-256 相同: 先复算磁盘文件的实际哈希再复用 ——
                // 记录一致不代表盘上文件完好, 可能已被截断或篡改。
                if (existing.sha256.equals(computedSha256, ignoreCase = true)) {
                    val diskSha = existingFile?.let { f -> runCatching { calculateSha256(f) }.getOrNull() }
                    if (diskSha != null && diskSha.equals(computedSha256, ignoreCase = true)) {
                        tempFile.delete()
                        Log.i("Mirage", "[loader] 内核已存在且哈希一致且磁盘校验通过: ${existing.name}, 复用已有内核")
                        return Result.success(existing)
                    }
                    Log.w("Mirage", "[loader] 已有内核记录哈希匹配但磁盘文件缺失或损坏: ${existing.name}, 以新文件重新导入")
                }

                // 同名但哈希不同 (更新内核版本), 或哈希相同但磁盘文件已损坏:
                // [ANDROID-07] 禁止原地截断覆盖旧 .so —— 它可能正被 :core 进程
                // mmap 运行, 原地截断会立刻让该进程 SIGBUS。改为原子改名到新的
                // 独立路径并更新条目 filePath, 旧路径随后安全删除 (Linux unlink
                // 不影响已 mmap 的旧 inode, 不会触发 SIGBUS)。
                val newPath = File(coresDir, "libmirage_${UUID.randomUUID()}.so")
                if (!tempFile.renameTo(newPath)) {
                    tempFile.copyTo(newPath, overwrite = true)
                    tempFile.delete()
                }
                val updatedInfo = existing.copy(
                    name = coreName,
                    version = "自定义版本 ($abi)",
                    abi = abi,
                    filePath = newPath.absolutePath,
                    fileSize = newPath.length(),
                    sha256 = computedSha256,
                    addedTime = System.currentTimeMillis()
                )
                val current = _cores.value.toMutableList()
                val idx = current.indexOfFirst { it.id == existing.id }
                if (idx != -1) current[idx] = updatedInfo else current.add(updatedInfo)
                _cores.value = current
                saveCustomCores(current)
                runCatching { existingFile?.delete() }
                Log.i("Mirage", "[loader] 成功原子替换内核文件: ${updatedInfo.name} -> ${newPath.name}")
                return Result.success(updatedInfo)
            }

            val id = UUID.randomUUID().toString()
            val targetFile = File(coresDir, "libmirage_$id.so")
            if (!tempFile.renameTo(targetFile)) {
                tempFile.copyTo(targetFile, overwrite = true)
                tempFile.delete()
            }

            val coreInfo = CoreInfo(
                id = id,
                name = coreName,
                version = "自定义版本 ($abi)",
                abi = abi,
                filePath = targetFile.absolutePath,
                fileSize = targetFile.length(),
                sha256 = computedSha256,
                isBuiltin = false
            )

            val current = _cores.value.toMutableList()
            current.add(coreInfo)
            _cores.value = current
            saveCustomCores(current)

            return Result.success(coreInfo)
        } catch (e: Exception) {
            tempFile.delete()
            return Result.failure(e)
        }
    }

    fun deleteCore(id: String): Boolean {
        if (id == CoreInfo.BUILTIN_ID) return false
        val current = _cores.value.toMutableList()
        val item = current.firstOrNull { it.id == id } ?: return false

        item.file?.delete()
        current.remove(item)
        _cores.value = current
        saveCustomCores(current)

        if (_activeCoreId.value == id) {
            setActiveCore(CoreInfo.BUILTIN_ID)
        }
        return true
    }

    fun resetToBuiltin(): Boolean {
        return setActiveCore(CoreInfo.BUILTIN_ID)
    }

    // ── 多更新源与镜像加速管理 (对齐 GeoManager 机制) ─────────────────────────

    fun getSources(): List<CoreSource> {
        val list = BUILTIN_SOURCES.toMutableList()
        val customRaw = prefs.getString(KEY_CUSTOM_SOURCES, "[]") ?: "[]"
        runCatching {
            val arr = JSONArray(customRaw)
            for (i in 0 until arr.length()) {
                val o = arr.getJSONObject(i)
                val apiUrl = o.getString("releasesApiUrl")
                val prefix = o.optString("downloadPrefix").takeIf { it.isNotBlank() }
                // 历史已持久化的非 HTTPS 自定义源同样在加载入口 fail-closed 过滤
                if (!apiUrl.startsWith("https://")) continue
                if (prefix != null && !prefix.startsWith("https://")) continue
                list.add(
                    CoreSource(
                        id = o.getString("id"),
                        name = o.getString("name"),
                        releasesApiUrl = apiUrl,
                        downloadPrefix = prefix,
                        isBuiltin = false
                    )
                )
            }
        }
        return list
    }

    fun getActiveSource(): CoreSource {
        val activeId = prefs.getString(KEY_ACTIVE_SOURCE_ID, "ghfast")
        val sources = getSources()
        return sources.firstOrNull { it.id == activeId } ?: sources.first()
    }

    fun setActiveSource(sourceId: String) {
        prefs.edit().putString(KEY_ACTIVE_SOURCE_ID, sourceId).apply()
    }

    fun saveCustomSources(customList: List<CoreSource>) {
        val arr = JSONArray()
        // 与 GeoManager.saveCustomSources 一致: 自定义更新源与下载前缀必须为 HTTPS,
        // 防止明文源被劫持分发被篡改的内核。
        for (s in customList.filter {
            !it.isBuiltin &&
                it.releasesApiUrl.startsWith("https://") &&
                (it.downloadPrefix.isNullOrBlank() || it.downloadPrefix.startsWith("https://"))
        }) {
            arr.put(
                JSONObject()
                    .put("id", s.id)
                    .put("name", s.name)
                    .put("releasesApiUrl", s.releasesApiUrl)
                    .put("downloadPrefix", s.downloadPrefix ?: "")
            )
        }
        prefs.edit().putString(KEY_CUSTOM_SOURCES, arr.toString()).apply()
    }

    /**
     * 查询 GitHub Releases 获取最新的 Mirage-rs 内核发布列表 (支持多源容灾降级)
     */
    suspend fun fetchOnlineReleases(): Result<List<OnlineReleaseInfo>> = withContext(Dispatchers.IO) {
        val activeSource = getActiveSource()
        val sourcesToTry = mutableListOf<String>()
        sourcesToTry.add(activeSource.releasesApiUrl)
        for (s in getSources()) {
            if (!sourcesToTry.contains(s.releasesApiUrl)) {
                sourcesToTry.add(s.releasesApiUrl)
            }
        }

        var lastException: Throwable? = null
        for (targetUrl in sourcesToTry) {
            if (!targetUrl.startsWith("https://")) {
                Log.w("Mirage", "[loader] 拒绝非 HTTPS 更新源: $targetUrl")
                continue
            }
            val res = runCatching {
                val url = java.net.URL(targetUrl)
                val conn = (url.openConnection() as java.net.HttpURLConnection).apply {
                    requestMethod = "GET"
                    connectTimeout = 8000
                    readTimeout = 8000
                    setRequestProperty("User-Agent", "Mirage-Android-Client")
                    setRequestProperty("Accept", "application/vnd.github.v3+json")
                }

                if (conn.responseCode !in 200..299) {
                    throw java.io.IOException("HTTP 响应错误: ${conn.responseCode} ${conn.responseMessage}")
                }

                val bodyText = conn.inputStream.bufferedReader().use { it.readText() }
                val releasesJson = JSONArray(bodyText)
                val list = mutableListOf<OnlineReleaseInfo>()
                val supportedAbis = ElfChecker.supportedProcessAbis().ifEmpty { Build.SUPPORTED_ABIS.toList() }

                for (i in 0 until releasesJson.length()) {
                    val rel = releasesJson.getJSONObject(i)
                    val tagName = rel.optString("tag_name", "")
                    val releaseName = rel.optString("name", tagName)
                    val body = rel.optString("body", "")
                    val publishedAt = rel.optString("published_at", "")
                    val assets = rel.optJSONArray("assets") ?: continue

                    var matchedAsset: JSONObject? = null
                    var matchedAbi = "arm64-v8a"

                    for (abi in supportedAbis) {
                        val keyword = when (abi) {
                            "arm64-v8a" -> listOf("arm64", "aarch64")
                            "armeabi-v7a" -> listOf("armv7", "arm32", "armeabi")
                            "x86_64" -> listOf("x86_64", "amd64")
                            "x86" -> listOf("i386", "i686", "x86")
                            else -> listOf(abi)
                        }
                        for (j in 0 until assets.length()) {
                            val asset = assets.getJSONObject(j)
                            val aName = asset.optString("name", "")
                            if (!aName.endsWith(".so")) continue
                            if (keyword.any { aName.contains(it, ignoreCase = true) } || aName == "libmirage_jni.so") {
                                matchedAsset = asset
                                matchedAbi = abi
                                break
                            }
                        }
                        if (matchedAsset != null) break
                    }

                    if (matchedAsset != null) {
                        val rawDigest = matchedAsset.optString("digest", "")
                        val sha256 = when {
                            rawDigest.startsWith("sha256:", ignoreCase = true) -> rawDigest.substringAfter(":").trim()
                            rawDigest.isNotBlank() -> rawDigest.trim()
                            else -> null
                        }

                        list.add(
                            OnlineReleaseInfo(
                                tagName = tagName,
                                name = releaseName,
                                body = body,
                                publishedAt = publishedAt.take(10),
                                assetName = matchedAsset.getString("name"),
                                downloadUrl = matchedAsset.getString("browser_download_url"),
                                sizeBytes = matchedAsset.optLong("size", 0L),
                                targetAbi = matchedAbi,
                                expectedSha256 = sha256
                            )
                        )
                    }
                }
                list
            }

            if (res.isSuccess) {
                return@withContext res
            } else {
                lastException = res.exceptionOrNull()
                Log.w("Mirage", "[loader] 源 $targetUrl 请求失败: ${lastException?.message}, 自动尝试下一个更新源")
            }
        }
        Result.failure(lastException ?: java.io.IOException("所有内核更新源均无法连接"))
    }

    /**
     * 按 release 期望的 64 位 SHA-256 查找本地已安装内核, 并在返回前复算磁盘文件实际哈希
     * (统一校验入口, 供 downloadAndImportRelease 与 CoreManagerDialog 共用)。
     */
    fun findVerifiedLocalCoreForRelease(release: OnlineReleaseInfo): CoreInfo? {
        val expectedSha256 = release.expectedSha256?.trim()
        if (expectedSha256.isNullOrBlank() || !expectedSha256.matches(Regex("^[0-9a-fA-F]{64}$"))) {
            return null
        }
        val existing = _cores.value.firstOrNull { core ->
            !core.isBuiltin &&
                core.sha256.equals(expectedSha256, ignoreCase = true) &&
                core.file?.exists() == true
        } ?: return null
        val existingFile = existing.file ?: return null
        val diskSha = runCatching { calculateSha256(existingFile) }.getOrNull()
        return if (diskSha != null && diskSha.equals(expectedSha256, ignoreCase = true)) {
            existing
        } else {
            Log.w("Mirage", "[loader] 已有内核记录哈希匹配但磁盘文件校验失败 (${release.tagName}), 不予复用")
            null
        }
    }

    /**
     * 下载指定的 Release 资产并导入为活跃内核 (多镜像源自动容灾 + SHA-256 密码学强校验)
     */
    suspend fun downloadAndImportRelease(
        release: OnlineReleaseInfo,
        onProgress: (Int) -> Unit
    ): Result<CoreInfo> = withContext(Dispatchers.IO) {
        // [ANDROID-05] fail-closed: 在线 Release 必须提供有效 SHA-256 摘要, 否则拒绝安装。
        // 手动本地导入 (importCore, expectedSha256 = null) 不受此限制。
        val expectedSha256 = release.expectedSha256?.trim()
        if (expectedSha256.isNullOrBlank() || !expectedSha256.matches(Regex("^[0-9a-fA-F]{64}$"))) {
            Log.e("Mirage", "[loader] Release ${release.tagName} 缺少有效 SHA-256 摘要, 拒绝在线安装")
            return@withContext Result.failure(
                SecurityException("Release 缺少有效 SHA-256 校验摘要，出于安全原因拒绝在线安装")
            )
        }

        // 1. 预先查重: 仅按 expectedSha256 匹配并复算磁盘文件实际哈希
        val existing = findVerifiedLocalCoreForRelease(release)
        if (existing != null) {
            Log.i("Mirage", "[loader] 本地已存在匹配该 Release 的内核 (${release.tagName}) 且磁盘校验通过, 避免重复下载")
            return@withContext Result.success(existing)
        }

        // 2. 构造多镜像源下载候选列表 (对齐 GeoManager 机制)
        val activeSource = getActiveSource()
        val candidateUrls = mutableListOf<String>()
        if (!activeSource.downloadPrefix.isNullOrBlank()) {
            candidateUrls.add(activeSource.downloadPrefix + release.downloadUrl)
        }
        // 自动加入备用高速镜像候选
        candidateUrls.add("https://ghfast.top/" + release.downloadUrl)
        candidateUrls.add("https://gh.ddlc.top/" + release.downloadUrl)
        // 官方直链兜底
        candidateUrls.add(release.downloadUrl)

        val uniqueCandidates = candidateUrls.distinct()
        var lastError: Throwable? = null

        for (candidateUrl in uniqueCandidates) {
            val tempFile = File(coresDir, "download_${System.currentTimeMillis()}.so")
            try {
                Log.i("Mirage", "[loader] 正在尝试内核下载源: $candidateUrl")
                var currentUrl = candidateUrl
                if (!currentUrl.startsWith("https://")) {
                    throw java.io.IOException("拒绝非 HTTPS 下载地址: $currentUrl")
                }
                var finalConn: java.net.HttpURLConnection? = null
                var redirectCount = 0

                while (redirectCount < 6) {
                    val url = java.net.URL(currentUrl)
                    val c = (url.openConnection() as java.net.HttpURLConnection).apply {
                        instanceFollowRedirects = false
                        connectTimeout = 12000
                        readTimeout = 30000
                        setRequestProperty("User-Agent", "Mirage-Android-Client")
                    }
                    val code = c.responseCode
                    if (code in listOf(301, 302, 303, 307, 308)) {
                        val location = c.getHeaderField("Location")
                        c.disconnect()
                        if (!location.isNullOrBlank()) {
                            if (!location.startsWith("https://")) {
                                throw java.io.IOException("拒绝非 HTTPS 重定向: $location")
                            }
                            currentUrl = location
                            redirectCount++
                            continue
                        }
                        throw java.io.IOException("重定向响应缺少 Location 头 (HTTP $code)")
                    }
                    finalConn = c
                    break
                }

                val conn = finalConn ?: throw java.io.IOException("重定向次数过多")
                if (conn.responseCode !in 200..299) {
                    throw java.io.IOException("HTTP 状态码异常: ${conn.responseCode}")
                }

                val totalBytes = conn.contentLengthLong.takeIf { it > 0 } ?: release.sizeBytes
                var downloadedBytes = 0L

                conn.inputStream.use { input ->
                    tempFile.outputStream().use { output ->
                        val buffer = ByteArray(16384)
                        var bytesRead: Int
                        while (input.read(buffer).also { bytesRead = it } != -1) {
                            output.write(buffer, 0, bytesRead)
                            downloadedBytes += bytesRead
                            if (totalBytes > 0) {
                                val percent = ((downloadedBytes * 100) / totalBytes).toInt().coerceIn(0, 100)
                                onProgress(percent)
                            }
                        }
                    }
                }

                if (tempFile.exists() && tempFile.length() > 50 * 1024) {
                    // 3. 导入并严格校验 SHA-256 密码学哈希 (防止镜像源遭劫持篡改)
                    val importRes = tempFile.inputStream().use { input ->
                        importCore(
                            inputStream = input,
                            displayName = "Mirage-rs ${release.tagName}",
                            expectedSha256 = expectedSha256
                        )
                    }
                    tempFile.delete()

                    if (importRes.isSuccess) {
                        Log.i("Mirage", "[loader] 成功通过镜像源完成内核更新与校验导入: $candidateUrl")
                        return@withContext importRes
                    } else {
                        val err = importRes.exceptionOrNull()
                        Log.w("Mirage", "[loader] 内核哈希/导入校验失败: ${err?.message}")
                        lastError = err
                    }
                } else {
                    throw java.io.IOException("下载文件不完整 (大小过小)")
                }
            } catch (e: Exception) {
                Log.w("Mirage", "[loader] 镜像源 $candidateUrl 下载失败: ${e.message}, 自动尝试下一个镜像")
                lastError = e
            } finally {
                if (tempFile.exists()) tempFile.delete()
            }
        }

        Result.failure(lastError ?: java.io.IOException("所有镜像下载源均失败"))
    }

    companion object {
        private const val PREFS_NAME = "mirage_cores"
        private const val KEY_CORES_JSON = "cores_json"
        private const val KEY_ACTIVE_CORE = "active_core_id"
        private const val KEY_ACTIVE_SOURCE_ID = "active_source_id"
        private const val KEY_CUSTOM_SOURCES = "custom_sources_json"

        const val DEFAULT_API_URL = "https://api.github.com/repos/zdgt0226/Mirage-rs/releases"

        val BUILTIN_SOURCES = listOf(
            CoreSource(
                id = "ghfast",
                name = "国内极速镜像 (ghfast.top)",
                releasesApiUrl = DEFAULT_API_URL,
                downloadPrefix = "https://ghfast.top/",
                isBuiltin = true
            ),
            CoreSource(
                id = "ghddlc",
                name = "备用镜像源 (gh.ddlc.top)",
                releasesApiUrl = DEFAULT_API_URL,
                downloadPrefix = "https://gh.ddlc.top/",
                isBuiltin = true
            ),
            CoreSource(
                id = "official",
                name = "GitHub 官方源 (海外/直连)",
                releasesApiUrl = DEFAULT_API_URL,
                downloadPrefix = null,
                isBuiltin = true
            )
        )

        @Volatile
        private var instance: CoreManager? = null

        fun getInstance(context: Context): CoreManager {
            return instance ?: synchronized(this) {
                instance ?: CoreManager(context.applicationContext).also { instance = it }
            }
        }
    }
}

/**
 * 内核更新源定义 (对标 GeoSource 架构设计)
 */
data class CoreSource(
    val id: String,
    val name: String,
    val releasesApiUrl: String,
    val downloadPrefix: String? = null,
    val isBuiltin: Boolean = false,
)
