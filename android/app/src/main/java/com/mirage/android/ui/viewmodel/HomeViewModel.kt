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
                        val best = nodeRepo.testAllNodes()
                        // 二次校验：测速期间若用户关闭了「自动优选」，绝不覆写选定节点。
                        if (isActive && nodeRepo.isAutoSelect.value && best != null) {
                            nodeRepo.setSelected(best)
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
}
