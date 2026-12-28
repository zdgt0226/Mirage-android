package com.mirage.android.core

import android.content.Context
import com.mirage.android.data.model.AppFilterConfig
import com.mirage.android.data.model.AppFilterMode
import com.mirage.android.data.model.NodeGroup
import com.mirage.android.data.model.Rule
import com.mirage.android.data.model.RuleCondition
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.UUID
import org.json.JSONArray
import org.json.JSONObject

/**
 * 配置导入/导出/备份 (v3): 节点 + 复合规则 + DNS + Geo + 路由模式 + TUN + 分应用 + 设置 → JSON。
 *
 * 100% 向后兼容 v2 备份格式 (单条件规则 type/kind/pattern 以及缺省的 v3 字段)。
 * 纯 JSON 序列化/反序列化与合并逻辑独立于 Android Context，便于 JVM 单元测试覆盖。
 */
object ConfigBackup {

    const val BACKUP_VERSION = 3
    const val MAX_BACKUP_BYTES = 2 * 1024 * 1024

    private const val ROUTING_PREFS = "mirage_routing_prefs"
    private const val KEY_OUTBOUND_MODE = "outbound_mode"

    data class BackupData(
        val nodes: List<NodeStore.Node> = emptyList(),
        val selectedIndex: Int? = null,
        val nodeGroups: List<NodeGroup> = emptyList(),
        val rules: List<Rule> = emptyList(),
        val defaultAction: String? = null,
        val directDns: String? = null,
        val remoteDns: String? = null,
        val geositeUrl: String? = null,
        val geoipUrl: String? = null,
        val outboundMode: Int? = null,
        val enableIpv6: Boolean? = null,
        val bypassLan: Boolean? = null,
        val mtu: Int? = null,
        val tcpIdleTimeoutSec: Int? = null,
        val batchSize: Int? = null,
        val blockQuic: Boolean? = null,
        val udpMux: Boolean? = null,
        val appFilter: AppFilterConfig? = null,
        val autoReconnect: Boolean? = null,
        val failoverMode: String? = null,
        val autoSelect: Boolean? = null,
        val testMethod: String? = null,
        val poolSize: Int? = null,
        val version: Int = BACKUP_VERSION,
    )

    /** 默认备份文件名 (SAF 保存入口用)。 */
    fun defaultBackupFileName(): String =
        "mirage_backup_${SimpleDateFormat("yyyyMMdd_HHmmss", Locale.US).format(Date())}.json"

    /** 将 [BackupData] 序列化为 Backup v3 JSON 字符串 (纯 JVM)。 */
    fun exportToJson(data: BackupData): String {
        val root = JSONObject()

        val nodes = JSONArray()
        for (n in data.nodes) {
            nodes.put(JSONObject().put("uri", n.uri).put("name", n.name))
        }
        root.put("nodes", nodes)
        data.selectedIndex?.let { root.put("selected_index", it) }
        if (data.nodeGroups.isNotEmpty()) {
            root.put("node_groups", NodeGroupStore.toJsonArray(data.nodeGroups))
        }

        val rules = JSONArray()
        for (r in data.rules) {
            val conds = r.effectiveConditions
            if (conds.isEmpty()) continue
            val ruleObj = JSONObject()
                .put("id", r.id)
                .put("name", r.name)
                .put("enabled", r.enabled)
                .put("logic", normalizeLogic(r.logic))
                .put("action", normalizeAction(r.action))
            if (r.effectiveTargetNode.isNotEmpty()) {
                ruleObj.put("target_node", r.effectiveTargetNode)
            }
            val condArr = JSONArray()
            for (c in conds) {
                condArr.put(JSONObject().put("type", c.type).put("pattern", c.pattern))
            }
            ruleObj.put("conditions", condArr)
            rules.put(ruleObj)
        }
        root.put("rules", rules)
        data.defaultAction?.let { root.put("default_action", normalizeAction(it)) }

        data.directDns?.let { root.put("direct_dns", it) }
        data.remoteDns?.let { root.put("remote_dns", it) }

        data.geositeUrl?.let { root.put("geosite_url", it) }
        data.geoipUrl?.let { root.put("geoip_url", it) }

        data.outboundMode?.let { root.put("outbound_mode", it) }

        data.enableIpv6?.let { root.put("enable_ipv6", it) }
        data.bypassLan?.let { root.put("bypass_lan", it) }
        data.mtu?.let { root.put("mtu", it) }
        data.tcpIdleTimeoutSec?.let { root.put("tcp_idle_timeout_sec", it) }
        data.batchSize?.let { root.put("batch_size", it) }
        data.blockQuic?.let { root.put("block_quic", it) }
        data.udpMux?.let { root.put("udp_mux", it) }

        data.appFilter?.let { af ->
            val afObj = JSONObject()
                .put("enabled", af.enabled)
                .put("mode", af.mode.name)
            val pkgArr = JSONArray()
            af.selectedPackages.sorted().forEach { pkgArr.put(it) }
            afObj.put("packages", pkgArr)
            root.put("app_filter", afObj)
        }

        data.autoReconnect?.let { root.put("auto_reconnect", it) }
        data.failoverMode?.let { root.put("failover_mode", it) }
        data.autoSelect?.let { root.put("auto_select", it) }
        data.testMethod?.let { root.put("test_method", it) }
        data.poolSize?.let { root.put("pool_size", it) }

        root.put("app", "mirage-android")
        root.put("version", BACKUP_VERSION)
        return root.toString(2)
    }

    /**
     * 解析 v2/v3 备份 JSON 为 [BackupData] (纯 JVM)。
     *
     * 安全与边界校验:
     * - 节点 URI 强制要求 `mirage://` 前缀；
     * - `geosite_url` / `geoip_url` 强制要求 `https://` 前缀；
     * - `outbound_mode` (0..2)、`mtu` (1280..1500)、`tcp_idle_timeout_sec` (60..1800)、
     *   `batch_size` (8..64)、`pool_size` (1..64) 越界项自动忽略 (解析为 null)。
     */
    fun parseBackupJson(json: String): BackupData {
        val root = JSONObject(json)

        val nodes = mutableListOf<NodeStore.Node>()
        root.optJSONArray("nodes")?.let { arr ->
            for (i in 0 until arr.length()) {
                val o = arr.optJSONObject(i) ?: continue
                val uri = optNonNullString(o, "uri") ?: continue
                if (!uri.startsWith("mirage://")) continue
                val name = optNonNullString(o, "name") ?: NodeStore.defaultName(uri)
                nodes.add(NodeStore.Node(uri, name))
            }
        }
        val selectedIndex = if (root.has("selected_index") && !root.isNull("selected_index")) {
            root.optInt("selected_index", -1)
        } else {
            null
        }

        val nodeGroups = NodeGroupStore.parseGroupsArray(root.optJSONArray("node_groups"))

        val rules = mutableListOf<Rule>()
        root.optJSONArray("rules")?.let { arr ->
            for (i in 0 until arr.length()) {
                val o = arr.optJSONObject(i) ?: continue
                parseRuleObject(o)?.let { rules.add(it) }
            }
        }
        val defaultAction = optNonNullString(root, "default_action")?.let { normalizeAction(it) }

        val directDns = optNonNullString(root, "direct_dns")?.takeIf { isValidIpLiteral(it) }
        val remoteDns = optNonNullString(root, "remote_dns")?.takeIf { isValidIpLiteral(it) }

        val geositeUrl = optNonNullString(root, "geosite_url")
            ?.takeIf { it.startsWith("https://", ignoreCase = true) }
        val geoipUrl = optNonNullString(root, "geoip_url")
            ?.takeIf { it.startsWith("https://", ignoreCase = true) }

        val outboundMode = optIntInRange(root, "outbound_mode", 0..2)
        val enableIpv6 = optBooleanOrNull(root, "enable_ipv6")
        val bypassLan = optBooleanOrNull(root, "bypass_lan")
        val mtu = optIntInRange(root, "mtu", 1280..1500)
        val tcpIdleTimeoutSec = optIntInRange(root, "tcp_idle_timeout_sec", 60..1800)
        val batchSize = optIntInRange(root, "batch_size", 8..64)
        val blockQuic = optBooleanOrNull(root, "block_quic")
        val udpMux = optBooleanOrNull(root, "udp_mux")

        val appFilter = root.optJSONObject("app_filter")?.let { af ->
            val enabled = af.optBoolean("enabled", false)
            val modeStr = (optNonNullString(af, "mode") ?: AppFilterMode.DISALLOW.name).uppercase()
            val mode = runCatching { AppFilterMode.valueOf(modeStr) }.getOrDefault(AppFilterMode.DISALLOW)
            val arr = af.optJSONArray("packages")
                ?: af.optJSONArray("selected_packages")
                ?: af.optJSONArray("selectedPackages")
            val pkgs = linkedSetOf<String>()
            if (arr != null) {
                for (i in 0 until arr.length()) {
                    if (arr.isNull(i)) continue
                    val pkg = arr.optString(i, "").trim()
                    if (pkg.isNotEmpty()) pkgs.add(pkg)
                }
            }
            AppFilterConfig(enabled = enabled, mode = mode, selectedPackages = pkgs)
        }

        val autoReconnect = optBooleanOrNull(root, "auto_reconnect")
        val failoverMode = optNonNullString(root, "failover_mode")
        val autoSelect = optBooleanOrNull(root, "auto_select")
        val testMethod = optNonNullString(root, "test_method")
        val poolSize = optIntInRange(root, "pool_size", 1..64)
        val version = root.optInt("version", 2)

        return BackupData(
            nodes = nodes,
            selectedIndex = selectedIndex,
            nodeGroups = nodeGroups,
            rules = rules,
            defaultAction = defaultAction,
            directDns = directDns,
            remoteDns = remoteDns,
            geositeUrl = geositeUrl,
            geoipUrl = geoipUrl,
            outboundMode = outboundMode,
            enableIpv6 = enableIpv6,
            bypassLan = bypassLan,
            mtu = mtu,
            tcpIdleTimeoutSec = tcpIdleTimeoutSec,
            batchSize = batchSize,
            blockQuic = blockQuic,
            udpMux = udpMux,
            appFilter = appFilter,
            autoReconnect = autoReconnect,
            failoverMode = failoverMode,
            autoSelect = autoSelect,
            testMethod = testMethod,
            poolSize = poolSize,
            version = version,
        )
    }

    /**
     * 解析导入后应选中的节点下标 (纯 JVM):
     * - 合并后列表为空 -> `-1`;
     * - 若备份指定了 `selected_index`, 按 `importedNodes[selected_index].uri` 在 `mergedNodes` 中映射真实下标;
     * - 未命中或备份未指定: 覆盖模式钳位到 `0`, 合并模式优先保留原选中下标, 否则 `0`。
     */
    internal fun resolveImportedSelectedIndex(
        mergedNodes: List<NodeStore.Node>,
        importedNodes: List<NodeStore.Node>,
        importedSelectedIndex: Int?,
        existingSelectedIndex: Int,
        replaceExisting: Boolean,
    ): Int {
        if (mergedNodes.isEmpty()) return -1
        if (importedSelectedIndex != null) {
            val targetUri = importedNodes.getOrNull(importedSelectedIndex)?.uri
            if (targetUri != null) {
                val mapped = mergedNodes.indexOfFirst { it.uri == targetUri }
                if (mapped >= 0) return mapped
            }
        }
        return if (replaceExisting) {
            0
        } else if (existingSelectedIndex in mergedNodes.indices) {
            existingSelectedIndex
        } else {
            0
        }
    }

    /** 校验纯数字 IPv4 / IPv6 字面量 (纯 JVM, 不触发任何 DNS 解析)。 */
    internal fun isValidIpLiteral(raw: String): Boolean {
        if (raw.isEmpty() || raw.length > 45) return false
        return isValidIpv4Literal(raw) || isValidIpv6Literal(raw)
    }

    private fun isValidIpv4Literal(s: String): Boolean {
        val parts = s.split('.')
        if (parts.size != 4) return false
        return parts.all { part ->
            part.length in 1..3 &&
                (part.length == 1 || part[0] != '0') &&
                part.all { it in '0'..'9' } &&
                (part.toIntOrNull() ?: -1) in 0..255
        }
    }

    private fun isValidIpv6Literal(s: String): Boolean {
        if (!s.contains(':') || s.contains(":::")) return false
        if (!s.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' || it == ':' || it == '.' }) {
            return false
        }
        val doubleColonIdx = s.indexOf("::")
        val hasDoubleColon = doubleColonIdx >= 0
        if (hasDoubleColon && s.indexOf("::", doubleColonIdx + 2) >= 0) return false
        if (s.startsWith(":") && !s.startsWith("::")) return false
        if (s.endsWith(":") && !s.endsWith("::")) return false

        val leftPart = if (hasDoubleColon) s.substring(0, doubleColonIdx) else s
        val rightPart = if (hasDoubleColon) s.substring(doubleColonIdx + 2) else ""

        val leftTokens = if (leftPart.isEmpty()) emptyList() else leftPart.split(':')
        val rightTokens = if (rightPart.isEmpty()) emptyList() else rightPart.split(':')
        if (leftTokens.any { it.isEmpty() } || rightTokens.any { it.isEmpty() }) return false

        var hasEmbeddedIpv4 = false
        val hexTokens = mutableListOf<String>()
        if (hasDoubleColon) {
            hexTokens.addAll(leftTokens)
            if (rightTokens.isNotEmpty() && rightTokens.last().contains('.')) {
                if (!isValidIpv4Literal(rightTokens.last())) return false
                hasEmbeddedIpv4 = true
                hexTokens.addAll(rightTokens.dropLast(1))
            } else {
                hexTokens.addAll(rightTokens)
            }
        } else {
            if (leftTokens.last().contains('.')) {
                if (!isValidIpv4Literal(leftTokens.last())) return false
                hasEmbeddedIpv4 = true
                hexTokens.addAll(leftTokens.dropLast(1))
            } else {
                hexTokens.addAll(leftTokens)
            }
        }

        val allValidHex = hexTokens.all { tok ->
            tok.length in 1..4 && tok.all { ch -> ch in '0'..'9' || ch in 'a'..'f' || ch in 'A'..'F' }
        }
        if (!allValidHex) return false

        val expectedGroups = if (hasEmbeddedIpv4) 6 else 8
        return if (hasDoubleColon) {
            hexTokens.size < expectedGroups
        } else {
            hexTokens.size == expectedGroups
        }
    }

    /** 合并/覆盖节点列表，返回 (最终列表, 新增节点数)。 */
    internal fun mergeNodes(
        existing: List<NodeStore.Node>,
        incoming: List<NodeStore.Node>,
        overwrite: Boolean,
    ): Pair<List<NodeStore.Node>, Int> {
        val result = if (overwrite) mutableListOf() else existing.toMutableList()
        var added = 0
        for (node in incoming) {
            if (!node.uri.startsWith("mirage://")) continue
            if (result.any { it.uri == node.uri }) continue
            result.add(node)
            added++
        }
        return Pair(result, added)
    }

    /** 合并/覆盖地区节点分组列表，按分组名忽略大小写去重。 */
    internal fun mergeNodeGroups(
        existing: List<NodeGroup>,
        incoming: List<NodeGroup>,
        overwrite: Boolean,
    ): List<NodeGroup> {
        val result = if (overwrite) mutableListOf() else existing.toMutableList()
        for (g in incoming) {
            val cleanName = g.name.trim()
            if (cleanName.isEmpty()) continue
            if (result.any { it.name.equals(cleanName, ignoreCase = true) }) continue
            result.add(g.copy(name = cleanName))
        }
        return result
    }

    /** 合并/覆盖规则列表，返回 (最终列表, 新增规则数)。 */
    internal fun mergeRules(
        existing: List<Rule>,
        incoming: List<Rule>,
        overwrite: Boolean,
    ): Pair<List<Rule>, Int> {
        val result = if (overwrite) mutableListOf() else existing.toMutableList()
        var added = 0
        for (rule in incoming) {
            if (rule.effectiveConditions.isEmpty()) continue
            if (!overwrite) {
                val incomingSig = ruleSignature(rule)
                val isDup = result.any { cur ->
                    (rule.id.isNotBlank() && cur.id == rule.id) || ruleSignature(cur) == incomingSig
                }
                if (isDup) continue
            }
            result.add(rule)
            added++
        }
        return Pair(result, added)
    }

    /** 导出全部配置为 Backup v3 JSON 字符串。 */
    fun export(ctx: Context): String {
        val dnsPrefs = ctx.getSharedPreferences("mirage_dns_prefs", Context.MODE_PRIVATE)
        val vpnPrefs = ctx.getSharedPreferences("mirage_vpn_prefs", Context.MODE_PRIVATE)
        val routingPrefs = ctx.getSharedPreferences(ROUTING_PREFS, Context.MODE_PRIVATE)

        val data = BackupData(
            nodes = NodeStore.getNodes(ctx),
            selectedIndex = NodeStore.getSelected(ctx),
            nodeGroups = NodeGroupStore.getGroups(ctx),
            rules = RuleStore.getRules(ctx),
            defaultAction = RuleStore.getDefaultAction(ctx),
            directDns = dnsPrefs.getString("direct_dns", "223.5.5.5") ?: "223.5.5.5",
            remoteDns = dnsPrefs.getString("remote_dns", "1.1.1.1") ?: "1.1.1.1",
            geositeUrl = GeoManager.getGeositeUrl(ctx),
            geoipUrl = GeoManager.getGeoipUrl(ctx),
            outboundMode = routingPrefs.getInt(KEY_OUTBOUND_MODE, 0),
            enableIpv6 = TunConfigStore.isIpv6Enabled(ctx),
            bypassLan = TunConfigStore.isBypassLanEnabled(ctx),
            mtu = TunConfigStore.getMtu(ctx),
            tcpIdleTimeoutSec = TunConfigStore.getTcpIdleTimeoutSec(ctx),
            batchSize = TunConfigStore.getBatchSize(ctx),
            blockQuic = vpnPrefs.getBoolean("block_quic", true),
            udpMux = vpnPrefs.getBoolean("udp_mux", true),
            appFilter = AppFilterStore.getConfig(ctx),
            autoReconnect = SettingsStore.isAutoReconnect(ctx),
            failoverMode = SettingsStore.getFailoverMode(ctx),
            autoSelect = NodeStore.isAutoSelect(ctx),
            testMethod = NodeStore.getTestMethod(ctx),
            poolSize = NodeStore.getPoolSize(ctx),
            version = BACKUP_VERSION,
        )
        return exportToJson(data)
    }

    /** 导入配置 (兼容 v2 与 v3)。返回 (节点数, 规则数)。overwrite 为 true 则清空旧配置，为 false 则合并去重。 */
    fun import(ctx: Context, json: String, overwrite: Boolean = false): Pair<Int, Int> {
        val data = parseBackupJson(json)

        // 节点
        val existingNodes = NodeStore.getNodes(ctx)
        val existingSelected = NodeStore.getSelected(ctx)
        val (mergedNodes, nodeCount) = mergeNodes(existingNodes, data.nodes, overwrite)
        NodeStore.saveNodes(ctx, mergedNodes)
        val resolvedSelected = resolveImportedSelectedIndex(
            mergedNodes = mergedNodes,
            importedNodes = data.nodes,
            importedSelectedIndex = data.selectedIndex,
            existingSelectedIndex = existingSelected,
            replaceExisting = overwrite,
        )
        NodeStore.setSelected(ctx, resolvedSelected)

        // 地区优选分组
        if (overwrite || data.nodeGroups.isNotEmpty()) {
            val mergedGroups = mergeNodeGroups(NodeGroupStore.getGroups(ctx), data.nodeGroups, overwrite)
            NodeGroupStore.saveGroups(ctx, mergedGroups)
        }

        // 规则
        val (mergedRules, ruleCount) = mergeRules(RuleStore.getRules(ctx), data.rules, overwrite)
        RuleStore.saveRules(ctx, mergedRules)
        data.defaultAction?.let { RuleStore.setDefaultAction(ctx, it) }

        // DNS
        if (data.directDns != null || data.remoteDns != null) {
            val dnsRepo = com.mirage.android.data.repository.DnsRepository.getInstance(ctx)
            dnsRepo.setDns(
                data.directDns ?: dnsRepo.getDirectDns(),
                data.remoteDns ?: dnsRepo.getRemoteDns(),
            )
        }

        // Geo 配置 (https:// 已在 parseBackupJson 校验)
        data.geositeUrl?.let { GeoManager.setGeositeUrl(ctx, it) }
        data.geoipUrl?.let { GeoManager.setGeoipUrl(ctx, it) }

        // 出站模式 & TUN / 性能微调
        val vpnRepo = com.mirage.android.data.repository.VpnRepository.getInstance(ctx)
        data.outboundMode?.let { vpnRepo.setOutboundMode(it) }
        data.enableIpv6?.let { vpnRepo.setIpv6Enabled(it) }
        data.bypassLan?.let { vpnRepo.setBypassLanEnabled(it) }
        data.mtu?.let { TunConfigStore.setMtu(ctx, it) }
        data.tcpIdleTimeoutSec?.let { TunConfigStore.setTcpIdleTimeoutSec(ctx, it) }
        data.batchSize?.let { TunConfigStore.setBatchSize(ctx, it) }
        data.blockQuic?.let { vpnRepo.setBlockQuic(it) }
        data.udpMux?.let { vpnRepo.setUdpMux(it) }

        // 分应用代理
        data.appFilter?.let { AppFilterStore.saveConfig(ctx, it) }

        // 通用设置
        data.autoReconnect?.let { SettingsStore.setAutoReconnect(ctx, it) }
        data.autoSelect?.let { NodeStore.setAutoSelect(ctx, it) }
        val effectiveFailoverMode = com.mirage.android.CoreService.FailoverControl.effectiveFailoverMode(
            autoSelect = NodeStore.isAutoSelect(ctx),
            configuredMode = data.failoverMode ?: SettingsStore.getFailoverMode(ctx),
        )
        if (data.failoverMode != null || data.autoSelect != null) {
            SettingsStore.setFailoverMode(ctx, effectiveFailoverMode)
        }
        data.testMethod?.let { NodeStore.setTestMethod(ctx, it) }
        data.poolSize?.let { NodeStore.setPoolSize(ctx, it) }

        return Pair(nodeCount, ruleCount)
    }

    private fun parseRuleObject(o: JSONObject): Rule? {
        val id = optNonNullString(o, "id") ?: UUID.randomUUID().toString()
        val name = optNonNullString(o, "name") ?: ""
        val enabled = o.optBoolean("enabled", true)
        val logic = normalizeLogic(optNonNullString(o, "logic") ?: "OR")
        val action = normalizeAction(optNonNullString(o, "action") ?: "proxy")
        val targetNode = if (action == "proxy") (optNonNullString(o, "target_node") ?: "") else ""

        val conditions = mutableListOf<RuleCondition>()
        val condArr = o.optJSONArray("conditions")
        if (condArr != null) {
            for (ci in 0 until condArr.length()) {
                val co = condArr.optJSONObject(ci) ?: continue
                val pat = optNonNullString(co, "pattern") ?: continue
                val ctype = optNonNullString(co, "type") ?: "domain_suffix"
                conditions.add(RuleCondition(type = ctype, pattern = pat))
            }
        }

        if (conditions.isNotEmpty()) {
            return Rule(
                id = id,
                name = name,
                enabled = enabled,
                logic = logic,
                conditions = conditions,
                action = action,
                targetNode = targetNode,
            )
        }

        // 向后兼容 v2 单条件规则 (type / kind / pattern)
        val pat = optNonNullString(o, "pattern") ?: return null
        val type = optNonNullString(o, "type") ?: "domain"
        val kind = optNonNullString(o, "kind") ?: "suffix"
        val ctype = legacyKindToConditionType(kind)
        return Rule(
            id = id,
            name = name,
            enabled = enabled,
            logic = logic,
            conditions = listOf(RuleCondition(type = ctype, pattern = pat)),
            type = type,
            kind = kind,
            pattern = pat,
            action = action,
            targetNode = targetNode,
        )
    }

    private fun legacyKindToConditionType(kind: String): String = when (kind.lowercase()) {
        "geosite" -> "geosite"
        "geoip" -> "geoip"
        "exact", "domain_exact" -> "domain_exact"
        "keyword", "domain_keyword" -> "domain_keyword"
        "regex", "domain_regex" -> "domain_regex"
        "cidr", "ip_cidr" -> "ip_cidr"
        "port" -> "port"
        "protocol" -> "protocol"
        else -> "domain_suffix"
    }

    private fun normalizeLogic(raw: String): String =
        if (raw.trim().equals("AND", ignoreCase = true)) "AND" else "OR"

    private fun normalizeAction(raw: String): String = when (raw.trim().lowercase()) {
        "direct" -> "direct"
        "block", "reject" -> "block"
        else -> "proxy"
    }

    private fun ruleSignature(rule: Rule): String {
        val conds = rule.effectiveConditions.joinToString("|") { "${it.type.lowercase()}=${it.pattern}" }
        return "${normalizeLogic(rule.logic)}:$conds"
    }

    private fun optNonNullString(obj: JSONObject, key: String): String? {
        if (!obj.has(key) || obj.isNull(key)) return null
        return obj.optString(key, "").trim().takeIf { it.isNotEmpty() }
    }

    private fun optBooleanOrNull(root: JSONObject, key: String): Boolean? =
        if (root.has(key) && !root.isNull(key)) root.optBoolean(key) else null

    private fun optIntInRange(root: JSONObject, key: String, range: IntRange): Int? {
        if (!root.has(key) || root.isNull(key)) return null
        val v = root.optInt(key, Int.MIN_VALUE)
        return v.takeIf { it in range }
    }
}
