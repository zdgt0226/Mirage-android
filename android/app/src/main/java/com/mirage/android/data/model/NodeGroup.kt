package com.mirage.android.data.model

import androidx.annotation.StringRes
import com.mirage.android.R
import java.util.UUID

/**
 * 按地区/用途的多节点自动优选组模型 (对齐 Mirage-rs urltest / fallback 语义)。
 *
 * 规则通过 `targetNode = "group:<name>"` 引用分组；内核按需懒加载轻量副池，
 * 未命中的分组 0 Socket / 0 内存 / 0 后台探测开销。
 */
data class NodeGroup(
    val id: String = UUID.randomUUID().toString(),
    val name: String = "",
    val mode: String = MODE_URLTEST, // "urltest" | "fallback"
    val nodes: List<String> = emptyList(), // 显式勾选的节点展示名
    val filter: String = "", // 可选节点名正则过滤 (如 (?i)jp|日本)
    val toleranceMs: Long = DEFAULT_TOLERANCE_MS,
) {
    val normalizedMode: String
        get() = if (mode.trim().equals(MODE_FALLBACK, ignoreCase = true)) MODE_FALLBACK else MODE_URLTEST

    val isUrltest: Boolean
        get() = normalizedMode == MODE_URLTEST

    val targetKey: String
        get() = "$TARGET_PREFIX${name.trim()}"

    /**
     * 按与 Rust 内核 `direct::resolve_group_members` 严格一致的规则计算成员列表：
     * 1. 先按显式勾选的 [nodes] 顺序匹配；
     * 2. 再按 [filter] 正则补充匹配 [allNodes]；
     * 3. 全程按节点 URI 去重并保持顺序；非法正则安全忽略。
     */
    fun resolveMembers(allNodes: List<Node>): List<Node> {
        val result = mutableListOf<Node>()
        val seenUris = LinkedHashSet<String>()

        for (want in nodes) {
            val w = want.trim()
            if (w.isEmpty()) continue
            val matched = allNodes.firstOrNull { n ->
                n.displayName.equals(w, ignoreCase = true) || n.name.trim().equals(w, ignoreCase = true)
            }
            if (matched != null && seenUris.add(matched.uri)) {
                result.add(matched)
            }
        }

        val regex = filter.trim().takeIf { it.isNotEmpty() }?.let { pat ->
            runCatching { Regex(pat) }.getOrNull()
        }
        if (regex != null) {
            for (n in allNodes) {
                val label = n.displayName
                if (label.isNotEmpty() && regex.containsMatchIn(label) && seenUris.add(n.uri)) {
                    result.add(n)
                }
            }
        }
        return result
    }

    data class RegionPreset(
        val badge: String,
        @StringRes val labelRes: Int,
        val filterRegex: String,
    )

    companion object {
        const val MODE_URLTEST = "urltest"
        const val MODE_FALLBACK = "fallback"
        const val TARGET_PREFIX = "group:"
        const val DEFAULT_TOLERANCE_MS = 50L

        val REGION_PRESETS = listOf(
            // i18n-exempt: 地区正则需同时匹配中英文节点名关键词
            RegionPreset("HK", R.string.region_hk, "(?i)hk|hong\\s*kong|香港"),
            // i18n-exempt: 地区正则需同时匹配中英文节点名关键词
            RegionPreset("JP", R.string.region_jp, "(?i)jp|japan|tokyo|osaka|日本|东京|大阪"),
            // i18n-exempt: 地区正则需同时匹配中英文节点名关键词
            RegionPreset("SG", R.string.region_sg, "(?i)sg|singapore|新加坡|狮城"),
            // i18n-exempt: 地区正则需同时匹配中英文节点名关键词
            RegionPreset("US", R.string.region_us, "(?i)us|usa|america|united\\s*states|美国"),
            // i18n-exempt: 地区正则需同时匹配中英文节点名关键词
            RegionPreset("TW", R.string.region_tw, "(?i)tw|taiwan|taipei|台湾|台北"),
            // i18n-exempt: 地区正则需同时匹配中英文节点名关键词
            RegionPreset("EU", R.string.region_eu, "(?i)uk|de|fr|nl|eu|europe|英国|德国|法国|欧洲"),
        )
    }
}
