package com.mirage.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 物理网络优选器单测（纯 JVM, 无 Robolectric）。
 *
 * 覆盖 Android 12–17 连接代理后切换 Wi-Fi 卡死在旧蜂窝网的根因场景:
 * VALIDATED 绝对优先、Captive Portal 不抢占、Wi-Fi > 蜂窝抢占、
 * 断开平滑回落、传输层优先级、防抖粘性与 VPN/受限网过滤。
 */
class PhysicalNetworkSelectorTest {

    private fun candidate(
        handle: Long,
        transportRank: Int,
        order: Long,
        validated: Boolean = true,
        captivePortal: Boolean = false,
        notMetered: Boolean = true,
        isVpn: Boolean = false,
        hasNotVpn: Boolean = true,
        hasInternet: Boolean = true,
        hasNotRestricted: Boolean = true,
    ) = PhysicalNetworkSelector.Candidate(
        handle = handle,
        isVpn = isVpn,
        hasNotVpn = hasNotVpn,
        hasInternet = hasInternet,
        hasNotRestricted = hasNotRestricted,
        hasValidated = validated,
        hasCaptivePortal = captivePortal,
        hasNotMetered = notMetered,
        transportRank = transportRank,
        order = order,
    )

    private val cellular = 101L
    private val wifi = 202L

    @Test
    fun validatedWifiPreemptsValidatedCellular() {
        // 场景 1: 5G 蜂窝已 VALIDATED, Wi-Fi 连上并变为 VALIDATED → 立即选出 Wi-Fi。
        val cell = candidate(cellular, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 1L)
        val wifiValidated = candidate(wifi, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 2L)
        val best = PhysicalNetworkSelector.pickBest(listOf(cell, wifiValidated), currentHandle = cellular)
        assertEquals(wifi, best?.handle)
    }

    @Test
    fun unvalidatedWifiDoesNotPreemptValidatedCellularUntilValidated() {
        // 场景 2: 刚关联尚未 VALIDATED 的 Wi-Fi 加入 → 保持 5G 不抢占;
        // 待 Wi-Fi 变为 VALIDATED 后立即切换。
        val cell = candidate(cellular, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 1L)
        val wifiRaw = candidate(wifi, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 2L, validated = false)
        // 未校验 Wi-Fi 不抢占: 选优结果仍是已校验蜂窝。
        assertEquals(cellular, PhysicalNetworkSelector.pickBest(listOf(cell, wifiRaw), currentHandle = cellular)?.handle)
        val wifiValidated = candidate(wifi, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 2L, validated = true)
        assertEquals(wifi, PhysicalNetworkSelector.pickBest(listOf(cell, wifiValidated), currentHandle = cellular)?.handle)
    }

    @Test
    fun captivePortalWifiDoesNotPreemptValidatedCellular() {
        // 场景 3: 5G 蜂窝 VALIDATED, Captive Portal Wi-Fi 加入 → 保持 5G 不抢占。
        val cell = candidate(cellular, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 1L)
        val portalWifi = candidate(
            wifi, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 2L,
            validated = true, captivePortal = true,
        )
        val best = PhysicalNetworkSelector.pickBest(listOf(cell, portalWifi), currentHandle = cellular)
        assertEquals(cellular, best?.handle)
    }

    @Test
    fun captivePortalOrUnvalidatedWifiStillSelectedAsFallback() {
        // 场景 4: 仅剩 Captive Portal / 未校验 Wi-Fi（无蜂窝）→ 仍能兜底选中以供连接。
        val portalWifi = candidate(
            wifi, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 1L,
            validated = true, captivePortal = true,
        )
        assertEquals(wifi, PhysicalNetworkSelector.pickBest(listOf(portalWifi))?.handle)

        val rawWifi = candidate(wifi, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 1L, validated = false)
        assertEquals(wifi, PhysicalNetworkSelector.pickBest(listOf(rawWifi))?.handle)
    }

    @Test
    fun wifiLostFallsBackSmoothlyToCellular() {
        // 场景 5: Wi-Fi 断开（从候选列表移除）→ 立即平滑回落到存活的 5G 蜂窝。
        val cell = candidate(cellular, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 1L)
        val best = PhysicalNetworkSelector.pickBest(listOf(cell), currentHandle = wifi)
        assertEquals(cellular, best?.handle)
    }

    @Test
    fun transportPriorityEthernetOverWifiOverCellularOverOther() {
        // 场景 6a: ETHERNET > WIFI > CELLULAR > OTHER。
        val eth = candidate(303L, PhysicalNetworkSelector.TRANSPORT_ETHERNET, order = 4L)
        val wifi = candidate(wifi, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 3L)
        val cell = candidate(cellular, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 2L)
        val other = candidate(404L, PhysicalNetworkSelector.TRANSPORT_OTHER, order = 1L)
        assertEquals(303L, PhysicalNetworkSelector.pickBest(listOf(other, cell, wifi, eth))?.handle)
        assertEquals(202L, PhysicalNetworkSelector.pickBest(listOf(other, cell, wifi))?.handle)
        assertEquals(101L, PhysicalNetworkSelector.pickBest(listOf(other, cell))?.handle)
        assertEquals(404L, PhysicalNetworkSelector.pickBest(listOf(other))?.handle)
    }

    @Test
    fun notMeteredPreferredAmongEquals() {
        // 场景 6b: 同级（均已校验、同传输层）时 NOT_METERED 优先于计费网络。
        val metered = candidate(cellular, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 1L, notMetered = false)
        val unmetered = candidate(102L, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 2L, notMetered = true)
        assertEquals(102L, PhysicalNetworkSelector.pickBest(listOf(metered, unmetered))?.handle)
    }

    @Test
    fun currentHandleWinsOnFullTieForDebounce() {
        // 场景 6c: 前 4 项完全相同时优先保留 currentHandle (防抖), 其次 order 更大者胜出。
        val a = candidate(101L, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 1L)
        val b = candidate(202L, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 2L)
        // 无 currentHandle 时按 order 更新者胜。
        assertEquals(202L, PhysicalNetworkSelector.pickBest(listOf(a, b))?.handle)
        // currentHandle 锚定 a 时即使 b 的 order 更大也保持 a。
        assertEquals(101L, PhysicalNetworkSelector.pickBest(listOf(a, b), currentHandle = 101L)?.handle)
        // currentHandle 不在候选中时退化为 order 规则。
        assertEquals(202L, PhysicalNetworkSelector.pickBest(listOf(a, b), currentHandle = 999L)?.handle)
    }

    @Test
    fun validatedBeatsTransportRank() {
        // 第一优先级压过传输层: 已校验蜂窝 > 未校验以太网。
        val ethRaw = candidate(303L, PhysicalNetworkSelector.TRANSPORT_ETHERNET, order = 2L, validated = false)
        val cell = candidate(cellular, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 1L)
        assertEquals(cellular, PhysicalNetworkSelector.pickBest(listOf(ethRaw, cell))?.handle)
    }

    @Test
    fun vpnAndRestrictedNetworksAreFiltered() {
        // 场景 7: VPN 网卡 (isVpn / !hasNotVpn) 与受限/无互联网网络被严格过滤。
        val vpn = candidate(501L, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 5L, isVpn = true)
        val notVpnMissing = candidate(502L, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 4L, hasNotVpn = false)
        val restricted = candidate(503L, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 3L, hasNotRestricted = false)
        val noInternet = candidate(504L, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 2L, hasInternet = false)
        assertFalse(PhysicalNetworkSelector.isEligible(vpn))
        assertFalse(PhysicalNetworkSelector.isEligible(notVpnMissing))
        assertFalse(PhysicalNetworkSelector.isEligible(restricted))
        assertFalse(PhysicalNetworkSelector.isEligible(noInternet))
        assertNull(PhysicalNetworkSelector.pickBest(listOf(vpn, notVpnMissing, restricted, noInternet)))

        // 混入合法候选时劣者被过滤, 只余合法者。
        val cell = candidate(cellular, PhysicalNetworkSelector.TRANSPORT_CELLULAR, order = 1L)
        assertEquals(
            cellular,
            PhysicalNetworkSelector.pickBest(listOf(vpn, notVpnMissing, restricted, noInternet, cell))?.handle,
        )
    }

    @Test
    fun emptyCandidateListReturnsNull() {
        assertNull(PhysicalNetworkSelector.pickBest(emptyList()))
        assertNull(PhysicalNetworkSelector.pickBest(emptyList(), currentHandle = 1L))
    }

    @Test
    fun eligibleRequiresAllFourConditions() {
        val base = candidate(1L, PhysicalNetworkSelector.TRANSPORT_WIFI, order = 1L)
        assertTrue(PhysicalNetworkSelector.isEligible(base))
        assertFalse(PhysicalNetworkSelector.isEligible(base.copy(isVpn = true)))
        assertFalse(PhysicalNetworkSelector.isEligible(base.copy(hasNotVpn = false)))
        assertFalse(PhysicalNetworkSelector.isEligible(base.copy(hasInternet = false)))
        assertFalse(PhysicalNetworkSelector.isEligible(base.copy(hasNotRestricted = false)))
    }
}