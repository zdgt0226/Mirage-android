package com.mirage.android

import com.mirage.android.core.CoreManager
import com.mirage.android.core.CoreSource
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.net.URL

/**
 * 内核在线更新源迁移、下载通道编排、HTTPS 重定向与 SHA256SUMS 解析单测（纯 JVM）。
 */
class CoreManagerPolicyTest {

    private val sampleAssetUrl =
        "https://github.com/example-org/mirage-example/releases/download/v0.17.13/libmirage_jni-arm64-v8a.so"

    @Test
    fun legacyDeadSourceIdsMigrateToDefaultHealthyMirror() {
        val sources = CoreManager.BUILTIN_SOURCES
        assertEquals(CoreManager.DEFAULT_SOURCE_ID, CoreManager.resolveActiveSource("ghfast", sources).id)
        assertEquals(CoreManager.DEFAULT_SOURCE_ID, CoreManager.resolveActiveSource("ghddlc", sources).id)
        assertEquals(CoreManager.DEFAULT_SOURCE_ID, CoreManager.resolveActiveSource(null, sources).id)
        assertEquals(CoreManager.DEFAULT_SOURCE_ID, CoreManager.resolveActiveSource("", sources).id)
        assertEquals(CoreManager.OFFICIAL_SOURCE_ID, CoreManager.resolveActiveSource("official", sources).id)
        assertEquals("ghproxy_net", CoreManager.resolveActiveSource("ghproxy_net", sources).id)
    }

    @Test
    fun officialSourcePrefersInternalTunnelWhenVpnRunning() {
        val sources = CoreManager.BUILTIN_SOURCES
        val official = sources.first { it.id == CoreManager.OFFICIAL_SOURCE_ID }

        val plans = CoreManager.buildDownloadPlans(
            activeSource = official,
            allSources = sources,
            rawDownloadUrl = sampleAssetUrl,
            hasTunnel = true,
        )

        assertTrue(plans.size >= 4)
        assertEquals(sampleAssetUrl, plans[0].url)
        assertTrue("VPN 运行时官方源应首选内部隧道代理", plans[0].viaTunnel)
        assertEquals(sampleAssetUrl, plans[1].url)
        assertFalse("第二候选应回退物理直连官方源", plans[1].viaTunnel)
        assertTrue(plans.any { it.url == "https://gh-proxy.com/$sampleAssetUrl" && !it.viaTunnel })
        assertTrue(plans.any { it.url == "https://ghproxy.net/$sampleAssetUrl" && !it.viaTunnel })
    }

    @Test
    fun officialSourceWithoutTunnelTriesDirectFirstAndNeverUsesTunnel() {
        val sources = CoreManager.BUILTIN_SOURCES
        val official = sources.first { it.id == CoreManager.OFFICIAL_SOURCE_ID }

        val plans = CoreManager.buildDownloadPlans(
            activeSource = official,
            allSources = sources,
            rawDownloadUrl = sampleAssetUrl,
            hasTunnel = false,
        )

        assertEquals(sampleAssetUrl, plans[0].url)
        assertFalse(plans[0].viaTunnel)
        assertTrue(plans.none { it.viaTunnel })
    }

    @Test
    fun mirrorSourcePrefersSelectedMirrorThenBackupThenTunnelOfficial() {
        val sources = CoreManager.BUILTIN_SOURCES
        val selected = sources.first { it.id == "ghproxy_net" }

        val plans = CoreManager.buildDownloadPlans(
            activeSource = selected,
            allSources = sources,
            rawDownloadUrl = sampleAssetUrl,
            hasTunnel = true,
        )

        assertEquals("https://ghproxy.net/$sampleAssetUrl", plans[0].url)
        assertFalse(plans[0].viaTunnel)
        assertEquals("https://gh-proxy.com/$sampleAssetUrl", plans[1].url)
        assertFalse(plans[1].viaTunnel)
        assertEquals(sampleAssetUrl, plans[2].url)
        assertTrue("国内镜像均受阻时应优先经内部隧道直连 GitHub 官方", plans[2].viaTunnel)
        assertEquals(sampleAssetUrl, plans.last().url)
        assertFalse(plans.last().viaTunnel)
    }

    @Test
    fun nonHttpsUrlsAndCustomNonHttpsPrefixesAreRejected() {
        val sources = CoreManager.BUILTIN_SOURCES + CoreSource(
            id = "bad_http",
            name = "Insecure",
            releasesApiUrl = "https://api.example.com/releases",
            downloadPrefix = "http://mirror.example.com/",
            isBuiltin = false,
        )

        assertTrue(
            CoreManager.buildDownloadPlans(
                activeSource = sources.first(),
                allSources = sources,
                rawDownloadUrl = "http://github.com/example/release.so",
                hasTunnel = true,
            ).isEmpty()
        )

        val plans = CoreManager.buildDownloadPlans(
            activeSource = sources.last(),
            allSources = sources,
            rawDownloadUrl = sampleAssetUrl,
            hasTunnel = false,
        )
        assertTrue(plans.all { it.url.startsWith("https://") })
    }

    @Test
    fun resolveHttpsRedirectHandlesRelativeAndRejectsHttpDowngrade() {
        val base = URL("https://github.com/example/repo/releases/download/v1/core.so")

        val relative = CoreManager.resolveHttpsRedirect(base, "/objects/core.so?token=1")
        assertNotNull(relative)
        assertEquals("https://github.com/objects/core.so?token=1", relative.toString())

        val absolute = CoreManager.resolveHttpsRedirect(base, "https://release-assets.example.com/file.so")
        assertNotNull(absolute)
        assertEquals("https://release-assets.example.com/file.so", absolute.toString())

        assertNull(CoreManager.resolveHttpsRedirect(base, "http://release-assets.example.com/file.so"))
    }

    @Test
    fun parseSha256SumsExtractsMatching64HexDigest() {
        val digestArm64 = "9cd6389a75b2c2ee3c2c17cbd5ddbd53b2411804bee772290766d012294d852e"
        val digestX64 = "cb207bc1dce54ed0feda611f5e994e24ee1ea96d454b2e2f3c9a35e5611a6360"
        val sums = """
            # Mirage-rs v0.17.13 checksums
            $digestArm64  libmirage_jni-arm64-v8a.so
            $digestX64 *dist/libmirage_jni-x86_64.so
            not_a_hash  libmirage_jni-broken.so
        """.trimIndent()

        assertEquals(digestArm64, CoreManager.parseSha256Sums(sums, "libmirage_jni-arm64-v8a.so"))
        assertEquals(digestX64, CoreManager.parseSha256Sums(sums, "libmirage_jni-x86_64.so"))
        assertNull(CoreManager.parseSha256Sums(sums, "libmirage_jni-broken.so"))
        assertNull(CoreManager.parseSha256Sums(sums, "nonexistent.so"))
    }

    @Test
    fun defaultReleasesApiLimitsPageSizeToAvoidLargePayloadTruncation() {
        assertTrue(CoreManager.DEFAULT_API_URL.startsWith("https://"))
        assertTrue(CoreManager.DEFAULT_API_URL.contains("per_page=10"))
    }
}
