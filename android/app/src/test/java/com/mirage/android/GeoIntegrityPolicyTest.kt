package com.mirage.android

import com.mirage.android.core.GeoManager
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Geo 完整性策略回归测试。
 *
 * 断言的是 `GeoManager.isBuiltinUrl` 这个生产判定函数本身，而不是在测试里
 * 重写一遍同样的字符串比较 —— 后者改坏生产代码也不会变红，等于没有防线。
 *
 * 这条判定决定了哪些下载源必须 fail-closed（拿不到 `.sha256sum` 就拒绝该镜像）。
 * 一旦有人把它放宽成域名前缀匹配，攻击者只要在同域名下放一个自定义源
 * 就能继承内置源的信任级别，同时又因自定义源允许无摘要放行而绕过校验。
 */
class GeoIntegrityPolicyTest {

    @Test
    fun builtinSourceUrlsRequireIntegrityCheck() {
        // 三个内置源的六个 URL 必须全部被判定为内置
        for (source in GeoManager.BUILTIN_SOURCES) {
            assertTrue(
                "内置源 ${source.id} 的 geosite URL 未被识别为内置，将绕过强制 SHA-256 校验",
                GeoManager.isBuiltinUrl(source.geositeUrl)
            )
            assertTrue(
                "内置源 ${source.id} 的 geoip URL 未被识别为内置，将绕过强制 SHA-256 校验",
                GeoManager.isBuiltinUrl(source.geoipUrl)
            )
        }
    }

    @Test
    fun builtinFallbackMirrorsRequireIntegrityCheck() {
        // Loyalsoldier 系全部内置回退镜像必须纳入强制 SHA-256 校验集合
        val mirrors = listOf(
            "https://fastly.jsdelivr.net/gh/Loyalsoldier/v2ray-rules-dat@release/geosite.dat",
            "https://gcore.jsdelivr.net/gh/Loyalsoldier/v2ray-rules-dat@release/geosite.dat",
            "https://testingcf.jsdelivr.net/gh/Loyalsoldier/v2ray-rules-dat@release/geosite.dat",
            "https://cdn.jsdelivr.net/gh/Loyalsoldier/v2ray-rules-dat@release/geosite.dat",
            "https://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/geosite.dat",
            "https://fastly.jsdelivr.net/gh/Loyalsoldier/v2ray-rules-dat@release/geoip.dat",
            "https://gcore.jsdelivr.net/gh/Loyalsoldier/v2ray-rules-dat@release/geoip.dat",
            "https://testingcf.jsdelivr.net/gh/Loyalsoldier/v2ray-rules-dat@release/geoip.dat",
            "https://cdn.jsdelivr.net/gh/Loyalsoldier/v2ray-rules-dat@release/geoip.dat",
            "https://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/geoip.dat",
        )
        for (url in mirrors) {
            assertTrue("内置镜像未被识别为内置源: $url", GeoManager.isBuiltinUrl(url))
        }
    }

    @Test
    fun mirrorListIsolatesNonLoyalsoldierSources() {
        val fastly = GeoManager.BUILTIN_SOURCES.first { it.id == "fastly_cdn" }
        val loyalMirrors = GeoManager.buildMirrorsFor(fastly, isGeosite = true)
        assertEquals(5, loyalMirrors.size)
        assertEquals(fastly.geositeUrl, loyalMirrors.first())
        assertTrue(loyalMirrors.all { GeoManager.isBuiltinUrl(it) })

        val v2fly = GeoManager.BUILTIN_SOURCES.first { it.id == "v2fly" }
        val v2flyMirrors = GeoManager.buildMirrorsFor(v2fly, isGeosite = true)
        assertEquals(listOf(v2fly.geositeUrl), v2flyMirrors)

        val custom = GeoManager.GeoSource(
            id = "custom_1",
            name = "Custom",
            geositeUrl = "https://mirror.example.com/geosite.dat",
            geoipUrl = "https://mirror.example.com/geoip.dat",
            isBuiltin = false,
        )
        assertEquals(listOf(custom.geositeUrl), GeoManager.buildMirrorsFor(custom, isGeosite = true))
        assertEquals(listOf(custom.geoipUrl), GeoManager.buildMirrorsFor(custom, isGeosite = false))
    }

    @Test
    fun autoUpdatePolicyRespectsIntervalAndReadiness() {
        val hour = 3600L * 1000L
        val now = 1_700_000_000_000L

        // 未就绪时：除 NEVER 外一律触发初始化
        assertTrue(GeoManager.shouldAutoUpdate(false, GeoManager.AutoUpdateInterval.ON_START, 0L, now))
        assertTrue(GeoManager.shouldAutoUpdate(false, GeoManager.AutoUpdateInterval.DAILY, now, now))
        assertTrue(GeoManager.shouldAutoUpdate(false, GeoManager.AutoUpdateInterval.WEEKLY, now, now))
        assertFalse(GeoManager.shouldAutoUpdate(false, GeoManager.AutoUpdateInterval.NEVER, 0L, now))

        // 已就绪时：严格按间隔触发
        assertFalse(GeoManager.shouldAutoUpdate(true, GeoManager.AutoUpdateInterval.NEVER, 0L, now))
        assertFalse(GeoManager.shouldAutoUpdate(true, GeoManager.AutoUpdateInterval.ON_START, now - 6 * hour, now))
        assertTrue(GeoManager.shouldAutoUpdate(true, GeoManager.AutoUpdateInterval.ON_START, now - 12 * hour, now))
        assertFalse(GeoManager.shouldAutoUpdate(true, GeoManager.AutoUpdateInterval.DAILY, now - 23 * hour, now))
        assertTrue(GeoManager.shouldAutoUpdate(true, GeoManager.AutoUpdateInterval.DAILY, now - 24 * hour, now))
        assertFalse(GeoManager.shouldAutoUpdate(true, GeoManager.AutoUpdateInterval.WEEKLY, now - 167 * hour, now))
        assertTrue(GeoManager.shouldAutoUpdate(true, GeoManager.AutoUpdateInterval.WEEKLY, now - 168 * hour, now))
    }

    @Test
    fun lookalikeUrlsDoNotInheritBuiltinTrust() {
        // 同域名但不同路径：不得继承内置信任
        assertFalse(
            GeoManager.isBuiltinUrl(
                "https://raw.githubusercontent.com/attacker/evil-rules-dat/release/geosite.dat"
            )
        )
        // 内置 URL 作为前缀再拼接：不得命中
        assertFalse(
            GeoManager.isBuiltinUrl(
                "https://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/geosite.dat.evil"
            )
        )
        // 内置 URL 出现在 host 部分之后的攻击者域名下
        assertFalse(
            GeoManager.isBuiltinUrl(
                "https://attacker.example/https://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/geosite.dat"
            )
        )
        // 明文 http 版本不得命中
        assertFalse(
            GeoManager.isBuiltinUrl(
                "http://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/geosite.dat"
            )
        )
        // 普通自定义源
        assertFalse(GeoManager.isBuiltinUrl("https://my-own-mirror.example/geosite.dat"))
        assertFalse(GeoManager.isBuiltinUrl(""))
    }

    /**
     * 匹配必须大小写敏感。
     *
     * GitHub / jsDelivr 路径本身区分大小写，折叠比较会把拼写变体判成内置源，
     * 强制走校验后两个 URL 双双 404，变成本可避免的硬失败。
     * 这些变体属于用户自建的自定义源，应落在宽松分支。
     */
    @Test
    fun builtinMatchIsCaseSensitive() {
        // 路径大小写变体 (小写 loyalsoldier)
        assertFalse(
            GeoManager.isBuiltinUrl(
                "https://raw.githubusercontent.com/loyalsoldier/v2ray-rules-dat/release/geosite.dat"
            )
        )
        // 文件名大小写变体
        assertFalse(
            GeoManager.isBuiltinUrl(
                "https://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/GeoSite.dat"
            )
        )
        // scheme 大小写变体
        assertFalse(
            GeoManager.isBuiltinUrl(
                "HTTPS://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/geosite.dat"
            )
        )
        // 原样仍必须命中
        assertTrue(
            GeoManager.isBuiltinUrl(
                "https://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/geosite.dat"
            )
        )
    }

    @Test
    fun builtinUrlMatchIgnoresSurroundingWhitespace() {
        // 用户从剪贴板粘贴常带首尾空白，不应因此丢失内置源的强制校验
        assertTrue(
            GeoManager.isBuiltinUrl(
                "  https://raw.githubusercontent.com/Loyalsoldier/v2ray-rules-dat/release/geosite.dat  "
            )
        )
    }

    // ── 失败原因分级 ────────────────────────────────────────────────────

    /**
     * 「摘要对不上」与「拿不到摘要」必须给用户不同的说法。
     *
     * 折叠成同一句话时，一次真实的篡改与一个糟糕的 CDN 日在界面上无法区分，
     * 用户既无法判断该重试还是该换源，也看不出自己可能正在被攻击。
     */
    @Test
    fun failureReasonsAreDistinguishableToTheUser() {
        val msgs = GeoManager.FailureReason.values().associateWith {
            GeoManager.describeFailure("GeoIP 数据集", it)
        }
        // 四种原因两两不同
        assertEquals(
            "每种失败原因必须有独立文案",
            GeoManager.FailureReason.values().size,
            msgs.values.toSet().size
        )
        // 篡改与不可用不能混为一谈
        assertTrue(msgs[GeoManager.FailureReason.MISMATCH]!!.contains("篡改"))
        assertFalse(msgs[GeoManager.FailureReason.DIGEST_UNAVAILABLE]!!.contains("篡改"))
        // 但 MISMATCH 不得把篡改说成唯一解释: 真机实测最常见的成因是 CDN 缓存
        // 与上游失步 (jsDelivr 把产物与摘要当两个独立缓存对象, @release 又是可变 ref)。
        // 把日常现象报成攻击, 用户既会被吓到也学不会该做什么。
        assertTrue(
            "MISMATCH 文案必须提示缓存同步这一常见成因",
            msgs[GeoManager.FailureReason.MISMATCH]!!.contains("同步")
        )
        // 不可用应提示重试, 上游不提供则不该提示重试
        assertTrue(msgs[GeoManager.FailureReason.DIGEST_UNAVAILABLE]!!.contains("重试"))
        assertFalse(msgs[GeoManager.FailureReason.DIGEST_ABSENT]!!.contains("重试"))
        // 文案里要带上是哪个数据集
        msgs.values.forEach { assertTrue(it.startsWith("GeoIP 数据集")) }
    }

    // ── 双文件合并总进度 ──────────────────────────────────────────────

    private val mb = 1024L * 1024L

    /**
     * GeoSite 阶段（stage 1）必须线性映射到总进度的 0..42%。
     * 这一段一旦算错，双进度条会在第一个文件还没下完时就冲到中段，
     * 用户会误以为马上要完成。
     */
    @Test
    fun overallProgressGeositeStageSpansZeroToFortyTwo() {
        val total = 12 * mb
        assertEquals(0, GeoManager.computeOverallProgress(1, 0L, total, 0L))
        assertEquals(21, GeoManager.computeOverallProgress(1, total / 2, total, 0L))
        assertEquals(42, GeoManager.computeOverallProgress(1, total, total, 0L))
    }

    /**
     * 上游不给 Content-Length 时按 12 MB 参考体积渐近估算：
     * 0 字节起步必须是 0（不硬跳），且任何下载量都不得超过 40%。
     */
    @Test
    fun overallProgressGeositeUnknownLengthIsCappedAtForty() {
        assertEquals(0, GeoManager.computeOverallProgress(1, 0L, -1L, 0L))
        assertEquals(0, GeoManager.computeOverallProgress(1, 0L, 0L, 0L))
        assertEquals(40, GeoManager.computeOverallProgress(1, 12 * mb, -1L, 0L))
        assertEquals(40, GeoManager.computeOverallProgress(1, 100 * mb, -1L, 0L))
        val mid = GeoManager.computeOverallProgress(1, 6 * mb, -1L, 0L)
        assertTrue("未知长度估算必须落在 (0, 40]，实际 $mid", mid in 1..40)
    }

    /**
     * GeoIP 阶段（stage 2）在两个文件总长都已知时，必须按真实总字节数计算：
     * 12 MB + 16 MB 时，GeoIP 0% -> 43%、50% -> 67%、100% -> 95%。
     */
    @Test
    fun overallProgressGeoipUsesCombinedRealBytes() {
        val siteTotal = 12 * mb
        val ipTotal = 16 * mb
        assertEquals(43, GeoManager.computeOverallProgress(2, 0L, ipTotal, siteTotal))
        assertEquals(67, GeoManager.computeOverallProgress(2, 8 * mb, ipTotal, siteTotal))
        assertEquals(95, GeoManager.computeOverallProgress(2, 16 * mb, ipTotal, siteTotal))
    }

    /** 未知长度时从 43% 起步渐近估算，钳制在 43..93%，不得越过安装段。 */
    @Test
    fun overallProgressGeoipUnknownLengthStaysWithinBounds() {
        assertEquals(43, GeoManager.computeOverallProgress(2, 0L, -1L, 12 * mb))
        assertEquals(43, GeoManager.computeOverallProgress(2, 0L, 0L, 0L))
        assertEquals(93, GeoManager.computeOverallProgress(2, 16 * mb, -1L, 0L))
        assertEquals(93, GeoManager.computeOverallProgress(2, 100 * mb, -1L, 0L))
        val mid = GeoManager.computeOverallProgress(2, 8 * mb, -1L, 0L)
        assertTrue(mid in 43..93)
    }

    /**
     * 异常/超界字节输入（负数、Long.MAX_VALUE 溢出组合）不得让总进度越出 0..100；
     * 非下载阶段（安装/完成）由调用方直接上报 96/100，纯函数返回 100。
     */
    @Test
    fun overallProgressNeverEscapesZeroToHundredForOutliers() {
        val outliers = listOf(
            GeoManager.computeOverallProgress(1, -5L, -100L, 0L),
            GeoManager.computeOverallProgress(1, Long.MAX_VALUE, 1L, 0L),
            GeoManager.computeOverallProgress(1, Long.MAX_VALUE, -1L, 0L),
            GeoManager.computeOverallProgress(2, -1L, 100L, -1L),
            GeoManager.computeOverallProgress(2, Long.MAX_VALUE, 1L, Long.MAX_VALUE),
            GeoManager.computeOverallProgress(2, Long.MAX_VALUE, -1L, Long.MAX_VALUE),
            GeoManager.computeOverallProgress(2, 0L, 0L, 0L),
            GeoManager.computeOverallProgress(99, 5L, 5L, 5L),
        )
        outliers.forEach { assertTrue("总进度越界: $it", it in 0..100) }
        assertEquals(100, GeoManager.computeOverallProgress(3, 0L, 0L, 0L))
    }
}
