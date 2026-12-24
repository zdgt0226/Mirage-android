package com.mirage.android.core

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import com.mirage.android.CoreService
import kotlinx.coroutines.flow.MutableStateFlow
import java.util.concurrent.CopyOnWriteArraySet

/**
 * CoreController: App (UI) 侧的控制层客户端。
 * 通过 AIDL 绑定 :core 进程的 CoreService, 所有内核操作都走这里。
 */
object CoreController {

    @Volatile
    private var service: ICoreService? = null
    @Volatile
    private var bound = false
    @Volatile
    private var ctx: Context? = null
    private val callbacks = CopyOnWriteArraySet<ICoreCallback>()
    @Volatile
    private var currentBinder: IBinder? = null
    private val connectLock = Any()

    /**
     * 绑定就绪后要补跑的动作。
     *
     * `:core` 是独立进程, `startForegroundService` 之后它还要冷启动、加载数 MB 原生库,
     * 期间 binder 尚不可用。对这种情况轮询重试是错的 —— 预算给小了必然失败
     * (真机实测: 推送在 :core 起来前 0.63 秒就耗尽了 10×300ms), 给大了又平白拖延。
     * 正确做法是挂在 onServiceConnected 上, 由绑定事件驱动。
     *
     * 同一 key 的动作后者覆盖前者: 重复入队只保留最新意图 (如最新的节点快照)。
     */
    private val pendingOnConnect = java.util.concurrent.ConcurrentHashMap<String, () -> Unit>()

    private val deathRecipient: IBinder.DeathRecipient = object : IBinder.DeathRecipient {
        override fun binderDied() {
            synchronized(connectLock) {
                currentBinder?.unlinkToDeath(this, 0)
                currentBinder = null
                service = null
                bound = false
            }
            running.value = false
            // [ANDROID-09] 不清 bindRequested: binderDied 只表示远端服务实例死亡,
            // bindService 注册的 ServiceConnection 依然有效 (见 bindRequested 的说明)。
            callbacks.forEach { cb -> runCatching { cb.onStateChanged(false) } }
        }
    }

    /** 内核运行状态 (UI 轮询/回调更新)。 */
    val running = MutableStateFlow(false)

    private val conn = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName?, binder: IBinder?) {
            val s = ICoreService.Stub.asInterface(binder)
            val actions: List<Map.Entry<String, () -> Unit>>
            synchronized(connectLock) {
                service = s
                bound = true
                currentBinder = binder
                actions = pendingOnConnect.entries.toList()
                pendingOnConnect.clear()
            }
            runCatching { binder?.linkToDeath(deathRecipient, 0) }

            // 重新注册所有待生效回调
            callbacks.forEach { cb ->
                runCatching { s.registerCallback(cb) }
            }
            // 立即同步一次状态
            runCatching {
                val isRun = s.isRunning
                running.value = isRun
                callbacks.forEach { cb -> runCatching { cb.onStateChanged(isRun) } }
            }

            android.util.Log.d("CoreController", "onServiceConnected")
            // 补跑绑定期间入队的动作
            actions.forEach { (key, action) ->
                runCatching { action() }
                    .onFailure { android.util.Log.w("CoreController", "待执行动作 $key 失败: ${it.message}") }
            }
        }

        override fun onServiceDisconnected(name: ComponentName?) {
            synchronized(connectLock) {
                runCatching { currentBinder?.unlinkToDeath(deathRecipient, 0) }
                currentBinder = null
                service = null
                bound = false
            }
            running.value = false
            // [ANDROID-09] 不清 bindRequested: onServiceDisconnected 只表示远端服务实例
            // 断开, ServiceConnection 依然有效, 服务恢复时系统会自动回调
            // onServiceConnected; 此时清零会让 unbind() 短路跳过 unbindService(conn)。
            callbacks.forEach { cb -> runCatching { cb.onStateChanged(false) } }
        }
    }

    /**
     * 是否已发起过 bindService (与 [bound] 不同: 后者表示 onServiceConnected 已回调)。
     *
     * unbindService 对未绑定的 connection 会抛 IllegalArgumentException, 因此必须
     * 单独记录「已请求绑定」这个事实, 不能复用 bound。
     *
     * [ANDROID-09] 该标志只在 [bind] 成功注册时置 true, 且只在 [unbind] 调用
     * unbindService(conn) 之后置 false。onServiceDisconnected / binderDied **不得**
     * 清零: 它们只表示远端服务实例断开, 而 Android 侧经 bindService 注册的
     * ServiceConnection 依然有效, 系统会在服务恢复时自动回调 onServiceConnected。
     * 若在断开时清零, 后续 unbind() 会因 !bindRequested 短路跳过 unbindService(conn),
     * 造成绑定泄漏 —— BIND_AUTO_CREATE 这条保活引用永远撤不掉, :core 进程无法退出。
     */
    @Volatile
    private var bindRequested = false

    /**
     * 绑定 :core 进程服务。
     *
     * 绑定生命周期跟随 **Activity 可见性**, 不再跟随进程 —— 见 [unbind] 的说明。
     */
    fun bind(context: Context) {
        if (bindRequested) return
        ctx = context.applicationContext
        val intent = Intent(context, CoreService::class.java)
        val ok = runCatching {
            context.applicationContext.bindService(intent, conn, Context.BIND_AUTO_CREATE)
        }.getOrDefault(false)
        bindRequested = ok
        android.util.Log.d("CoreController", "bind() -> requested=$ok")
    }

    /**
     * 解绑 :core。
     *
     * 关键点: 这**不会**停掉正在运行的 VPN。CoreService 是用 startForegroundService
     * 起的 started service, 只有 stopSelf/stopService 能终止它; 解绑只撤掉
     * BIND_AUTO_CREATE 这条「保活」引用。
     *
     * 因此:
     * - VPN 运行中 → 解绑后服务照常运行, 隧道不受影响
     * - VPN 已停止 → 解绑后没有任何引用, :core 进程随之退出, 其 SharedPreferences
     *   进程内缓存一并释放 (这正是跨进程配置陈旧问题的根因)
     */
    fun unbind(context: Context) {
        if (!bindRequested) return
        runCatching { context.applicationContext.unbindService(conn) }
            .onFailure { android.util.Log.w("CoreController", "unbindService 失败: ${it.message}") }
        bindRequested = false
        android.util.Log.d("CoreController", "unbind() 完成")
        synchronized(connectLock) {
            runCatching { currentBinder?.unlinkToDeath(deathRecipient, 0) }
            currentBinder = null
            service = null
            bound = false
        }
    }

    /**
     * 切换/导入/重置内核后重启 :core 进程 ([ANDROID-04])。
     *
     * 自定义 .so 一旦被 System.load 装载, 其文件内容就无法对运行中的进程安全地
     * 原地替换 (mmap 文件被截断 -> SIGBUS)。新内核真正生效的唯一可靠办法是杀掉
     * 整个 :core 进程, 由下次连接/重连拉起全新进程重新执行 NativeLoader.load()。
     *
     * 步骤:
     * 1. 发送 ACTION_RELOAD_CORE_PROCESS —— :core 自行安全拆除 VPN 后 stopSelf +
     *    killProcess 退出 (见 CoreService.onStartCommand); 若 :core 未在运行,
     *    startService 只会短暂拉起一个空壳实例并在收到该 action 后自行终止,
     *    副作用可忽略;
     * 2. unbind 解除当前 UI 绑定, 避免系统旧连接残留或回调继续流入 UI;
     * 3. 短暂延迟后重新绑定, 恢复 UI 状态监听 (VpnRepository 在下次连接时也会
     *    重新 bind, 此处只是兼保)。
     */
    fun restartCoreProcess(context: Context) {
        val appCtx = context.applicationContext
        val intent = Intent(appCtx, CoreService::class.java).apply {
            action = CoreService.ACTION_RELOAD_CORE_PROCESS
        }
        runCatching { appCtx.startService(intent) }
            .onFailure { android.util.Log.w("CoreController", "restartCoreProcess: 发送内核切换请求失败: ${it.message}") }
        unbind(appCtx)
        android.os.Handler(android.os.Looper.getMainLooper()).postDelayed({
            bind(appCtx)
        }, 300L)
    }

    fun isBound(): Boolean = bound && service != null

    /**
     * 绑定就绪时执行 [action]; 若已就绪则立即执行。
     *
     * [key] 相同的重复调用只保留最后一次 —— 避免连点连接时堆积多个陈旧动作。
     */
    fun runWhenConnected(key: String, action: () -> Unit) {
        val runNow = synchronized(connectLock) {
            if (isBound()) {
                true
            } else {
                pendingOnConnect[key] = action
                false
            }
        }
        if (runNow) {
            runCatching { action() }
                .onFailure { android.util.Log.w("CoreController", "动作 $key 失败: ${it.message}") }
        }
    }

    /** 撤销尚未执行的待办动作 (如用户已停止, 推送不再有意义)。 */
    fun cancelPending(key: String) {
        synchronized(connectLock) {
            pendingOnConnect.remove(key)
        }
    }

    private inline fun <T> call(block: (ICoreService) -> T): T? {
        val s = service ?: return null
        return try { block(s) } catch (e: Exception) { null }
    }

    // ── 控制 ──
    fun stop(context: Context? = null, stopSeq: Long = 0L): Boolean {
        if (context != null) {
            ctx = context.applicationContext
        }
        val s = service
        if (s != null) {
            val ok = runCatching {
                s.stop()
                true
            }.getOrDefault(false)
            if (ok) {
                android.util.Log.d("CoreController", "stop() via AIDL succeeded")
                return true
            }
            android.util.Log.w("CoreController", "stop() via AIDL failed, falling back to Intent")
        }

        // 降级通道: service 未就绪/未绑定时通过显式 Intent 发送 ACTION_STOP
        val targetCtx = context?.applicationContext ?: ctx
        if (targetCtx != null) {
            val intent = Intent(targetCtx, CoreService::class.java).apply {
                action = CoreService.ACTION_STOP
                if (stopSeq > 0) {
                    putExtra("stop_sequence", stopSeq)
                }
            }
            val ok = runCatching {
                targetCtx.startService(intent) != null
            }.getOrDefault(false)
            android.util.Log.d("CoreController", "stop() via startService fallback, seq=$stopSeq, result=$ok")
            return ok
        }

        android.util.Log.w("CoreController", "stop() failed: no service and no applicationContext")
        return false
    }
    fun setNode(uri: String): Boolean = call { it.setNode(uri) } ?: false
    fun setPoolSize(poolSize: Int): Boolean = call { it.setPoolSize(poolSize) } ?: false
    fun getPoolSize(): Int = call { it.poolSize } ?: 16
    fun setRules(json: String): Boolean = call { it.setRules(json) } ?: false
    fun getRuleHits(): String = call { it.ruleHits } ?: "[]"
    fun resetRuleHits(): Boolean = call { it.resetRuleHits() } ?: false
    fun setLogLevel(level: String): Boolean = call { it.setLogLevel(level) } ?: false
    fun setBlockQuic(block: Boolean): Boolean = call { it.setBlockQuic(block) } ?: false
    fun isBlockQuic(): Boolean = call { it.isBlockQuic } ?: true
    fun setUdpMux(enabled: Boolean): Boolean = call { it.setUdpMux(enabled) } ?: false
    fun isUdpMux(): Boolean = call { it.isUdpMux } ?: true
    fun clearDnsCache(): Boolean = call { it.clearDnsCache() } ?: false
    fun setDnsServers(directDns: String, remoteDns: String): Boolean =
        call { it.setDnsServers(directDns, remoteDns) } ?: false
    fun getDirectDns(): String = call { it.directDns } ?: "223.5.5.5"
    fun getRemoteDns(): String = call { it.remoteDns } ?: "1.1.1.1"

    // ── 状态 ──
    fun isRunning(): Boolean = call { it.isRunning() } ?: false
    fun isHealthy(): Boolean = call { it.isHealthy() } ?: false
    fun latencyMs(): Long = call { it.latencyMs() } ?: -1
    fun getStats(): DoubleArray? = call { it.stats }
    /** 未绑定或 Binder 异常时返回 null —— 调用方据此保留上一次读数, 而不是显示成 0。 */
    fun getUsageTotals(): LongArray? = call { it.usageTotals }
    fun getConnectionsJson(): String = call { it.connectionsJson } ?: "[]"
    fun recentLogs(): Array<String> = call { it.recentLogs() } ?: emptyArray()
    fun testNode(uri: String, timeoutMs: Int): Long = call { it.testNode(uri, timeoutMs) } ?: -1
    /**
     * 让 :core 加载 Geo 文件。未绑定或 Binder 异常时返回 null。
     *
     * **不得回退 MirageNative**: UI 进程未绑定时回退 loadGeoFiles 会触发
     * System.loadLibrary("mirage_jni") 在 UI 进程装载内核, 两个进程各持一份
     * 互相独立且互相伤害的内核状态。调用方 (GeoManager) 据本进程是否已装载
     * 内核自行决定是否直接走 JNI。
     */
    fun loadGeoFiles(geositePath: String = "", geoipPath: String = ""): String? =
        call { it.loadGeoFiles(geositePath, geoipPath) }
    /** 未绑定或 Binder 异常时返回空 JSON, 同样不得回退在 UI 进程装载 .so。 */
    fun getGeoTagsDetail(): String = call { it.geoTagsDetail } ?: "{}"
    fun getDiagnosticSnapshotJson(): String =
        call { it.diagnosticSnapshotJson } ?: "{}"
    /**
     * 清空内核日志。**未绑定或 Binder 异常时返回 false, 不得回退 true。**
     *
     * 原实现是 `?: true`: :core 崩了、还没就绪、或 Binder 抛异常时一律报成功,
     * 调用方 (VpnRepository.clearLogs) 以为已清空, 跨进程中断被彻底掩盖。
     * 本文件其余 call 包装的默认值都偏向失败侧 (isHealthy ?: false、testNode ?: -1、
     * closeAllConnections ?: 0), 只有这一个反着来。
     */
    fun clearNativeLogs(): Boolean =
        call { it.clearNativeLogs() } ?: false
    fun closeConnection(id: Long): Boolean {
        if (CommandBusClient.isConnected.value) {
            CommandBusClient.sendCloseConnection(id)
            return true
        }
        return call { it.closeConnection(id) } ?: false
    }
    fun closeAllConnections(): Int =
        call { it.closeAllConnections() } ?: 0
    fun setOutboundMode(mode: Int): Boolean =
        call { it.setOutboundMode(mode) } ?: false
    fun getRecentRequestsJson(): String =
        call { it.recentRequestsJson } ?: "[]"
    fun setAutoReconnect(enabled: Boolean): Boolean = call { it.setAutoReconnect(enabled) } ?: false
    fun isAutoReconnect(): Boolean = call { it.isAutoReconnect } ?: true
    fun setCheckInterval(interval: Int): Boolean = call { it.setCheckInterval(interval) } ?: false
    fun setFailoverMode(mode: String): Boolean = call { it.setFailoverMode(mode) } ?: false
    fun getFailoverMode(): String = call { it.failoverMode } ?: "best"
    fun updateNodes(nodesJson: String): Boolean = call { it.updateNodes(nodesJson) } ?: false
    fun getCoreVersion(): String = call { it.coreVersion } ?: ""

    fun registerCallback(cb: ICoreCallback) {
        callbacks.add(cb)
        service?.let { s -> runCatching { s.registerCallback(cb) } }
    }

    fun unregisterCallback(cb: ICoreCallback) {
        callbacks.remove(cb)
        service?.let { s -> runCatching { s.unregisterCallback(cb) } }
    }
}
