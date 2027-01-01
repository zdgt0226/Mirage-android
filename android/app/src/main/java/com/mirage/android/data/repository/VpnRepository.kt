package com.mirage.android.data.repository

import android.app.Activity
import android.app.Application
import android.content.Context
import android.content.Intent
import android.os.Bundle
import androidx.core.content.ContextCompat
import com.mirage.android.CoreService
import com.mirage.android.core.CoreController
import com.mirage.android.core.ICoreCallback
import com.mirage.android.data.model.TrafficStats
import com.mirage.android.data.model.VpnState
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlinx.coroutines.*
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import com.mirage.android.R

/**
 * VPN 核心连接状态与遥测数据仓库。
 */
class VpnRepository(private val context: Context) {

    private val nodeRepo = NodeRepository.getInstance(context)
    private val ruleRepo = RuleRepository.getInstance(context)
    private val dnsRepo = DnsRepository.getInstance(context)

    private val _vpnState = MutableStateFlow<VpnState>(VpnState.Syncing)
    val vpnState: StateFlow<VpnState> = _vpnState.asStateFlow()

    private val _trafficStats = MutableStateFlow(TrafficStats())
    val trafficStats: StateFlow<TrafficStats> = _trafficStats.asStateFlow()

    private val _latencyMs = MutableStateFlow(-1L)
    val latencyMs: StateFlow<Long> = _latencyMs.asStateFlow()

    private val _logs = MutableStateFlow<List<String>>(emptyList())
    val logs: StateFlow<List<String>> = _logs.asStateFlow()

    private val _connections = MutableStateFlow<List<com.mirage.android.data.model.ConnectionInfo>>(emptyList())
    val connections: StateFlow<List<com.mirage.android.data.model.ConnectionInfo>> = _connections.asStateFlow()

    /** 今日 / 本月用量。null = 还没从 :core 读到过 (未绑定或首次读取尚未返回)。 */
    private val _usageTotals = MutableStateFlow<com.mirage.android.data.model.UsageTotals?>(null)
    val usageTotals: StateFlow<com.mirage.android.data.model.UsageTotals?> = _usageTotals.asStateFlow()

    private val _recentRequests = MutableStateFlow<List<com.mirage.android.data.model.RecentRequestInfo>>(emptyList())
    val recentRequests: StateFlow<List<com.mirage.android.data.model.RecentRequestInfo>> = _recentRequests.asStateFlow()

    private val routingPrefs = context.getSharedPreferences("mirage_routing_prefs", Context.MODE_PRIVATE)
    private val _outboundMode = MutableStateFlow(routingPrefs.getInt("outbound_mode", 0))
    val outboundMode: StateFlow<Int> = _outboundMode.asStateFlow()

    private val prefs = context.getSharedPreferences("mirage_vpn_prefs", Context.MODE_PRIVATE)
    /**
     * 上游是否可用。**与 [vpnState] 是两件事, 不要合并。**
     *
     * `vpnState == Connected` 只代表内核起来了、TUN 建好了 —— `isRunning()` 读的是
     * 一个在 `start()` 成功时置位的 bool, 全链路没有任何一环检查过上游握手成功过。
     * 2026-11-09 真机: 生产节点暖池 100% `Timeout before CCS`, 内核每 15s 请求一次
     * 重启, 而界面全程显示「已连接 (加密隧道保护中)」。
     *
     * 本字段取内核的 `Engine::is_healthy()`（池连续失败 < 3 且隧道未卡死）。
     * 这个信号一直存在并经 AIDL 暴露, 但在 P3 删掉外壳看门狗之后 Kotlin 侧就没有
     * 任何消费者了 —— 算出来却不给用户看。
     *
     * 默认 true: 刚连上时池连续失败计数为 0, 不该先红一下再变绿。
     */
    private val _upstreamHealthy = MutableStateFlow(true)
    val upstreamHealthy: StateFlow<Boolean> = _upstreamHealthy.asStateFlow()

    private val _isBypassLanEnabled = MutableStateFlow(com.mirage.android.core.TunConfigStore.isBypassLanEnabled(context))
    val isBypassLanEnabled: StateFlow<Boolean> = _isBypassLanEnabled.asStateFlow()

    private val _isIpv6Enabled = MutableStateFlow(com.mirage.android.core.TunConfigStore.isIpv6Enabled(context))
    val isIpv6Enabled: StateFlow<Boolean> = _isIpv6Enabled.asStateFlow()

    private val _isBlockQuic = MutableStateFlow(prefs.getBoolean("block_quic", true))
    val isBlockQuic: StateFlow<Boolean> = _isBlockQuic.asStateFlow()

    private val _isUdpMux = MutableStateFlow(prefs.getBoolean("udp_mux", true))
    val isUdpMux: StateFlow<Boolean> = _isUdpMux.asStateFlow()

    private val scope = CoroutineScope(Dispatchers.Main + SupervisorJob())
    private var telemetryJob: Job? = null
    private var commandBusStatsJob: Job? = null
    private var commandBusReqsJob: Job? = null
    private val telemetryWakeChannel = Channel<Unit>(Channel.CONFLATED)
    private val isAppForeground = AtomicBoolean(true)
    private val isMonitorActive = AtomicBoolean(false)
    // 用 Activity 实例身份集合替代计数器：VpnRepository 懒构造时可能已错过首个 Activity 的 onStart，
    // 计数器方案会在跳入二级页面 (GeoAssetActivity 等) 且首页 onStop 时误归零并提前解绑 CoreController。
    private val startedActivityIds = java.util.Collections.newSetFromMap(
        java.util.concurrent.ConcurrentHashMap<Int, Boolean>()
    )
    private val startSequence = java.util.concurrent.atomic.AtomicLong(0L)
    @Volatile
    private var stopConfirmation: CompletableDeferred<Unit>? = null
    private var stopJob: Job? = null
    private var syncingTimeoutJob: Job? = null

    init {
        (context.applicationContext as? Application)?.registerActivityLifecycleCallbacks(object : Application.ActivityLifecycleCallbacks {
            override fun onActivityStarted(activity: Activity) {
                startedActivityIds.add(System.identityHashCode(activity))
                isAppForeground.set(true)
                CoreController.bind(context)
                // 回前台: VPN 运行中时重新确保命令总线已连接 (退后台时可能已暂停)。
                if (_vpnState.value.isRunning) {
                    com.mirage.android.core.CommandBusClient.start()
                }
                telemetryWakeChannel.trySend(Unit)
            }
            override fun onActivityStopped(activity: Activity) {
                startedActivityIds.remove(System.identityHashCode(activity))
                if (startedActivityIds.isEmpty()) {
                    isAppForeground.set(false)
                    // 最后一个 Activity 不可见时解绑 (不影响前台运行的 VPN)。
                    CoreController.unbind(context)
                    // 省电: 无可见 Activity 且监控面板未展开时暂停命令总线,
                    // 消除后台每 1s/2s 的 UDS 唤醒; telemetryJob 的后台 5s
                    // Binder 降级轮询不受影响, 遥测纠偏能力保留。
                    if (!isMonitorActive.get()) {
                        com.mirage.android.core.CommandBusClient.stop()
                    }
                }
            }
            override fun onActivityCreated(activity: Activity, savedInstanceState: Bundle?) {}
            override fun onActivityResumed(activity: Activity) {}
            override fun onActivityPaused(activity: Activity) {}
            override fun onActivitySaveInstanceState(activity: Activity, outState: Bundle) {}
            override fun onActivityDestroyed(activity: Activity) {}
        })
    }

    /**
     * 标记首页详情面板是否展开。
     * 面板收起或 App 退到后台时挂起连接列表 / 请求流的 JSON 轮询；展开时即时唤醒更新。
     */
    fun setMonitorActive(active: Boolean) {
        val prev = isMonitorActive.getAndSet(active)
        if (!prev && active) {
            // 面板展开: VPN 运行中时确保命令总线已连接 (退后台时可能已暂停)。
            if (_vpnState.value.isRunning) {
                com.mirage.android.core.CommandBusClient.start()
            }
            telemetryWakeChannel.trySend(Unit)
        }
    }

    private val callback = object : ICoreCallback.Stub() {
        override fun onStateChanged(running: Boolean) {
            scope.launch {
                syncingTimeoutJob?.cancel()
                syncingTimeoutJob = null
                if (running) {
                    // applyDns 走同步 Binder (setDnsServers), 下沉 IO 避免阻塞主线程。
                    withContext(Dispatchers.IO) { dnsRepo.applyDns() }
                    _vpnState.value = VpnState.Connected(nodeRepo.getSelectedNode())
                    startTelemetry()
                } else {
                    stopConfirmation?.complete(Unit)
                    _vpnState.value = VpnState.Disconnected
                    _connections.value = emptyList()
                    stopTelemetry()
                }
            }
        }

        override fun onLog(line: String?) {
            if (!line.isNullOrBlank()) {
                _logs.update { it.plus(line).takeLast(150) }
            }
        }

        override fun onNodeChanged(index: Int, uri: String?) {
            scope.launch {
                // [ANDROID-08] 回流前按 URI 校验: 裸下标是 :core 侧清单的事件快照,
                // 到达 UI 进程时用户可能已增删节点, 下标漂移会指向另一个节点。
                // 带 URI 时以 URI 为准查真实下标; 查不到 (如用户刚删除该节点)
                // 不覆写选中下标, 防止错选其他节点; 无 URI 时才退回按下标越界校验。
                val nodes = nodeRepo.nodes.value
                val matchedIdx = if (!uri.isNullOrBlank()) {
                    nodes.indexOfFirst { it.uri == uri }.takeIf { it >= 0 }
                } else {
                    index.takeIf { it in nodes.indices }
                }
                if (matchedIdx != null) {
                    nodeRepo.setSelected(matchedIdx)
                }
                val node = nodeRepo.getSelectedNode()
                if (_vpnState.value is VpnState.Connected) {
                    _vpnState.value = VpnState.Connected(node)
                }
            }
        }
    }

    /**
     * 广播裁决器 (纯 JVM 逻辑，无 Android 依赖，便于单元测试)。
     *
     * 针对 API < 33 动态 receiver 默认 exported、外部恶意应用可能注入广播伪造状态的防御：
     * 广播仅作为唤醒/提示信号，不作为权威状态来源。
     *
     * 规则：
     * 1. 若 [isBound] == true，必须以 AIDL 权威状态 [isCoreRunning] 为准：
     *    - [isCoreRunning] == true 时，无论收到 STARTED 还是仿冒的 STOPPED，均判定为 CONNECTED，且绝不完成停止确认；
     *    - [isCoreRunning] == false 时，属于 AIDL 权威核实的停止，判定为 DISCONNECTED；仅当广播事件为 STOPPED 时允许 completeStopConfirmation。
     * 2. 若 [isBound] == false，由于尚未与 CoreService 建立 Binder 管道，降级采信广播提示：
     *    - STARTED -> CONNECTED
     *    - STOPPED -> DISCONNECTED，但因无 AIDL 权威凭据，绝不可完成 stopConfirmation。
     * 3. 广播分支无论何种情况均不得调用 stopTelemetry()，保留遥测自愈纠偏能力（由调用层保证）。
     */
    internal object BroadcastArbiter {

        enum class TargetState {
            CONNECTED,
            DISCONNECTED,
            NO_CHANGE
        }

        data class Verdict(
            val targetState: TargetState,
            val completeStopConfirmation: Boolean
        )

        fun judge(
            action: String?,
            isBound: Boolean,
            isCoreRunning: Boolean? = null
        ): Verdict {
            if (action != CoreService.ACTION_VPN_STOPPED && action != CoreService.ACTION_VPN_STARTED) {
                return Verdict(TargetState.NO_CHANGE, completeStopConfirmation = false)
            }

            return if (isBound) {
                // 已绑定时以 AIDL 权威查询为准，彻底免疫外部仿冒广播
                if (isCoreRunning == true) {
                    Verdict(TargetState.CONNECTED, completeStopConfirmation = false)
                } else {
                    // AIDL 权威核实已停止 (isCoreRunning == false)
                    val shouldConfirmStop = (action == CoreService.ACTION_VPN_STOPPED)
                    Verdict(TargetState.DISCONNECTED, completeStopConfirmation = shouldConfirmStop)
                }
            } else {
                // 未绑定时才采信广播提示
                when (action) {
                    CoreService.ACTION_VPN_STARTED -> {
                        Verdict(TargetState.CONNECTED, completeStopConfirmation = false)
                    }
                    CoreService.ACTION_VPN_STOPPED -> {
                        // 未绑定时无 AIDL 权威确认，绝不可冒充停止确认
                        Verdict(TargetState.DISCONNECTED, completeStopConfirmation = false)
                    }
                    else -> {
                        Verdict(TargetState.NO_CHANGE, completeStopConfirmation = false)
                    }
                }
            }
        }
    }

    private val broadcastReceiver = object : android.content.BroadcastReceiver() {
        override fun onReceive(ctx: Context?, intent: Intent?) {
            val action = intent?.action ?: return
            if (action != CoreService.ACTION_VPN_STOPPED && action != CoreService.ACTION_VPN_STARTED) {
                return
            }
            scope.launch {
                syncingTimeoutJob?.cancel()
                syncingTimeoutJob = null

                // 纵深防御: 广播只作「提示」，不直接作为权威状态。
                // 收到广播后若 CoreController.isBound()，以 CoreController.isRunning() 为准决定置 Connected/Disconnected；
                // 未绑定时才采信广播。
                // 广播分支绝不调用 stopTelemetry()，避免外部伪造广播停掉唯一的纠偏轮询。
                // 只有 AIDL 权威确认的停止才可以 complete stopConfirmation 与停遥测。
                // isRunning() 是同步 Binder 调用, 可能阻塞在 :core 的 stateLock 上, 下沉 IO。
                val (isBound, isRunning) = withContext(Dispatchers.IO) {
                    val bound = CoreController.isBound()
                    bound to (if (bound) CoreController.isRunning() else null)
                }
                val verdict = BroadcastArbiter.judge(action, isBound, isRunning)

                when (verdict.targetState) {
                    BroadcastArbiter.TargetState.CONNECTED -> {
                        _vpnState.value = VpnState.Connected(nodeRepo.getSelectedNode())
                        startTelemetry()
                    }
                    BroadcastArbiter.TargetState.DISCONNECTED -> {
                        if (verdict.completeStopConfirmation) {
                            stopConfirmation?.complete(Unit)
                        }
                        _vpnState.value = VpnState.Disconnected
                        _connections.value = emptyList()
                        // 注意: 广播分支绝不在此调用 stopTelemetry()！
                        // 即使判定为 Disconnected，遥测停止也严格收归 AIDL 权威回调 (callback.onStateChanged(false))
                        // 或 stopVpn() 主动流程，保留遥测自愈纠偏能力。
                    }
                    BroadcastArbiter.TargetState.NO_CHANGE -> {}
                }
            }
        }
    }

    init {
        // 初次绑定兜底: 本仓库若在某个 Activity 已 onStart 之后才被构造
        // (ViewModel 懒初始化), 就错过了那一次 onActivityStarted。此处补一次。
        //
        // 这不会退回「进程级常驻绑定」—— 关键不变式由 onActivityStopped 保证:
        // 最后一个 Activity 不可见时必定解绑, 之后再进前台才重新绑定。
        CoreController.bind(context)
        // registerCallback 与绑定时机解耦: CoreController 缓存回调集合,
        // 并在每次 onServiceConnected 时重新注册。
        CoreController.registerCallback(callback)
        val filter = android.content.IntentFilter().apply {
            addAction(CoreService.ACTION_VPN_STOPPED)
            addAction(CoreService.ACTION_VPN_STARTED)
        }
        // 注册动态广播接收器:
        // 使用 ContextCompat.registerReceiver 统一所有 API 级别。
        // 在 Android 13+ (API 33+) 传递 Context.RECEIVER_NOT_EXPORTED；
        // 在 API < 33 上，ContextCompat 会自动注入应用专属动态权限保护，
        // 杜绝外部应用跨进程注入伪造的 VPN_STOPPED / VPN_STARTED 广播。
        ContextCompat.registerReceiver(
            context,
            broadcastReceiver,
            filter,
            ContextCompat.RECEIVER_NOT_EXPORTED
        )
        startTelemetry()

        // Syncing 初始状态超时兜底: 若在指定超时内未收到任何权威状态回调，降级置为 Disconnected 恢复按钮
        syncingTimeoutJob = scope.launch {
            delay(SYNC_TIMEOUT_MS)
            if (_vpnState.value is VpnState.Syncing) {
                android.util.Log.w("VpnRepository", "Syncing 超时 (${SYNC_TIMEOUT_MS}ms) 未收到权威同步，兜底置 Disconnected")
                _vpnState.value = VpnState.Disconnected
            }
        }
    }


    fun checkCurrentState() {
        // isRunning() 是同步 Binder 调用, 可能阻塞在 :core 的 stateLock 上 (如停止流程
        // 进行中): 整个查询与状态纠正下沉 IO, 主线程绝不因 CoreService 卡死。
        scope.launch(Dispatchers.IO) { checkCurrentStateOnIo() }
    }

    private fun checkCurrentStateOnIo() {
        // 未绑定时不要改状态。
        //
        // 绑定改为跟随 Activity 可见性后, 每次回前台都有一段 bindService 到
        // onServiceConnected 的异步窗口 (真机实测约 120–170ms)。窗口内
        // CoreController.isRunning() 恒为 false, 若照写就会把正在连接的 VPN
        // 显示成已断开, 闪一下再被 onServiceConnected 的状态同步纠正。
        // 绑定就绪后 CoreController 会主动推一次真实状态, 这里直接跳过即可。
        if (!CoreController.isBound()) {
            android.util.Log.d("Mirage", "[vpn] checkCurrentState: 尚未绑定, 等待 onServiceConnected 同步")
            return
        }
        val isRunning = CoreController.isRunning()
        android.util.Log.d("Mirage", "[vpn] checkCurrentState: isRunning=$isRunning")
        syncingTimeoutJob?.cancel()
        syncingTimeoutJob = null
        if (isRunning) {
            _vpnState.value = VpnState.Connected(nodeRepo.getSelectedNode())
            startTelemetry()
        } else if (_vpnState.value is VpnState.Connecting) {
            // :core 启动过程中 isRunning() 会短暂为 false: 保留 Connecting 过渡态,
            // 不覆盖为 Disconnected 也不停遥测, 等待启动结果回调或超时兜底。
            android.util.Log.d("Mirage", "[vpn] checkCurrentState: 连接中, 保留 Connecting 过渡态")
        } else {
            _vpnState.value = VpnState.Disconnected
            stopTelemetry()
        }
    }

    fun startVpn() {
        val selected = nodeRepo.getSelectedNode()
        if (selected == null) {
            _vpnState.value = VpnState.Error(context.getString(R.string.select_node_first))
            return
        }

        syncingTimeoutJob?.cancel()
        syncingTimeoutJob = null
        stopJob?.cancel()
        stopJob = null
        stopConfirmation?.cancel()
        stopConfirmation = null

        val seq = startSequence.incrementAndGet()
        _vpnState.value = VpnState.Connecting
        // 注入规则与 DNS 配置
        ruleRepo.applyRules()
        dnsRepo.applyDns()
        // 启动前清理残留 Fake-IP 与 DNS 缓存
        runCatching { CoreController.clearDnsCache() }

        // 统一启动 Intent 构造器 (与磁贴路径同源): DNS/IPv6/MTU/bypassLAN/QUIC/UDP Mux/
        // 分应用/规则/出站模式等配置默认一律从持久化 Store 读取, 杜绝不同启动入口
        // 携带配置不一致的漂移。
        // 注意: 节点全表不走 Intent, 见下方 pushNodesToCore 的说明。
        val intent = CoreService.buildStartIntent(context, selected.uri, startSequence = seq)
        if (android.os.Build.VERSION.SDK_INT >= android.os.Build.VERSION_CODES.O) {
            context.startForegroundService(intent)
        } else {
            context.startService(intent)
        }
        pushNodesToCore()
        startTelemetry()
    }

    /**
     * 把节点全表推送给 :core（failover 选优需要）。
     *
     * 刻意不放进启动 Intent:
     * 1. 体积无上限。订阅动辄数百个节点, 序列化后可达上百 KB, 而启动 Intent 走
     *    Binder 事务并由 ActivityManager 持有, 大订阅下会抛 TransactionTooLargeException,
     *    直接表现为 VPN 启动失败。
     * 2. 节点 URI 含明文密码, 放在 Intent 里会随 ActivityManager 状态进入 dumpsys
     *    与 bugreport。走 AIDL 则只在两个进程之间点对点传递。
     *
     * 启动 Intent 仍携带 `uri`（当前选中节点）, 因此内核在本次推送到达之前
     * 就已具备建连所需的全部信息, 不存在时序依赖。
     */
    @Volatile
    private var pushNodesJob: Job? = null

    /**
     * 把节点全表推送给 :core（failover 选优需要）。
     *
     * 刻意不放进启动 Intent:
     * 1. 体积无上限。订阅动辄数百个节点, 序列化后可达上百 KB, 而启动 Intent 走
     *    Binder 事务并由 ActivityManager 持有, 大订阅下会抛 TransactionTooLargeException,
     *    直接表现为 VPN 启动失败。
     * 2. 节点 URI 含明文密码, 放在 Intent 里会随 ActivityManager 状态进入 dumpsys
     *    与 bugreport。走 AIDL 则只在两个进程之间点对点传递。
     *
     * 推送时机由**绑定事件**驱动而非轮询重试: `:core` 是独立进程, startForegroundService
     * 之后它还要冷启动并加载数 MB 原生库。真机实测推送在 :core 起来前 0.63 秒就把
     * 10×300ms 的重试预算耗尽了, 回落到 :core 侧的陈旧 SharedPreferences 读取 ——
     * 正是这套改动想消除的东西。CoreController.runWhenConnected 在已绑定时立即执行,
     * 否则挂到 onServiceConnected 上, 不存在预算给多少的问题。
     *
     * 启动 Intent 仍携带 `uri`（当前选中节点）, 因此内核在本次推送到达之前
     * 就已具备建连所需的全部信息, 不存在时序依赖。
     */
    private fun pushNodesToCore() {
        pushNodesJob?.cancel()
        pushNodesJob = scope.launch(Dispatchers.IO) {
            val json = runCatching {
                com.mirage.android.core.NodeStore.getNodesJson(context)
            }.getOrNull() ?: return@launch
            // 同 key 覆盖: 连点连接时只保留最新快照, 避免旧快照后到覆盖新的
            CoreController.runWhenConnected(PENDING_PUSH_NODES) {
                if (!CoreController.updateNodes(json)) {
                    android.util.Log.w("VpnRepository", "节点列表推送被 :core 拒绝")
                }
            }
        }
    }

    fun stopVpn() {
        // 停止裁决依赖同步 Binder 查询 (isRunning), 停止指令本身也是 Binder 调用,
        // 都可能阻塞在 :core 的 stateLock 上: 整体下沉 IO, 主线程绝不因 CoreService 卡死。
        scope.launch(Dispatchers.IO) { stopVpnOnIo() }
    }

    private fun stopVpnOnIo() {
        // 停止后推送不再有意义, 且 :core 实例跨停止/启动存活, 迟到的推送会污染
        // 下一次连接的 serviceConfig。
        pushNodesJob?.cancel()
        pushNodesJob = null
        CoreController.cancelPending(PENDING_PUSH_NODES)

        // 仅当已绑定且内核确认未运行**且**不处于「连接中」过渡态时才直接收尾, 无需等待不存在的服务停止确认。
        // 1. 未绑定时 CoreController.isRunning() 恒为 false, 绝不可短路 (VPN 可能正在后台运行);
        // 2. 处于 Connecting 时绝不可短路: 此时 :core 可能正在建隧道, isRunning() 尚为 false,
        //    短路会丢失停止指令, 隧道几秒后建立成功, 表现为「点断开后 VPN 自己回来了」。
        if (CoreController.isBound() && !CoreController.isRunning() && _vpnState.value !is VpnState.Connecting) {
            android.util.Log.d("VpnRepository", "stopVpn: 已绑定且内核未运行、非连接中, 直接置 Disconnected")
            _vpnState.value = VpnState.Disconnected
            _connections.value = emptyList()
            stopTelemetry()
            return
        }

        val currentSeq = startSequence.get()
        val ack = CompletableDeferred<Unit>()
        stopConfirmation = ack

        stopJob?.cancel()
        stopJob = scope.launch {
            _vpnState.value = VpnState.Stopping
            // 立即停止遥测采集，避免在内核拆除中途发起高频 Binder/IPC 造成异常或错误读数
            stopTelemetry()

            // Binder 调用 (clearDnsCache / stop) 可能阻塞, 在 IO 线程执行。
            val sent = withContext(Dispatchers.IO) {
                runCatching { CoreController.clearDnsCache() }
                runCatching { CoreController.stop(context, currentSeq) }.getOrDefault(false)
            }
            android.util.Log.d("VpnRepository", "stopVpn: 指令已送出 sent=$sent, seq=$currentSeq")

            // 等待服务侧确认 (ICoreCallback.onStateChanged(false) 或 ACTION_VPN_STOPPED)
            val confirmed = withTimeoutOrNull(STOP_TIMEOUT_MS) {
                ack.await()
            }

            if (confirmed != null) {
                android.util.Log.i("VpnRepository", "stopVpn: 收到停止确认，状态置为 Disconnected")
                _vpnState.value = VpnState.Disconnected
                _connections.value = emptyList()
            } else {
                android.util.Log.w("VpnRepository", "stopVpn: 等待停止确认超时 (${STOP_TIMEOUT_MS}ms)，核验状态")
                val stillRunning = withContext(Dispatchers.IO) {
                    if (CoreController.isBound()) CoreController.isRunning() else false
                }
                if (stillRunning) {
                    android.util.Log.e("VpnRepository", "stopVpn: 超时后内核仍在运行，置为 Error")
                    _vpnState.value = VpnState.Error(context.getString(R.string.vpn_stop_timeout))
                } else {
                    android.util.Log.i("VpnRepository", "stopVpn: 超时后核验内核已停止，收尾置为 Disconnected")
                    _vpnState.value = VpnState.Disconnected
                    _connections.value = emptyList()
                }
            }
        }
    }

    fun switchNode(uri: String): Boolean {
        val success = CoreController.setNode(uri)
        if (success && _vpnState.value is VpnState.Connected) {
            _vpnState.value = VpnState.Connected(nodeRepo.getSelectedNode())
        }
        return success
    }

    /**
     * 拉一次今日 / 本月用量。**Binder 调用, 调用方须在 IO 线程。**
     *
     * 读不到 (未绑定 / Binder 异常) 时保留上一次读数: 把它覆盖成 0 会让用户以为
     * 用量被清空了。
     */
    fun refreshUsageTotals() {
        com.mirage.android.data.model.UsageTotals.fromArray(CoreController.getUsageTotals())
            ?.let { _usageTotals.value = it }
    }

    /**
     * 断开一条活跃连接。**Binder 调用, 调用方须在 IO 线程。**
     *
     * 成功后先就地摘掉这一行, 不等下一轮轮询 —— 否则用户点了「断开」, 那一行
     * 还要在列表里再挂最多两秒, 看起来像没点上。内核若因故没断成, 下一轮快照
     * 会把它重新带回来。
     */
    fun closeConnection(id: Long): Boolean {
        val ok = CoreController.closeConnection(id)
        if (ok) _connections.update { list -> list.filterNot { it.id == id } }
        return ok
    }

    fun clearLogs() {
        _logs.value = emptyList()
        com.mirage.android.core.LogStore.clear()
        CoreController.clearNativeLogs()
    }

    fun setLogLevel(level: com.mirage.android.data.model.LogLevel): Boolean {
        val levelStr = when (level) {
            com.mirage.android.data.model.LogLevel.ALL, com.mirage.android.data.model.LogLevel.DEBUG -> "debug"
            com.mirage.android.data.model.LogLevel.TRACE -> "trace"
            com.mirage.android.data.model.LogLevel.INFO -> "info"
            com.mirage.android.data.model.LogLevel.WARN -> "warn"
            com.mirage.android.data.model.LogLevel.ERROR -> "error"
        }
        return CoreController.setLogLevel(levelStr)
    }

    fun setBypassLanEnabled(enabled: Boolean) {
        _isBypassLanEnabled.value = enabled
        com.mirage.android.core.TunConfigStore.setBypassLanEnabled(context, enabled)
    }

    fun setIpv6Enabled(enabled: Boolean) {
        _isIpv6Enabled.value = enabled
        com.mirage.android.core.TunConfigStore.setIpv6Enabled(context, enabled)
    }

    fun setBlockQuic(block: Boolean): Boolean {
        _isBlockQuic.value = block
        prefs.edit().putBoolean("block_quic", block).apply()
        return CoreController.setBlockQuic(block)
    }

    fun setUdpMux(enabled: Boolean): Boolean {
        _isUdpMux.value = enabled
        prefs.edit().putBoolean("udp_mux", enabled).apply()
        return CoreController.setUdpMux(enabled)
    }

    fun setOutboundMode(mode: Int): Boolean {
        _outboundMode.value = mode
        routingPrefs.edit().putInt("outbound_mode", mode).apply()
        return CoreController.setOutboundMode(mode)
    }

    private fun startTelemetry() {
        com.mirage.android.core.CommandBusClient.start()
        if (commandBusStatsJob?.isActive != true) {
            commandBusStatsJob = scope.launch(Dispatchers.Main) {
                com.mirage.android.core.CommandBusClient.statsFlow.collect { stats ->
                    _trafficStats.value = stats
                }
            }
        }
        if (commandBusReqsJob?.isActive != true) {
            commandBusReqsJob = scope.launch(Dispatchers.Main) {
                com.mirage.android.core.CommandBusClient.recentRequestsFlow.collect { reqs ->
                    _recentRequests.value = reqs
                }
            }
        }

        telemetryJob?.cancel()
        telemetryJob = scope.launch(Dispatchers.IO) {
            var tick = 0L
            var lastConnJson = ""
            var lastReqsJson = ""
            while (isActive) {
                tick++
                val isRunning = CoreController.isRunning()
                if (isRunning) {
                    if (_vpnState.value !is VpnState.Connected) {
                        withContext(Dispatchers.Main) {
                            _vpnState.value = VpnState.Connected(nodeRepo.getSelectedNode())
                        }
                    }

                    val foreground = isAppForeground.get()
                    val monitorActive = isMonitorActive.get()
                    val isBusConnected = com.mirage.android.core.CommandBusClient.isConnected.value

                    // 1. 基础流量与延迟统计:
                    // 若命令总线已通过 Unix Domain Socket 建立流式推送，则跳过 Binder IPC 轮询；未连接时降级走 Binder 采样
                    if (foreground || tick % 5 == 0L) {
                        if (!isBusConnected) {
                            val statsArr = CoreController.getStats()
                            if (!isActive) break
                            if (statsArr != null && statsArr.size >= 7) {
                                _trafficStats.value = TrafficStats.fromArray(statsArr)
                            }
                        }
                        val lat = CoreController.latencyMs()
                        val healthy = CoreController.isHealthy()
                        if (!isActive) break
                        _latencyMs.value = lat
                        // 与延迟同节拍取健康位。只在确认 isRunning 的分支里取:
                        // 未运行时内核返回 false, 照搬会在断开瞬间闪一下「上游不可用」。
                        _upstreamHealthy.value = healthy
                    }

                    // 2. 活跃连接 / 近期请求拉取:
                    // 仅当处于前台且详情面板展开 (isMonitorActive = true) 时才拉取与解析 JSON。
                    //
                    // 这里原先还有一次 recentLogs() 拉取。Compose 外壳里没有日志页, _logs
                    // 没有任何读者, 面板一展开就每两秒白做一次 Binder 往返 —— 已去掉。
                    // _logs 仍由 onLog 回调增量维护, 将来补日志页时数据是现成的。
                    if (foreground && monitorActive) {
                        if (tick % 2 == 0L) {
                            val connJson = CoreController.getConnectionsJson()
                            if (connJson != lastConnJson) {
                                lastConnJson = connJson
                                if (connJson.isNotBlank() && connJson != "[]") {
                                    val parsedList = mutableListOf<com.mirage.android.data.model.ConnectionInfo>()
                                    runCatching {
                                        val arr = org.json.JSONArray(connJson)
                                        for (i in 0 until arr.length()) {
                                            parsedList.add(com.mirage.android.data.model.ConnectionInfo.fromJson(arr.getJSONObject(i)))
                                        }
                                    }
                                    _connections.value = parsedList
                                } else {
                                    _connections.value = emptyList()
                                }
                            }
                        }

                        // 最近请求流: 若命令总线未连接，降级走 Binder 轮询；总线已推送则无需 Binder 调取
                        if (!isBusConnected) {
                            if (tick % 2 == 0L || lastReqsJson.isEmpty()) {
                                val reqsJson = CoreController.getRecentRequestsJson()
                                if (reqsJson != lastReqsJson) {
                                    lastReqsJson = reqsJson
                                    if (reqsJson.isNotBlank() && reqsJson != "[]") {
                                        val parsedReqs = mutableListOf<com.mirage.android.data.model.RecentRequestInfo>()
                                        runCatching {
                                            val arr = org.json.JSONArray(reqsJson)
                                            for (i in 0 until arr.length()) {
                                                parsedReqs.add(com.mirage.android.data.model.RecentRequestInfo.fromJson(arr.getJSONObject(i)))
                                            }
                                        }
                                        _recentRequests.value = parsedReqs
                                    } else {
                                        _recentRequests.value = emptyList()
                                    }
                                }
                            }
                        }
                    }
                } else if (CoreController.isBound()) {
                    if (_vpnState.value !is VpnState.Disconnected && _vpnState.value !is VpnState.Connecting && _vpnState.value !is VpnState.Stopping) {
                        withContext(Dispatchers.Main) {
                            _vpnState.value = VpnState.Disconnected
                        }
                    }
                }

                // 自适应等待: 前台 1000ms, 后台 5000ms; 用户切入监控页或回到前台时通过 channel 即时唤醒
                val intervalMs = if (isAppForeground.get()) 1000L else 5000L
                withTimeoutOrNull(intervalMs) {
                    telemetryWakeChannel.receive()
                }
            }
        }
    }

    private fun stopTelemetry() {
        telemetryJob?.cancel()
        telemetryJob = null
        commandBusStatsJob?.cancel()
        commandBusStatsJob = null
        commandBusReqsJob?.cancel()
        commandBusReqsJob = null
        com.mirage.android.core.CommandBusClient.stop()
        _trafficStats.value = TrafficStats()
        _latencyMs.value = -1L
        // 归位。不复位的话下次连上会带着上一次会话的「上游不可用」先红一下。
        _upstreamHealthy.value = true
    }

    fun destroy() {
        syncingTimeoutJob?.cancel()
        syncingTimeoutJob = null
        stopJob?.cancel()
        stopJob = null
        stopConfirmation?.cancel()
        stopConfirmation = null
        stopTelemetry()
        runCatching { context.unregisterReceiver(broadcastReceiver) }
        CoreController.unregisterCallback(callback)
        CoreController.unbind(context)
    }

    companion object {
        /** 停止等待确认超时 (毫秒) */
        const val STOP_TIMEOUT_MS = 4000L
        /** 初次同步 Syncing 超时兜底 (毫秒) */
        const val SYNC_TIMEOUT_MS = 4000L

        /** CoreController 待办动作的 key: 节点全表推送。同 key 覆盖, 只保留最新快照。 */
        private const val PENDING_PUSH_NODES = "pushNodes"
        @Volatile
        private var instance: VpnRepository? = null

        fun getInstance(context: Context): VpnRepository {
            return instance ?: synchronized(this) {
                instance ?: VpnRepository(context.applicationContext).also { instance = it }
            }
        }
    }
}
