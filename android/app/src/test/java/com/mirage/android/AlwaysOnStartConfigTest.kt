package com.mirage.android

import com.mirage.android.CoreService.ServiceConfig
import com.mirage.android.CoreService.StartConfigHydrator
import com.mirage.android.CoreService.StartExtras
import com.mirage.android.core.AppFilterStore
import com.mirage.android.core.NodeStore
import com.mirage.android.data.model.AppFilterConfig
import com.mirage.android.data.model.AppFilterMode
import com.mirage.android.service.MirageTileService
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Phase 1 系统集成单元测试 (纯 JVM，无需 Robolectric):
 * - 系统 Always-On VPN / 缺省参数启动的配置水合 ([StartConfigHydrator])
 * - 常规显式 Intent 覆盖与 AIDL 预推送节点保留
 * - 常驻通知渠道与活跃节点名/出站模式解析
 * - Quick Settings 磁贴跨进程防误亮状态裁决 ([MirageTileService.resolveTileRunningState])
 */
class AlwaysOnStartConfigTest {

    private val nodeA = NodeStore.Node(
        uri = "mirage://testpass@203.0.113.10:443?sni=edge.example.com",
        name = "Example HK-01",
    )
    private val nodeB = NodeStore.Node(
        uri = "mirage://otherpass@198.51.100.20:8443?sni=alt.example.test",
        name = "",
    )

    private fun samplePersistedConfig(): ServiceConfig = ServiceConfig(
        uri = nodeA.uri,
        poolSize = 32,
        bypassLan = true,
        ipv6Enabled = true,
        mtu = 1400,
        appFilterConfig = AppFilterConfig(
            enabled = true,
            mode = AppFilterMode.ALLOW,
            selectedPackages = setOf("com.example.browser", "com.example.chat"),
        ),
        directDns = "119.29.29.29",
        remoteDns = "8.8.8.8",
        blockQuic = false,
        udpMux = false,
        autoReconnect = false,
        checkIntervalSec = 45,
        failoverMode = "next",
        nodes = listOf(nodeA, nodeB),
        outboundMode = 1,
        rulesJson = """{"default_action":"direct","rules":[]}""",
    )

    // ── 水合触发条件 ─────────────────────────────────────────────────────

    @Test
    fun alwaysOnActionRequiresHydration() {
        assertTrue(
            StartConfigHydrator.needsHydration(
                StartExtras(action = StartConfigHydrator.ALWAYS_ON_ACTION)
            )
        )
    }

    @Test
    fun missingOrBlankUriRequiresHydration() {
        assertTrue(StartConfigHydrator.needsHydration(StartExtras()))
        assertTrue(StartConfigHydrator.needsHydration(StartExtras(uri = "")))
        assertTrue(StartConfigHydrator.needsHydration(StartExtras(uri = "   ")))
    }

    @Test
    fun explicitUriStartDoesNotRequireHydration() {
        assertFalse(
            StartConfigHydrator.needsHydration(
                StartExtras(uri = nodeA.uri)
            )
        )
    }

    @Test
    fun controlActionsNeverTriggerHydration() {
        assertFalse(StartConfigHydrator.needsHydration(StartExtras(action = CoreService.ACTION_STOP)))
        assertFalse(
            StartConfigHydrator.needsHydration(
                StartExtras(action = CoreService.ACTION_RELOAD_CORE_PROCESS)
            )
        )
    }

    // ── Always-On VPN 完整配置水合 ───────────────────────────────────────

    @Test
    fun alwaysOnEmptyExtrasHydratesAllFieldsFromPersistedStores() {
        val persisted = samplePersistedConfig()
        val resolved = StartConfigHydrator.resolve(
            current = ServiceConfig(), // 冷启动硬编码默认值
            extras = StartExtras(action = StartConfigHydrator.ALWAYS_ON_ACTION),
            persisted = persisted,
        )

        assertEquals(persisted.uri, resolved.uri)
        assertEquals(32, resolved.poolSize)
        assertTrue(resolved.bypassLan)
        assertTrue(resolved.ipv6Enabled)
        assertEquals(1400, resolved.mtu)
        assertNotNull(resolved.appFilterConfig)
        assertEquals(AppFilterMode.ALLOW, resolved.appFilterConfig!!.mode)
        assertEquals(setOf("com.example.browser", "com.example.chat"), resolved.appFilterConfig!!.selectedPackages)
        assertEquals("119.29.29.29", resolved.directDns)
        assertEquals("8.8.8.8", resolved.remoteDns)
        assertFalse(resolved.blockQuic)
        assertFalse(resolved.udpMux)
        assertFalse(resolved.autoReconnect)
        assertEquals(45, resolved.checkIntervalSec)
        assertEquals("next", resolved.failoverMode)
        assertEquals(listOf(nodeA, nodeB), resolved.nodes)
        assertEquals(1, resolved.outboundMode)
        assertEquals("""{"default_action":"direct","rules":[]}""", resolved.rulesJson)
    }

    @Test
    fun missingUriHydrationReplacesStaleInMemoryConfig() {
        val stale = ServiceConfig(
            uri = "mirage://stale@192.0.2.1:443?sni=stale.example.com",
            poolSize = 4,
            bypassLan = false,
            ipv6Enabled = false,
            mtu = 1500,
            directDns = "223.5.5.5",
            remoteDns = "1.1.1.1",
            outboundMode = 2,
        )
        val persisted = samplePersistedConfig()

        val resolved = StartConfigHydrator.resolve(
            current = stale,
            extras = StartExtras(action = null, uri = null),
            persisted = persisted,
        )

        assertEquals(persisted, resolved)
    }

    @Test
    fun alwaysOnRespectsExplicitExtraOverridesOverPersisted() {
        val persisted = samplePersistedConfig()
        val resolved = StartConfigHydrator.resolve(
            current = ServiceConfig(),
            extras = StartExtras(
                action = StartConfigHydrator.ALWAYS_ON_ACTION,
                mtu = 1420,
                outboundMode = 2,
            ),
            persisted = persisted,
        )

        assertEquals(1420, resolved.mtu)
        assertEquals(2, resolved.outboundMode)
        // 其余字段仍从持久化配置水合
        assertEquals(persisted.uri, resolved.uri)
        assertEquals(persisted.directDns, resolved.directDns)
        assertEquals(persisted.bypassLan, resolved.bypassLan)
        assertEquals(persisted.ipv6Enabled, resolved.ipv6Enabled)
    }

    // ── 常规显式 Intent 启动 ─────────────────────────────────────────────

    @Test
    fun explicitIntentOverridesCurrentAndPreservesAidlNodes() {
        val aidlNodes = listOf(nodeA, nodeB)
        val current = ServiceConfig(nodes = aidlNodes)
        val filterJson = AppFilterStore.toJson(
            AppFilterConfig(
                enabled = true,
                mode = AppFilterMode.DISALLOW,
                selectedPackages = setOf("com.example.lan"),
            )
        )
        val extras = StartExtras(
            action = null,
            uri = nodeB.uri,
            poolSize = 16,
            bypassLan = true,
            ipv6Enabled = true,
            mtu = 1380,
            appFilterJson = filterJson,
            directDns = "180.76.76.76",
            remoteDns = "9.9.9.9",
            blockQuic = false,
            udpMux = true,
            autoReconnect = true,
            checkIntervalSec = 20,
            failoverMode = "best",
            nodesJson = null, // buildStartIntent 刻意不带 nodes_json
            outboundMode = 0,
            rulesJson = """{"default_action":"proxy","rules":[]}""",
        )

        val resolved = StartConfigHydrator.resolve(
            current = current,
            extras = extras,
            persisted = null,
        )

        assertEquals(nodeB.uri, resolved.uri)
        assertEquals(16, resolved.poolSize)
        assertTrue(resolved.bypassLan)
        assertTrue(resolved.ipv6Enabled)
        assertEquals(1380, resolved.mtu)
        assertEquals(AppFilterMode.DISALLOW, resolved.appFilterConfig?.mode)
        assertEquals(setOf("com.example.lan"), resolved.appFilterConfig?.selectedPackages)
        assertEquals("180.76.76.76", resolved.directDns)
        assertEquals("9.9.9.9", resolved.remoteDns)
        assertFalse(resolved.blockQuic)
        assertTrue(resolved.udpMux)
        assertTrue(resolved.autoReconnect)
        assertEquals(20, resolved.checkIntervalSec)
        assertEquals("best", resolved.failoverMode)
        assertEquals(aidlNodes, resolved.nodes)
        assertEquals(0, resolved.outboundMode)
        assertEquals("""{"default_action":"proxy","rules":[]}""", resolved.rulesJson)
    }

    @Test
    fun invalidMtuAndTooSmallCheckIntervalAreSanitized() {
        val persisted = samplePersistedConfig()
        val resolved = StartConfigHydrator.resolve(
            current = ServiceConfig(),
            extras = StartExtras(
                action = StartConfigHydrator.ALWAYS_ON_ACTION,
                mtu = 500, // 越界，回退 persisted.mtu=1400
                checkIntervalSec = 1, // 小于 5 秒下限，钳位到 5
            ),
            persisted = persisted,
        )

        assertEquals(1400, resolved.mtu)
        assertEquals(5, resolved.checkIntervalSec)
    }

    // ── 通知渠道与节点/模式标题解析 ───────────────────────────────────────

    @Test
    fun notificationChannelUsesSilentId() {
        assertEquals("mirage_status_silent", CoreService.NOTIF_CHANNEL_ID)
    }

    @Test
    fun resolveActiveNodeNamePrefersDisplayNameAndNeverLeaksPassword() {
        // 命中具名节点
        assertEquals("Example HK-01", CoreService.resolveActiveNodeName(nodeA.uri, listOf(nodeA, nodeB)))
        // 命中无名节点 -> 回退 server:port
        assertEquals("198.51.100.20:8443", CoreService.resolveActiveNodeName(nodeB.uri, listOf(nodeA, nodeB)))
        // 未在节点表内 -> 从 URI 提取主机，不得泄露口令
        val rawIpv4 = "mirage://supersecret@192.0.2.55:443?sni=node.example.com"
        val resolvedV4 = CoreService.resolveActiveNodeName(rawIpv4, emptyList())
        assertEquals("192.0.2.55", resolvedV4)
        assertFalse(resolvedV4.contains("supersecret"))

        val rawIpv6 = "mirage://ipv6secret@[2001:db8::1]:443?sni=v6.example.com"
        val resolvedV6 = CoreService.resolveActiveNodeName(rawIpv6, emptyList())
        assertEquals("2001:db8::1", resolvedV6)
        assertFalse(resolvedV6.contains("ipv6secret"))

        // 空串或非法格式 -> 空串（通知标题回退 notif_title_connected）
        assertEquals("", CoreService.resolveActiveNodeName("", listOf(nodeA)))
        assertEquals("", CoreService.resolveActiveNodeName("invalid-uri", emptyList()))
    }

    @Test
    fun outboundModeMapsToExpectedShortStringResource() {
        assertEquals(R.string.mode_short_rule, CoreService.outboundModeShortRes(0))
        assertEquals(R.string.mode_short_global, CoreService.outboundModeShortRes(1))
        assertEquals(R.string.mode_short_direct, CoreService.outboundModeShortRes(2))
        assertEquals(R.string.mode_short_rule, CoreService.outboundModeShortRes(99))
    }

    // ── Quick Settings 磁贴跨进程状态裁决 ─────────────────────────────────

    @Test
    fun tileStateRespectsBoundCoreWhenAvailable() {
        assertTrue(
            MirageTileService.resolveTileRunningState(
                isCoreBound = true,
                coreReportedRunning = true,
                sentinelExists = false,
                hasVpnTransport = false,
                isVpnPrepared = false,
            )
        )
        // 已绑定但 Mirage 未运行，即使系统有其他 VPN (WireGuard/Tailscale) 也不得误亮
        assertFalse(
            MirageTileService.resolveTileRunningState(
                isCoreBound = true,
                coreReportedRunning = false,
                sentinelExists = true,
                hasVpnTransport = true,
                isVpnPrepared = false,
            )
        )
    }

    @Test
    fun tileStateAvoidsFalsePositiveFromThirdPartyVpnAndStaleSentinel() {
        // 正常后台运行：哨兵文件存在 + 活跃 VPN 网卡 + Mirage 持有 VPN 授权
        assertTrue(
            MirageTileService.resolveTileRunningState(
                isCoreBound = false,
                coreReportedRunning = false,
                sentinelExists = true,
                hasVpnTransport = true,
                isVpnPrepared = true,
            )
        )
        // 第三方 VPN (WireGuard/Tailscale) 运行，Mirage 未运行 -> 不得误亮
        assertFalse(
            MirageTileService.resolveTileRunningState(
                isCoreBound = false,
                coreReportedRunning = false,
                sentinelExists = false,
                hasVpnTransport = true,
                isVpnPrepared = false,
            )
        )
        // :core 被 SIGKILL 留下陈旧哨兵，但已无 VPN 网卡 -> 不得常亮
        assertFalse(
            MirageTileService.resolveTileRunningState(
                isCoreBound = false,
                coreReportedRunning = false,
                sentinelExists = true,
                hasVpnTransport = false,
                isVpnPrepared = true,
            )
        )
        // :core 被 SIGKILL 留下陈旧哨兵，随后第三方 VPN 接管 -> VpnService.prepare 非空 -> 不得误亮
        assertFalse(
            MirageTileService.resolveTileRunningState(
                isCoreBound = false,
                coreReportedRunning = false,
                sentinelExists = true,
                hasVpnTransport = true,
                isVpnPrepared = false,
            )
        )
    }
}
