package com.mirage.android

import com.mirage.android.data.model.Node
import com.mirage.android.data.repository.NodeRepository
import com.mirage.android.ui.viewmodel.NodesViewModel
import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * NodesViewModel latency sorting and selection preservation unit tests.
 * Uses RFC 5737 / example.com placeholders only.
 */
class NodeLatencySortTest {

    private fun node(
        id: Int,
        latencyMs: Long? = null,
        testError: String? = null,
        tcpOnly: Boolean = false,
    ): Node = Node(
        uri = "mirage://demo-pass@node-$id.example.com:443?sni=n$id.example.com",
        name = "Node-$id",
        latencyMs = latencyMs,
        testError = testError,
        latencyTcpOnly = tcpOnly,
    )

    @Test
    fun reachableAscendingUntestedMiddleUnreachableLast() {
        val unreachableA = node(1, latencyMs = null, testError = "Unreachable")
        val untestedA = node(2, latencyMs = null, testError = null)
        val slow = node(3, latencyMs = 240L)
        val fast = node(4, latencyMs = 45L)
        val untestedB = node(5, latencyMs = null, testError = null)
        val unreachableB = node(6, latencyMs = null, testError = "Timeout")
        val midTcp = node(7, latencyMs = 120L, tcpOnly = true)
        val midConnect = node(8, latencyMs = 120L, tcpOnly = false)

        val input = listOf(
            unreachableA,
            untestedA,
            slow,
            fast,
            untestedB,
            unreachableB,
            midTcp,
            midConnect,
        )

        val sorted = NodesViewModel.sortNodesByLatency(input)
        assertEquals(
            listOf("Node-4", "Node-8", "Node-7", "Node-3", "Node-2", "Node-5", "Node-1", "Node-6"),
            sorted.map { it.name },
        )
    }

    @Test
    fun selectedNodeIndexFollowsSelectedUriAfterSort() {
        val slowSelected = node(10, latencyMs = 300L)
        val fast = node(11, latencyMs = 35L)
        val mid = node(12, latencyMs = 95L)

        val (sorted, newIdx) = NodesViewModel.sortNodesPreservingSelection(
            nodes = listOf(slowSelected, fast, mid),
            selectedIndex = 0,
        )
        assertEquals(listOf("Node-11", "Node-12", "Node-10"), sorted.map { it.name })
        assertEquals(2, newIdx)
        assertEquals(slowSelected.uri, sorted[newIdx].uri)
    }

    @Test
    fun invalidOrUnselectedIndexRemainsMinusOne() {
        val nodes = listOf(node(20, latencyMs = 80L), node(21, latencyMs = 20L))
        val (sorted, newIdx) = NodesViewModel.sortNodesPreservingSelection(nodes, selectedIndex = -1)
        assertEquals(listOf("Node-21", "Node-20"), sorted.map { it.name })
        assertEquals(-1, newIdx)
    }

    @Test
    fun reorderClampSelectedIndexHandlesBoundsAndEmptyList() {
        assertEquals(-1, NodeRepository.clampSelectedIndex(0, size = 0))
        assertEquals(-1, NodeRepository.clampSelectedIndex(-1, size = 3))
        assertEquals(-1, NodeRepository.clampSelectedIndex(-5, size = 3))
        assertEquals(0, NodeRepository.clampSelectedIndex(0, size = 3))
        assertEquals(2, NodeRepository.clampSelectedIndex(2, size = 3))
        assertEquals(2, NodeRepository.clampSelectedIndex(9, size = 3))
    }
}
