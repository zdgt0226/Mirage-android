package com.mirage.android.core

import android.content.Context
import com.mirage.android.data.model.NodeGroup
import java.util.UUID
import org.json.JSONArray
import org.json.JSONObject

/**
 * 地区/策略多节点分组持久化存储 (SharedPreferences + JSON)。
 */
object NodeGroupStore {

    private const val PREFS = "mirage_node_groups"
    private const val KEY_GROUPS = "groups_json"

    @Synchronized
    fun getGroups(ctx: Context): List<NodeGroup> {
        val raw = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .getString(KEY_GROUPS, "[]") ?: "[]"
        return parseGroupsJson(raw)
    }

    @Synchronized
    fun saveGroups(ctx: Context, list: List<NodeGroup>) {
        ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_GROUPS, toJsonArray(list).toString())
            .apply()
    }

    /**
     * 新增或按 id 更新分组；返回旧分组名（若为重命名更新，供调用方联动更新规则引用）。
     */
    @Synchronized
    fun upsertGroup(ctx: Context, group: NodeGroup): String? {
        val cleanName = group.name.trim()
        if (cleanName.isEmpty()) return null
        val normalized = group.copy(
            id = group.id.ifBlank { UUID.randomUUID().toString() },
            name = cleanName,
            mode = group.normalizedMode,
            nodes = group.nodes.map { it.trim() }.filter { it.isNotEmpty() }.distinct(),
            filter = group.filter.trim(),
            toleranceMs = if (group.toleranceMs > 0L) group.toleranceMs else NodeGroup.DEFAULT_TOLERANCE_MS,
        )
        val list = getGroups(ctx).toMutableList()
        val idx = list.indexOfFirst { it.id == normalized.id }
        var oldName: String? = null
        if (idx >= 0) {
            if (!list[idx].name.equals(normalized.name, ignoreCase = false)) {
                oldName = list[idx].name
            }
            list[idx] = normalized
        } else {
            // 同名覆盖避免产生重复同名组
            val sameNameIdx = list.indexOfFirst { it.name.equals(normalized.name, ignoreCase = true) }
            if (sameNameIdx >= 0) {
                list[sameNameIdx] = normalized.copy(id = list[sameNameIdx].id)
            } else {
                list.add(normalized)
            }
        }
        saveGroups(ctx, list)
        return oldName
    }

    @Synchronized
    fun removeGroup(ctx: Context, id: String): Boolean {
        val list = getGroups(ctx).toMutableList()
        val removed = list.removeAll { it.id == id }
        if (removed) {
            saveGroups(ctx, list)
        }
        return removed
    }

    /** 节点改名时同步更新所有分组内的显式成员引用。 */
    @Synchronized
    fun renameNodeReferences(ctx: Context, oldName: String, newName: String): Boolean {
        val oldTrim = oldName.trim()
        val newTrim = newName.trim()
        if (oldTrim.isEmpty() || newTrim.isEmpty() || oldTrim == newTrim) return false
        val list = getGroups(ctx)
        var changed = false
        val updated = list.map { g ->
            if (g.nodes.any { it.equals(oldTrim, ignoreCase = true) }) {
                changed = true
                g.copy(nodes = g.nodes.map { if (it.equals(oldTrim, ignoreCase = true)) newTrim else it }.distinct())
            } else {
                g
            }
        }
        if (changed) {
            saveGroups(ctx, updated)
        }
        return changed
    }

    fun toJsonArray(list: List<NodeGroup>): JSONArray {
        val arr = JSONArray()
        for (g in list) {
            val name = g.name.trim()
            if (name.isEmpty()) continue
            val nodesArr = JSONArray()
            g.nodes.map { it.trim() }.filter { it.isNotEmpty() }.distinct().forEach { nodesArr.put(it) }
            arr.put(
                JSONObject()
                    .put("id", g.id.ifBlank { UUID.randomUUID().toString() })
                    .put("name", name)
                    .put("mode", g.normalizedMode)
                    .put("nodes", nodesArr)
                    .put("filter", g.filter.trim())
                    .put("tolerance_ms", if (g.toleranceMs > 0L) g.toleranceMs else NodeGroup.DEFAULT_TOLERANCE_MS),
            )
        }
        return arr
    }

    fun parseGroupsJson(raw: String): List<NodeGroup> = runCatching {
        parseGroupsArray(JSONArray(raw))
    }.getOrDefault(emptyList())

    fun parseGroupsArray(arr: JSONArray?): List<NodeGroup> {
        if (arr == null) return emptyList()
        val out = mutableListOf<NodeGroup>()
        val seenNames = HashSet<String>()
        for (i in 0 until arr.length()) {
            val o = arr.optJSONObject(i) ?: continue
            val name = o.optString("name", "").trim()
            if (name.isEmpty() || !seenNames.add(name.lowercase())) continue
            val id = o.optString("id", "").trim().ifEmpty { UUID.randomUUID().toString() }
            val mode = if (o.optString("mode", NodeGroup.MODE_URLTEST).trim()
                    .equals(NodeGroup.MODE_FALLBACK, ignoreCase = true)
            ) {
                NodeGroup.MODE_FALLBACK
            } else {
                NodeGroup.MODE_URLTEST
            }
            val nodes = mutableListOf<String>()
            val nodesArr = o.optJSONArray("nodes")
            if (nodesArr != null) {
                for (ni in 0 until nodesArr.length()) {
                    if (nodesArr.isNull(ni)) continue
                    val n = nodesArr.optString(ni, "").trim()
                    if (n.isNotEmpty() && !nodes.contains(n)) nodes.add(n)
                }
            }
            val filter = o.optString("filter", "").trim()
            val tol = o.optLong("tolerance_ms", NodeGroup.DEFAULT_TOLERANCE_MS)
                .takeIf { it > 0L } ?: NodeGroup.DEFAULT_TOLERANCE_MS
            out.add(
                NodeGroup(
                    id = id,
                    name = name,
                    mode = mode,
                    nodes = nodes,
                    filter = filter,
                    toleranceMs = tol,
                ),
            )
        }
        return out
    }
}
