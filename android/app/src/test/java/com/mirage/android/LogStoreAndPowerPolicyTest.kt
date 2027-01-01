package com.mirage.android

import com.mirage.android.core.LogStore
import com.mirage.android.data.model.CoreInfo
import com.mirage.android.data.repository.AppFilterManager
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/**
 * Batch D 回归: LogStore O(1) 裁剪与单调版本号、内置内核兜底版本文案、息屏节能缩池。
 *
 * 为什么值得单测:
 *  1. LogStore 裁剪 —— 旧的 `while (logs.size > CAP)` 每次 append 都是 O(N) 全量
 *     遍历, 改为原子计数增减后, 裁剪边界 (恰好保留 CAP 条、最旧先出) 不得回退;
 *     generation() 是 CoreService.logJob 判断「是否有新日志、是否跳过磁盘重写」
 *     的唯一依据, 必须单调递增且 clear 不重置, 否则会漏写或误判日志。
 *  2. CoreInfo.builtin() 的兜底版本文案必须与上游 UPSTREAM_PROTOCOL_VERSION
 *     (当前 v0.19.0) 同步, 否则 :core 无加载记录时 UI 展示陈旧基线。
 *  3. 息屏节能缩池上限 minOf(4) 与 CoreService 息屏建池压限 (Batch D3) 同源。
 */
class LogStoreAndPowerPolicyTest {

    @Before
    fun setUp() {
        LogStore.clear()
    }

    @Test
    fun `append 超出容量时裁剪最旧条目`() {
        repeat(2050) { i -> LogStore.append("line-$i") }
        val all = LogStore.all()
        // CAP = 2000 (LogStore 内部常量): 保留最新 2000 条, 最旧 50 条被裁掉。
        assertEquals(2000, all.size)
        assertEquals("line-50", all.first())
        assertEquals("line-2049", all.last())
    }

    @Test
    fun `append 未超容量时不裁剪`() {
        repeat(100) { i -> LogStore.append("line-$i") }
        val all = LogStore.all()
        assertEquals(100, all.size)
        assertEquals("line-0", all.first())
    }

    @Test
    fun `generation 每次 append 单调递增且 clear 不重置`() {
        val g0 = LogStore.generation()
        repeat(10) { i -> LogStore.append("gen-$i") }
        val g1 = LogStore.generation()
        assertEquals(g0 + 10, g1)
        // clear 只清空日志环, 版本号不回退 (单调), 否则 logJob 会误判新旧。
        LogStore.clear()
        assertTrue(LogStore.generation() >= g1)
        LogStore.append("after-clear")
        assertEquals(g1 + 1, LogStore.generation())
    }

    @Test
    fun `builtin 兜底版本文案同步到 v0_19_0`() {
        val info = CoreInfo.builtin()
        assertTrue(info.isBuiltin)
        assertTrue(info.version.contains("v0.19.0"))
    }

    @Test
    fun `息屏节能缩池上限为 4 且有活跃流量时不缩`() {
        // 与 CoreService 息屏建池压限 minOf(poolSize, 4) 及息屏接收器缩池逻辑同源。
        assertEquals(
            4,
            AppFilterManager.calculateAdaptivePoolSize(
                screenOn = false, hasActiveHighTraffic = false, basePoolSize = 16
            )
        )
        assertEquals(
            16,
            AppFilterManager.calculateAdaptivePoolSize(
                screenOn = false, hasActiveHighTraffic = true, basePoolSize = 16
            )
        )
        assertEquals(
            16,
            AppFilterManager.calculateAdaptivePoolSize(
                screenOn = true, hasActiveHighTraffic = false, basePoolSize = 16
            )
        )
    }
}