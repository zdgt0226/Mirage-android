package com.mirage.android.ui.viewmodel

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.mirage.android.data.model.Node
import com.mirage.android.data.model.TrafficStats
import com.mirage.android.data.model.VpnState
import com.mirage.android.data.repository.NodeRepository
import com.mirage.android.data.repository.VpnRepository
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

class HomeViewModel(application: Application) : AndroidViewModel(application) {

    private val nodeRepo = NodeRepository.getInstance(application)
    private val vpnRepo = VpnRepository.getInstance(application)
    private var autoSelectJob: Job? = null

    val vpnState: StateFlow<VpnState> = vpnRepo.vpnState
    val trafficStats: StateFlow<TrafficStats> = vpnRepo.trafficStats
    val latencyMs: StateFlow<Long> = vpnRepo.latencyMs

    /** 上游是否可用。与 [vpnState] 正交 —— 详见 `VpnRepository.upstreamHealthy` 的注释。 */
    val upstreamHealthy: StateFlow<Boolean> = vpnRepo.upstreamHealthy
    val outboundMode: StateFlow<Int> = vpnRepo.outboundMode

    val selectedNode: StateFlow<Node?> = combine(nodeRepo.nodes, nodeRepo.selectedIndex) { nodes, index ->
        if (index in nodes.indices) nodes[index] else null
    }.stateIn(viewModelScope, SharingStarted.Eagerly, nodeRepo.getSelectedNode())

    init {
        viewModelScope.launch {
            nodeRepo.isAutoSelect.collect { enabled ->
                if (!enabled) {
                    autoSelectJob?.cancel()
                    autoSelectJob = null
                }
            }
        }
    }

    fun setOutboundMode(mode: Int) {
        vpnRepo.setOutboundMode(mode)
    }

    fun toggleConnection(
        onRequirePermission: () -> Unit,
        onProceedConnect: () -> Unit,
        onNoNode: () -> Unit = {},
    ) {
        if (vpnState.value is VpnState.Syncing || vpnState.value is VpnState.Stopping) {
            return
        }
        if (vpnState.value.isRunning) {
            disconnect()
        } else {
            if (autoSelectJob?.isActive == true) {
                return
            }
            val nodes = nodeRepo.nodes.value
            if (nodes.isEmpty()) {
                onNoNode()
                return
            }
            if (nodeRepo.isAutoSelect.value && nodes.size > 1) {
                autoSelectJob = viewModelScope.launch {
                    try {
                        // 连接前优选总预算封顶: testAllNodes 对全表逐个测活, 死节点
                        // 多时可空等数分钟; 10s 到期后改从已测出有效延迟的节点里
                        // 挑最快者, 一个都没有则沿用当前选中节点立即发起连接。
                        val best = withTimeoutOrNull(AUTO_SELECT_BUDGET_MS) { nodeRepo.testAllNodes() }
                        val fallbackIdx = nodeRepo.nodes.value
                            .mapIndexed { idx, n -> idx to (n.latencyMs ?: -1L) }
                            .filter { it.second >= 0L }
                            .minByOrNull { it.second }
                            ?.first
                        // 二次校验：测速期间若用户关闭了「自动优选」，绝不覆写选定节点。
                        val target = best ?: fallbackIdx
                        if (isActive && nodeRepo.isAutoSelect.value && target != null) {
                            nodeRepo.setSelected(target)
                        }
                        if (isActive) {
                            onProceedConnect()
                        }
                    } finally {
                        autoSelectJob = null
                    }
                }
            } else {
                onProceedConnect()
            }
        }
    }

    fun startVpn() {
        vpnRepo.startVpn()
    }

    fun disconnect() {
        autoSelectJob?.cancel()
        autoSelectJob = null
        vpnRepo.stopVpn()
    }

    fun checkCurrentState() {
        vpnRepo.checkCurrentState()
    }

    companion object {
        /** 连接前自动优选的总预算 (毫秒): 到期未完成则取已测最快节点或立即连接。 */
        private const val AUTO_SELECT_BUDGET_MS = 10_000L
    }
}
