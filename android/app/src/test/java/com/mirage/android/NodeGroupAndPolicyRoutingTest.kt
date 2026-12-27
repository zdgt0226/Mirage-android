package com.mirage.android

import com.mirage.android.core.ConfigBackup
import com.mirage.android.core.NodeStore
import com.mirage.android.data.model.Node
import com.mirage.android.data.model.NodeGroup
import com.mirage.android.data.model.Rule
import com.mirage.android.data.model.RuleCondition
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NodeGroupAndPolicyRoutingTest {

    private fun fakeNode(name: String, ip: String): Node {
        val scheme = "mirage://"
        return Node(uri = "${scheme}pw@$ip:443?sni=example.com", name = name)
    }

    @Test
    fun resolveMembersCombinesExplicitAndRegexWithDeduplication() {
        val all = listOf(
            fakeNode("JP-Tokyo", "203.0.113.1"),
            fakeNode("US-West", "203.0.113.2"),
            fakeNode("美国-洛杉矶", "203.0.113.3"),
            fakeNode("HK-Core", "203.0.113.4"),
        )
        val group = NodeGroup(
            name = "美国优选",
            mode = NodeGroup.MODE_URLTEST,
            nodes = listOf("US-West", "MissingNode"),
            filter = "(?i)us|美国",
        )
        val resolved = group.resolveMembers(all)
        assertEquals(listOf("US-West", "美国-洛杉矶"), resolved.map { it.displayName })
    }

    @Test
    fun resolveMembersIgnoresInvalidRegexSafely() {
        val all = listOf(
            fakeNode("JP-Tokyo", "203.0.113.1"),
            fakeNode("SG-01", "203.0.113.2"),
        )
        val group = NodeGroup(
            name = "坏正则测试",
            mode = NodeGroup.MODE_FALLBACK,
            nodes = listOf("SG-01"),
            filter = "[unclosed",
        )
        assertFalse(group.isUrltest)
        assertEquals(listOf("SG-01"), group.resolveMembers(all).map { it.displayName })
    }

    @Test
    fun ruleTargetHelpersHonorProxyOnlySemantics() {
        val groupRule = Rule(action = "proxy", targetNode = "group:美国优选")
        assertTrue(groupRule.hasCustomTarget)
        assertTrue(groupRule.isGroupTarget)
        assertEquals("美国优选", groupRule.targetDisplayName)

        val nodeRule = Rule(action = "proxy", targetNode = "JP-Tokyo")
        assertTrue(nodeRule.hasCustomTarget)
        assertFalse(nodeRule.isGroupTarget)
        assertEquals("JP-Tokyo", nodeRule.targetDisplayName)

        val directRule = Rule(action = "direct", targetNode = "JP-Tokyo")
        assertFalse(directRule.hasCustomTarget)
        assertEquals("", directRule.effectiveTargetNode)
    }

    @Test
    fun backupV3RoundTripsTargetNodeAndNodeGroups() {
        val scheme = "mirage://"
        val data = ConfigBackup.BackupData(
            nodes = listOf(
                NodeStore.Node("${scheme}pw@203.0.113.10:443?sni=example.com", "US-1"),
                NodeStore.Node("${scheme}pw@203.0.113.11:443?sni=example.com", "US-2"),
            ),
            selectedIndex = 0,
            nodeGroups = listOf(
                NodeGroup(
                    id = "g_us",
                    name = "美国优选",
                    mode = NodeGroup.MODE_URLTEST,
                    nodes = listOf("US-1"),
                    filter = "(?i)^US-",
                    toleranceMs = 60L,
                ),
            ),
            rules = listOf(
                Rule(
                    id = "r_ai",
                    name = "AI",
                    action = "proxy",
                    targetNode = "group:美国优选",
                    conditions = listOf(RuleCondition("domain_suffix", "ai.example")),
                ),
            ),
            defaultAction = "proxy",
        )

        val json = ConfigBackup.exportToJson(data)
        val parsed = ConfigBackup.parseBackupJson(json)

        assertEquals(1, parsed.nodeGroups.size)
        assertEquals("美国优选", parsed.nodeGroups[0].name)
        assertEquals(NodeGroup.MODE_URLTEST, parsed.nodeGroups[0].mode)
        assertEquals(listOf("US-1"), parsed.nodeGroups[0].nodes)
        assertEquals("(?i)^US-", parsed.nodeGroups[0].filter)
        assertEquals(60L, parsed.nodeGroups[0].toleranceMs)

        assertEquals(1, parsed.rules.size)
        assertEquals("group:美国优选", parsed.rules[0].targetNode)
    }

    @Test
    fun backupV2WithoutNodeGroupsRemainsCompatible() {
        val legacyJson = """
            {
              "version": 2,
              "rules": [
                {"pattern": "legacy.example", "kind": "suffix", "action": "proxy"}
              ]
            }
        """.trimIndent()
        val parsed = ConfigBackup.parseBackupJson(legacyJson)
        assertTrue(parsed.nodeGroups.isEmpty())
        assertEquals(1, parsed.rules.size)
        assertEquals("", parsed.rules[0].targetNode)
    }
}
