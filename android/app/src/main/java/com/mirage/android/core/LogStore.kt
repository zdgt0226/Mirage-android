package com.mirage.android.core

import android.util.Log
import java.util.concurrent.ConcurrentLinkedDeque
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/** 内存日志环 (App 日志面板 + Android Logcat 输出)。 */
object LogStore {
    private val logs = ConcurrentLinkedDeque<String>()
    private const val CAP = 2000

    /**
     * 当前条数的 O(1) 计数器。
     * ConcurrentLinkedDeque.size 是 O(N) (遍历整条链), 旧的 `while (logs.size > CAP)`
     * 每次 append 都要全量遍历; 改为原子计数增减, 超限才弹出一个最旧条目。
     */
    private val count = AtomicInteger(0)

    /**
     * 单调版本号: 每次 [append] +1, 永不回退 (clear 也不归零)。
     * CoreService.logJob 以它判断「是否有新日志」, 无变化时跳过 core.log 磁盘重写。
     */
    private val generationCounter = AtomicLong(0L)

    fun append(line: String) {
        // 纯 JVM 单测中 android.util.Log 是 stub (调用即抛), runCatching 包裹使
        // LogStore 可被纯 JVM 单测直接覆盖; 真机上 Log.i 不抛, 行为不变。
        runCatching { Log.i("Mirage", line) }
        logs.addLast(line)
        if (count.incrementAndGet() > CAP && logs.pollFirst() != null) {
            count.decrementAndGet()
        }
        generationCounter.incrementAndGet()
    }

    /** 单调递增版本号, 每次 [append] 加一 (详见 [generationCounter])。 */
    fun generation(): Long = generationCounter.get()

    fun all(): List<String> = logs.toList()

    fun clear() {
        logs.clear()
        count.set(0)
    }
}
