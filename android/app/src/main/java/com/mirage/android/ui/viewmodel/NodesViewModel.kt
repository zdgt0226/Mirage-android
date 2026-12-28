package com.mirage.android.ui.viewmodel

import android.app.Application
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.mirage.android.data.model.Node
import com.mirage.android.data.model.NodeGroup
import com.mirage.android.data.repository.NodeRepository
import com.mirage.android.data.repository.VpnRepository
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch

class NodesViewModel(application: Application) : AndroidViewModel(application) {

    private val nodeRepo = NodeRepository.getInstance(application)
    private val vpnRepo = VpnRepository.getInstance(application)

    val nodes: StateFlow<List<Node>> = nodeRepo.nodes
    val nodeGroups: StateFlow<List<NodeGroup>> = nodeRepo.nodeGroups
    val selectedIndex: StateFlow<Int> = nodeRepo.selectedIndex
    val isTestingAll: StateFlow<Boolean> = nodeRepo.isTestingAll
    val testMethod: StateFlow<String> = nodeRepo.testMethod
    val isAutoSelect: StateFlow<Boolean> = nodeRepo.isAutoSelect
    val poolSize: StateFlow<Int> = nodeRepo.poolSize

    fun setPoolSize(size: Int) {
        nodeRepo.setPoolSize(size)
    }

    fun selectNode(index: Int) {
        nodeRepo.setSelected(index)
        val selected = nodeRepo.getSelectedNode()
        if (selected != null && vpnRepo.vpnState.value.isRunning) {
            // 热切换
            vpnRepo.switchNode(selected.uri)
        }
    }

    fun addNode(uri: String, name: String): Int {
        val node = Node(uri = uri, name = name.ifEmpty { Node.defaultName(uri) })
        return nodeRepo.addNode(node)
    }

    fun updateNode(index: Int, uri: String, name: String) {
        val node = Node(uri = uri, name = name.ifEmpty { Node.defaultName(uri) })
        nodeRepo.updateNode(index, node)
        if (index == selectedIndex.value && vpnRepo.vpnState.value.isRunning) {
            vpnRepo.switchNode(node.uri)
        }
    }

    fun toggleNodePfs(index: Int): Boolean? {
        val current = nodes.value.getOrNull(index) ?: return null
        val enabled = !current.pfs
        val updatedUri = Node.withPfs(current.uri, enabled)
        updateNode(index, updatedUri, current.name)
        return enabled
    }

    fun deleteNode(index: Int) {
        nodeRepo.removeNode(index)
    }

    fun saveNodeGroup(group: NodeGroup): Boolean = nodeRepo.saveNodeGroup(group)

    fun deleteNodeGroup(id: String): Boolean = nodeRepo.removeNodeGroup(id)

    fun testNode(index: Int) {
        viewModelScope.launch {
            nodeRepo.testNode(index)
        }
    }

    fun testAllNodes(onBestSelected: ((Node, Long) -> Unit)? = null) {
        viewModelScope.launch {
            val bestIndex = nodeRepo.testAllNodes()
            if (bestIndex != null && bestIndex in nodes.value.indices) {
                if (isAutoSelect.value) {
                    nodeRepo.setSelected(bestIndex)
                }
                val best = nodes.value[bestIndex]
                onBestSelected?.invoke(best, best.latencyMs ?: 0L)
            }
        }
    }

    /** 批量测速并返回按 RTT 排序的结果 [(node, rtt)]。 */
    fun testAllWithSort(onSorted: (List<Pair<Node, Long>>) -> Unit) {
        viewModelScope.launch {
            val results = nodeRepo.testAllNodesDetailed()
            val sorted = results.filter { it.second >= 0 }
                .map { (idx, rtt) -> (nodes.value.getOrNull(idx) ?: return@map null to 0L) to rtt }
                .filter { it.first != null }
                .map { Pair(it.first!!, it.second) }
                .sortedBy { it.second }
            onSorted(sorted)
        }
    }

    fun toggleAutoSelect() {
        nodeRepo.setAutoSelect(!isAutoSelect.value)
    }

    fun setTestMethod(method: String) {
        nodeRepo.setTestMethod(method)
    }

    fun importFromClipboard(text: String): Int {
        val extracted = nodeRepo.extractNodesFromText(text)
        if (extracted.isNotEmpty()) {
            extracted.forEach { nodeRepo.addNode(it) }
        }
        return extracted.size
    }

    /**
     * 按延迟重排节点列表并持久化，同时按 URI 精确追踪当前选中节点的新下标。
     * 返回 true 表示列表非空（已排序或本来即有序）。
     */
    fun sortByLatency(): Boolean {
        val current = nodes.value
        if (current.isEmpty()) return false
        val (sorted, newSelected) = sortNodesPreservingSelection(current, selectedIndex.value)
        val changed = sorted.indices.any { current[it].uri != sorted[it].uri } ||
            newSelected != selectedIndex.value
        if (changed) {
            nodeRepo.reorderNodes(sorted, newSelected)
        }
        return true
    }

    companion object {
        /**
         * 纯 JVM 延迟排序规则:
         * 1. 可达节点 (`testError == null && latencyMs != null && latencyMs >= 0`): 按 `latencyMs` 升序，
         *    同延迟下完整协议握手 (`latencyTcpOnly == false`) 优先于仅 TCP 测速；
         * 2. 未测速节点 (`testError == null && latencyMs == null`): 排在可达之后，保持原相对顺序；
         * 3. 不可达节点 (`testError != null` 或负数延迟): 排在末尾，保持原相对顺序。
         */
        fun sortNodesByLatency(nodes: List<Node>): List<Node> {
            if (nodes.size <= 1) return nodes
            return nodes.sortedWith(
                compareBy<Node>(
                    { node ->
                        when {
                            node.testError != null || (node.latencyMs != null && node.latencyMs < 0L) -> 2
                            node.latencyMs != null -> 0
                            else -> 1
                        }
                    },
                    { node ->
                        if (node.testError == null && node.latencyMs != null && node.latencyMs >= 0L) {
                            node.latencyMs
                        } else {
                            Long.MAX_VALUE
                        }
                    },
                    { node ->
                        if (node.testError == null && node.latencyMs != null && node.latencyMs >= 0L) {
                            if (node.latencyTcpOnly) 1 else 0
                        } else {
                            0
                        }
                    },
                ),
            )
        }

        /** 排序并按原选中节点的 URI 计算排序后的新选中下标 (无选中返回 -1)。 */
        fun sortNodesPreservingSelection(
            nodes: List<Node>,
            selectedIndex: Int,
        ): Pair<List<Node>, Int> {
            val selectedUri = nodes.getOrNull(selectedIndex)?.uri
            val sorted = sortNodesByLatency(nodes)
            val newSelected = if (selectedUri != null) {
                sorted.indexOfFirst { it.uri == selectedUri }
            } else {
                -1
            }
            return sorted to newSelected
        }
    }
}
