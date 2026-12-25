package com.mirage.android

import com.mirage.android.core.ConfigBackup
import com.mirage.android.core.NodeStore
import com.mirage.android.data.model.AppFilterConfig
import com.mirage.android.data.model.AppFilterMode
import com.mirage.android.data.model.Rule
import com.mirage.android.data.model.RuleCondition
import org.json.JSONException
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

/**
 * ConfigBackup v3 序列化/反序列化、v2 向后兼容、安全校验与合并去重单测。
 * 全部测试端点严格使用 RFC 5737 / RFC 3849 / example.com 保留地址。
 */
class ConfigBackupTest {

    @Test
    fun v3FullRoundTripPreservesCompositeRulesTunAndAppFilter() {
        val original = ConfigBackup.BackupData(
            nodes = listOf(
                NodeStore.Node(
                    uri = "mirage://demo-pass@203.0.113.10:443?sni=cdn.example.com",
                    name = "Test-V4",
                ),
                NodeStore.Node(
                    uri = "mirage://demo-pass-2@[2001:db8::10]:8443?sni=edge.example.com",
                    name = "Test-V6",
                ),
            ),
            selectedIndex = 1,
            rules = listOf(
                Rule(
                    id = "rule_composite_and",
                    name = "Work Intranet HTTPS",
                    enabled = true,
                    logic = "AND",
                    conditions = listOf(
                        RuleCondition("domain_suffix", "corp.example.com"),
                        RuleCondition("port", "443"),
                        RuleCondition("protocol", "tcp"),
                    ),
                    action = "direct",
                ),
                Rule(
                    id = "rule_composite_or_disabled",
                    name = "Blocked Trackers",
                    enabled = false,
                    logic = "OR",
                    conditions = listOf(
                        RuleCondition("geosite", "category-ads-all"),
                        RuleCondition("ip_cidr", "198.51.100.0/24"),
                    ),
                    action = "block",
                ),
            ),
            defaultAction = "proxy",
            directDns = "223.5.5.5",
            remoteDns = "1.1.1.1",
            geositeUrl = "https://assets.example.com/geosite.dat",
            geoipUrl = "https://assets.example.com/geoip.dat",
            outboundMode = 1,
            enableIpv6 = false,
            bypassLan = false,
            mtu = 1420,
            tcpIdleTimeoutSec = 600,
            batchSize = 64,
            blockQuic = false,
            udpMux = false,
            appFilter = AppFilterConfig(
                enabled = true,
                mode = AppFilterMode.ALLOW,
                selectedPackages = setOf("com.example.alpha", "com.example.beta"),
            ),
            autoReconnect = false,
            failoverMode = "next",
            testMethod = "connect",
            poolSize = 32,
        )

        val json = ConfigBackup.exportToJson(original)
        val raw = JSONObject(json)
        assertEquals(3, raw.getInt("version"))
        assertEquals("mirage-android", raw.getString("app"))

        val parsed = ConfigBackup.parseBackupJson(json)
        assertEquals(3, parsed.version)
        assertEquals(original.nodes, parsed.nodes)
        assertEquals(1, parsed.selectedIndex)
        assertEquals(2, parsed.rules.size)

        val r0 = parsed.rules[0]
        assertEquals("rule_composite_and", r0.id)
        assertEquals("Work Intranet HTTPS", r0.name)
        assertTrue(r0.enabled)
        assertEquals("AND", r0.logic)
        assertEquals("direct", r0.action)
        assertEquals(
            listOf(
                RuleCondition("domain_suffix", "corp.example.com"),
                RuleCondition("port", "443"),
                RuleCondition("protocol", "tcp"),
            ),
            r0.effectiveConditions,
        )

        val r1 = parsed.rules[1]
        assertEquals("rule_composite_or_disabled", r1.id)
        assertEquals("Blocked Trackers", r1.name)
        assertFalse(r1.enabled)
        assertEquals("OR", r1.logic)
        assertEquals("block", r1.action)
        assertEquals(
            listOf(
                RuleCondition("geosite", "category-ads-all"),
                RuleCondition("ip_cidr", "198.51.100.0/24"),
            ),
            r1.effectiveConditions,
        )

        assertEquals("proxy", parsed.defaultAction)
        assertEquals("223.5.5.5", parsed.directDns)
        assertEquals("1.1.1.1", parsed.remoteDns)
        assertEquals("https://assets.example.com/geosite.dat", parsed.geositeUrl)
        assertEquals("https://assets.example.com/geoip.dat", parsed.geoipUrl)
        assertEquals(1, parsed.outboundMode)
        assertEquals(false, parsed.enableIpv6)
        assertEquals(false, parsed.bypassLan)
        assertEquals(1420, parsed.mtu)
        assertEquals(600, parsed.tcpIdleTimeoutSec)
        assertEquals(64, parsed.batchSize)
        assertEquals(false, parsed.blockQuic)
        assertEquals(false, parsed.udpMux)
        assertEquals(
            AppFilterConfig(
                enabled = true,
                mode = AppFilterMode.ALLOW,
                selectedPackages = setOf("com.example.alpha", "com.example.beta"),
            ),
            parsed.appFilter,
        )
        assertEquals(false, parsed.autoReconnect)
        assertEquals("next", parsed.failoverMode)
        assertEquals("connect", parsed.testMethod)
        assertEquals(32, parsed.poolSize)
    }

    @Test
    fun legacyV2BackupParsesWithFullBackwardCompatibility() {
        val v2Json = """
            {
              "app": "mirage-android",
              "version": 2,
              "nodes": [
                { "uri": "mirage://legacy-pass@192.0.2.5:443?sni=legacy.example.com", "name": "Legacy-Node" }
              ],
              "selected_index": 0,
              "rules": [
                { "type": "domain", "kind": "suffix", "pattern": "example.com", "action": "proxy" },
                { "type": "domain", "kind": "exact", "pattern": "exact.example.com", "action": "direct" },
                { "type": "domain", "kind": "keyword", "pattern": "internal", "action": "direct" },
                { "type": "domain", "kind": "regex", "pattern": "^ads\\..*", "action": "block" },
                { "type": "ip", "kind": "cidr", "pattern": "198.51.100.0/24", "action": "direct" },
                { "type": "geo", "kind": "geosite", "pattern": "cn", "action": "direct" },
                { "type": "geo", "kind": "geoip", "pattern": "private", "action": "direct" },
                { "type": "port", "kind": "port", "pattern": "443", "action": "proxy" },
                { "type": "proto", "kind": "protocol", "pattern": "udp", "action": "block" },
                { "type": "domain", "kind": "suffix", "pattern": "   ", "action": "proxy" }
              ],
              "default_action": "direct",
              "direct_dns": "223.5.5.5",
              "remote_dns": "1.1.1.1",
              "geosite_url": "https://mirror.example.com/geosite.dat",
              "geoip_url": "https://mirror.example.com/geoip.dat",
              "enable_ipv6": true,
              "block_quic": true,
              "udp_mux": false,
              "auto_reconnect": true,
              "failover_mode": "best",
              "test_method": "tcp",
              "pool_size": 8
            }
        """.trimIndent()

        val parsed = ConfigBackup.parseBackupJson(v2Json)
        assertEquals(2, parsed.version)
        assertEquals(1, parsed.nodes.size)
        assertEquals("Legacy-Node", parsed.nodes[0].name)
        assertEquals(0, parsed.selectedIndex)

        // 空白 pattern 的规则应被跳过，其余 9 条单条件规则均转换为标准 RuleCondition
        assertEquals(9, parsed.rules.size)
        assertEquals(listOf(RuleCondition("domain_suffix", "example.com")), parsed.rules[0].effectiveConditions)
        assertEquals(listOf(RuleCondition("domain_exact", "exact.example.com")), parsed.rules[1].effectiveConditions)
        assertEquals(listOf(RuleCondition("domain_keyword", "internal")), parsed.rules[2].effectiveConditions)
        assertEquals(listOf(RuleCondition("domain_regex", "^ads\\..*")), parsed.rules[3].effectiveConditions)
        assertEquals(listOf(RuleCondition("ip_cidr", "198.51.100.0/24")), parsed.rules[4].effectiveConditions)
        assertEquals(listOf(RuleCondition("geosite", "cn")), parsed.rules[5].effectiveConditions)
        assertEquals(listOf(RuleCondition("geoip", "private")), parsed.rules[6].effectiveConditions)
        assertEquals(listOf(RuleCondition("port", "443")), parsed.rules[7].effectiveConditions)
        assertEquals(listOf(RuleCondition("protocol", "udp")), parsed.rules[8].effectiveConditions)
        assertTrue(parsed.rules.all { it.enabled && it.id.isNotBlank() })

        // v2 缺省的 v3 字段应解析为 null，避免导入时覆盖用户现有配置
        assertNull(parsed.outboundMode)
        assertNull(parsed.bypassLan)
        assertNull(parsed.mtu)
        assertNull(parsed.tcpIdleTimeoutSec)
        assertNull(parsed.batchSize)
        assertNull(parsed.appFilter)

        // v2 既有字段正常保留
        assertEquals("direct", parsed.defaultAction)
        assertEquals(true, parsed.enableIpv6)
        assertEquals(true, parsed.blockQuic)
        assertEquals(false, parsed.udpMux)
        assertEquals(8, parsed.poolSize)
    }

    @Test
    fun securityChecksRejectUnsafeUrlsAndNonMirageNodes() {
        val untrustedJson = """
            {
              "version": 3,
              "nodes": [
                { "uri": "http://203.0.113.1:80", "name": "Bad-HTTP" },
                { "uri": "ss://YWVz@203.0.113.2:443", "name": "Bad-SS" },
                { "uri": "javascript:alert(1)", "name": "Bad-JS" },
                { "uri": "mirage://ok-pass@203.0.113.3:443?sni=ok.example.com", "name": "" }
              ],
              "geosite_url": "http://insecure.example.com/geosite.dat",
              "geoip_url": "file:///etc/hosts"
            }
        """.trimIndent()

        val parsed = ConfigBackup.parseBackupJson(untrustedJson)
        assertEquals(1, parsed.nodes.size)
        assertEquals("mirage://ok-pass@203.0.113.3:443?sni=ok.example.com", parsed.nodes[0].uri)
        assertEquals("203.0.113.3", parsed.nodes[0].name)
        assertNull("HTTP geosite_url 必须被拒绝", parsed.geositeUrl)
        assertNull("file:// geoip_url 必须被拒绝", parsed.geoipUrl)

        val upperHttpsJson = """
            {
              "version": 3,
              "geosite_url": "HTTPS://assets.example.com/geosite.dat",
              "geoip_url": "https://assets.example.com/geoip.dat"
            }
        """.trimIndent()
        val parsedHttps = ConfigBackup.parseBackupJson(upperHttpsJson)
        assertEquals("HTTPS://assets.example.com/geosite.dat", parsedHttps.geositeUrl)
        assertEquals("https://assets.example.com/geoip.dat", parsedHttps.geoipUrl)
    }

    @Test
    fun numericRangesAndAppFilterFallbacksAreValidated() {
        val outOfRangeJson = """
            {
              "version": 3,
              "outbound_mode": 9,
              "mtu": 1279,
              "tcp_idle_timeout_sec": 30,
              "batch_size": 128,
              "pool_size": 0,
              "app_filter": {
                "enabled": true,
                "mode": "UNKNOWN_MODE",
                "selected_packages": ["com.example.one", " ", "com.example.two"]
              }
            }
        """.trimIndent()

        val parsedInvalid = ConfigBackup.parseBackupJson(outOfRangeJson)
        assertNull(parsedInvalid.outboundMode)
        assertNull(parsedInvalid.mtu)
        assertNull(parsedInvalid.tcpIdleTimeoutSec)
        assertNull(parsedInvalid.batchSize)
        assertNull(parsedInvalid.poolSize)
        assertEquals(
            AppFilterConfig(
                enabled = true,
                mode = AppFilterMode.DISALLOW,
                selectedPackages = setOf("com.example.one", "com.example.two"),
            ),
            parsedInvalid.appFilter,
        )

        val minBoundaryJson = """
            {
              "version": 3,
              "outbound_mode": 0,
              "mtu": 1280,
              "tcp_idle_timeout_sec": 60,
              "batch_size": 8,
              "pool_size": 1
            }
        """.trimIndent()
        val parsedMin = ConfigBackup.parseBackupJson(minBoundaryJson)
        assertEquals(0, parsedMin.outboundMode)
        assertEquals(1280, parsedMin.mtu)
        assertEquals(60, parsedMin.tcpIdleTimeoutSec)
        assertEquals(8, parsedMin.batchSize)
        assertEquals(1, parsedMin.poolSize)

        val maxBoundaryJson = """
            {
              "version": 3,
              "outbound_mode": 2,
              "mtu": 1500,
              "tcp_idle_timeout_sec": 1800,
              "batch_size": 64,
              "pool_size": 64
            }
        """.trimIndent()
        val parsedMax = ConfigBackup.parseBackupJson(maxBoundaryJson)
        assertEquals(2, parsedMax.outboundMode)
        assertEquals(1500, parsedMax.mtu)
        assertEquals(1800, parsedMax.tcpIdleTimeoutSec)
        assertEquals(64, parsedMax.batchSize)
        assertEquals(64, parsedMax.poolSize)
    }

    @Test
    fun mergeDeduplicatesCompositeAndLegacyRulesWithoutCollidingDistinctCompositeRules() {
        val existingRule1 = Rule(
            id = "comp_1",
            name = "Composite A",
            logic = "AND",
            conditions = listOf(
                RuleCondition("domain_suffix", "a.example.com"),
                RuleCondition("port", "443"),
            ),
            action = "proxy",
        )
        val existingRule2 = Rule(
            id = "single_cn",
            name = "CN GeoSite",
            conditions = listOf(RuleCondition("geosite", "cn")),
            action = "direct",
        )

        val incomingDupById = existingRule1.copy(name = "Composite A Renamed")
        val incomingDupLegacy = Rule(
            id = "new_uuid_1",
            conditions = listOf(RuleCondition("geosite", "cn")),
            type = "geo",
            kind = "geosite",
            pattern = "cn",
            action = "direct",
        )
        val incomingDistinctComposite = Rule(
            id = "comp_2",
            name = "Composite B",
            logic = "OR",
            conditions = listOf(
                RuleCondition("domain_suffix", "b.example.com"),
                RuleCondition("port", "8443"),
            ),
            action = "direct",
        )

        val (merged, addedCount) = ConfigBackup.mergeRules(
            existing = listOf(existingRule1, existingRule2),
            incoming = listOf(incomingDupById, incomingDupLegacy, incomingDistinctComposite),
            overwrite = false,
        )
        assertEquals(1, addedCount)
        assertEquals(3, merged.size)
        assertEquals("comp_2", merged[2].id)

        val (overwritten, overwriteCount) = ConfigBackup.mergeRules(
            existing = listOf(existingRule1, existingRule2),
            incoming = listOf(incomingDistinctComposite),
            overwrite = true,
        )
        assertEquals(1, overwriteCount)
        assertEquals(1, overwritten.size)
        assertEquals("comp_2", overwritten[0].id)
    }

    @Test
    fun mergeNodesDeduplicatesByUriAndOverwriteReplacesList() {
        val n1 = NodeStore.Node("mirage://p1@203.0.113.1:443?sni=a.example.com", "N1")
        val n2 = NodeStore.Node("mirage://p2@203.0.113.2:443?sni=b.example.com", "N2")

        val (merged, added) = ConfigBackup.mergeNodes(
            existing = listOf(n1),
            incoming = listOf(n1.copy(name = "Dup"), n2),
            overwrite = false,
        )
        assertEquals(1, added)
        assertEquals(listOf(n1, n2), merged)

        val (replaced, replacedCount) = ConfigBackup.mergeNodes(
            existing = listOf(n1),
            incoming = listOf(n2),
            overwrite = true,
        )
        assertEquals(1, replacedCount)
        assertEquals(listOf(n2), replaced)
    }

    @Test
    fun resolveImportedSelectedIndexMapsByUriInMergeAndClampsInOverwrite() {
        val existingA = NodeStore.Node("mirage://pa@203.0.113.1:443?sni=a.example.com", "A")
        val existingB = NodeStore.Node("mirage://pb@203.0.113.2:443?sni=b.example.com", "B")
        val backupC = NodeStore.Node("mirage://pc@198.51.100.1:443?sni=c.example.com", "C")
        val backupD = NodeStore.Node("mirage://pd@198.51.100.2:443?sni=d.example.com", "D")

        // Merge mode: backup selected_index=1 (D) must map to index 3 in [A, B, C, D], not raw index 1 (B)
        val (merged, _) = ConfigBackup.mergeNodes(
            existing = listOf(existingA, existingB),
            incoming = listOf(backupC, backupD),
            overwrite = false,
        )
        val mergeMapped = ConfigBackup.resolveImportedSelectedIndex(
            mergedNodes = merged,
            importedNodes = listOf(backupC, backupD),
            importedSelectedIndex = 1,
            existingSelectedIndex = 0,
            replaceExisting = false,
        )
        assertEquals(3, mergeMapped)
        assertEquals(backupD.uri, merged[mergeMapped].uri)

        // Merge mode without selected_index preserves existing valid selection
        val mergePreserved = ConfigBackup.resolveImportedSelectedIndex(
            mergedNodes = merged,
            importedNodes = listOf(backupC, backupD),
            importedSelectedIndex = null,
            existingSelectedIndex = 1,
            replaceExisting = false,
        )
        assertEquals(1, mergePreserved)

        // Overwrite mode with duplicate URIs: backup selected_index=2 (D) maps to deduped index 1
        val dupIncoming = listOf(backupC, backupC.copy(name = "C-dup"), backupD)
        val (overwritten, _) = ConfigBackup.mergeNodes(
            existing = listOf(existingA, existingB),
            incoming = dupIncoming,
            overwrite = true,
        )
        val overwriteMapped = ConfigBackup.resolveImportedSelectedIndex(
            mergedNodes = overwritten,
            importedNodes = dupIncoming,
            importedSelectedIndex = 2,
            existingSelectedIndex = 1,
            replaceExisting = true,
        )
        assertEquals(1, overwriteMapped)
        assertEquals(backupD.uri, overwritten[overwriteMapped].uri)

        // Overwrite mode with out-of-range selected_index clamps to 0
        val overwriteClamped = ConfigBackup.resolveImportedSelectedIndex(
            mergedNodes = overwritten,
            importedNodes = dupIncoming,
            importedSelectedIndex = 99,
            existingSelectedIndex = 1,
            replaceExisting = true,
        )
        assertEquals(0, overwriteClamped)

        // Empty merged list returns -1
        val emptyIdx = ConfigBackup.resolveImportedSelectedIndex(
            mergedNodes = emptyList(),
            importedNodes = emptyList(),
            importedSelectedIndex = 0,
            existingSelectedIndex = 0,
            replaceExisting = true,
        )
        assertEquals(-1, emptyIdx)
    }

    @Test
    fun dnsImportAcceptsNumericIpv4Ipv6LiteralsAndRejectsHostnamesOrMalformed() {
        val badDnsJson = """
            {
              "version": 3,
              "direct_dns": "dns.example.com",
              "remote_dns": "999.0.0.1"
            }
        """.trimIndent()
        val parsedBad = ConfigBackup.parseBackupJson(badDnsJson)
        assertNull(parsedBad.directDns)
        assertNull(parsedBad.remoteDns)

        val validV4V6Json = """
            {
              "version": 3,
              "direct_dns": "203.0.113.53",
              "remote_dns": "2001:db8::53"
            }
        """.trimIndent()
        val parsedGood = ConfigBackup.parseBackupJson(validV4V6Json)
        assertEquals("203.0.113.53", parsedGood.directDns)
        assertEquals("2001:db8::53", parsedGood.remoteDns)

        assertTrue(ConfigBackup.isValidIpLiteral("192.0.2.1"))
        assertTrue(ConfigBackup.isValidIpLiteral("::1"))
        assertTrue(ConfigBackup.isValidIpLiteral("::ffff:192.0.2.1"))
        assertFalse(ConfigBackup.isValidIpLiteral("dns.example.com"))
        assertFalse(ConfigBackup.isValidIpLiteral("203.0.113.1:53"))
        assertFalse(ConfigBackup.isValidIpLiteral("[2001:db8::53]"))
        assertFalse(ConfigBackup.isValidIpLiteral("2001:db8:::1"))
        assertFalse(ConfigBackup.isValidIpLiteral("1::2::3"))
        assertFalse(ConfigBackup.isValidIpLiteral("192.0.2.01"))
    }

    @Test
    fun malformedJsonThrowsJsonException() {
        try {
            ConfigBackup.parseBackupJson("{ not valid json")
            fail("Expected JSONException for malformed JSON")
        } catch (_: JSONException) {
            // expected
        }
    }
}
