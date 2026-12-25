package com.mirage.android.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Typeface
import android.util.TypedValue
import android.view.Gravity
import android.view.View
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.setViewTreeLifecycleOwner
import androidx.lifecycle.setViewTreeViewModelStoreOwner
import androidx.savedstate.setViewTreeSavedStateRegistryOwner
import com.google.android.material.bottomsheet.BottomSheetBehavior
import com.google.android.material.bottomsheet.BottomSheetDialog
import com.mirage.android.R
import com.mirage.android.core.ConfigBackup
import com.mirage.android.core.CoreController
import com.mirage.android.core.CoreManager
import com.mirage.android.core.LogExporter
import com.mirage.android.core.LogStore
import com.mirage.android.core.TunConfigStore
import com.mirage.android.data.repository.DnsRepository
import com.mirage.android.data.repository.NodeRepository
import com.mirage.android.data.repository.RuleRepository
import com.mirage.android.data.repository.VpnRepository
import com.mirage.android.ui.theme.MirageTheme
import java.io.File
import kotlinx.coroutines.launch

/**
 * 设置项的弹层拉起与摘要生成。
 *
 * **这是过渡件。** 从 [SettingsActivity] 原地抽出，供手势外壳的
 * `ui.shell.SettingsPage` 与旧 [SettingsActivity] 共用 —— 不抽的话备份/还原/版本
 * 这三套弹层会被写两遍，而其中版本弹层带一串 `setViewTree*Owner` 的桥接，
 * 抄错一行就是 Compose 内容拿不到 lifecycle 而崩在 `BottomSheetDialog` 里。
 * `SettingsActivity` 被外壳的设置页完全取代（下沉方案 S4）时，本文件随之处置。
 *
 * 入参收 [AppCompatActivity] 而非 `Context`：版本弹层要把三个 ViewTree owner
 * 挂到 dialog 的 decorView 上，而那三个 owner 只有 Activity 有。
 */
internal object SettingsActions {

    fun dnsSummary(context: Context): String {
        val dnsRepo = DnsRepository.getInstance(context)
        return context.getString(R.string.home_dns_summary, dnsRepo.getDirectDns(), dnsRepo.getRemoteDns())
    }

    fun tunSummary(context: Context): String {
        val mtu = TunConfigStore.getMtu(context)
        val batch = TunConfigStore.getBatchSize(context)
        val vpnRepo = VpnRepository.getInstance(context)
        val ipv6 = context.getString(if (vpnRepo.isIpv6Enabled.value) R.string.tun_sum_ipv6_on else R.string.tun_sum_ipv6_off)
        val quic = context.getString(if (vpnRepo.isBlockQuic.value) R.string.tun_sum_quic_block else R.string.tun_sum_quic_pass)
        val mux = context.getString(if (vpnRepo.isUdpMux.value) R.string.tun_sum_mux_on else R.string.tun_sum_mux_off)
        return context.getString(R.string.home_tun_summary, mtu.toString(), batch, ipv6, quic, mux)
    }

    fun showDns(activity: AppCompatActivity, onChanged: () -> Unit) {
        DnsConfigDialog(activity) { onChanged() }.show()
    }

    fun showTun(activity: AppCompatActivity, onChanged: () -> Unit) {
        TunConfigDialog(activity) { onChanged() }.show()
    }

    /**
     * 简洁的运行日志查看器：级别切换 / 刷新 / 复制 / 清空 + 两个导出入口。
     *
     * 日志主体是定高 [ScrollView] 内嵌等宽字体 [TextView]，顶部一排紧凑文字按钮；
     * 底部按钮负责「保存纯文本日志」（SAF 由宿主 Activity 拉起）与「分享诊断包」。
     * 全部文案取自资源，本文件不得出现中文字面量（LocalizationTest 门禁）。
     */
    fun showLogs(activity: AppCompatActivity, onSaveLogFile: () -> Unit) {
        val density = activity.resources.displayMetrics.density
        fun Int.dp(): Int = (this * density).toInt()
        var currentLogs = LogExporter.collectSanitizedLogs(activity)

        val logView = TextView(activity).apply {
            typeface = Typeface.MONOSPACE
            textSize = 11f
            setTextIsSelectable(true)
        }
        val scroll = ScrollView(activity).apply {
            layoutParams = LinearLayout.LayoutParams(
                LinearLayout.LayoutParams.MATCH_PARENT,
                360.dp(),
            ).apply {
                topMargin = 8.dp()
            }
            addView(
                logView,
                android.widget.FrameLayout.LayoutParams(
                    android.widget.FrameLayout.LayoutParams.MATCH_PARENT,
                    android.widget.FrameLayout.LayoutParams.WRAP_CONTENT,
                ),
            )
        }

        fun renderLogs(scrollToBottom: Boolean = false) {
            logView.text = currentLogs.ifBlank { activity.getString(R.string.logs_no_match) }
            if (scrollToBottom) {
                scroll.post { scroll.fullScroll(View.FOCUS_DOWN) }
            }
        }

        val selectableBg = TypedValue().also {
            activity.theme.resolveAttribute(android.R.attr.selectableItemBackground, it, true)
        }.resourceId

        fun compactButton(labelRes: Int, onClick: () -> Unit): TextView = TextView(activity).apply {
            text = activity.getString(labelRes)
            textSize = 13f
            gravity = Gravity.CENTER
            isClickable = true
            setBackgroundResource(selectableBg)
            setPadding(6.dp(), 8.dp(), 6.dp(), 8.dp())
            maxLines = 1
            layoutParams = LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f)
            setOnClickListener { onClick() }
        }

        val buttonRow = LinearLayout(activity).apply {
            orientation = LinearLayout.HORIZONTAL
            addView(compactButton(R.string.logs_level_btn) {
                val levels = arrayOf("info", "debug", "warn", "error")
                AlertDialog.Builder(activity)
                    .setTitle(R.string.logs_level_title)
                    .setItems(levels) { _, which ->
                        val level = levels[which]
                        CoreController.setLogLevel(level)
                        Toast.makeText(
                            activity,
                            activity.getString(R.string.logs_level_set, level),
                            Toast.LENGTH_SHORT,
                        ).show()
                    }
                    .show()
            })
            addView(compactButton(R.string.logs_refresh_btn) {
                currentLogs = LogExporter.collectSanitizedLogs(activity)
                renderLogs(scrollToBottom = true)
            })
            addView(compactButton(R.string.copy) {
                if (currentLogs.isBlank()) {
                    Toast.makeText(activity, R.string.logs_empty_copy, Toast.LENGTH_SHORT).show()
                } else {
                    val cm = activity.getSystemService(ClipboardManager::class.java)
                    cm?.setPrimaryClip(ClipData.newPlainText("mirage-logs", currentLogs))
                    Toast.makeText(activity, R.string.logs_copied, Toast.LENGTH_SHORT).show()
                }
            })
            addView(compactButton(R.string.logs_clear_btn) {
                LogStore.clear()
                CoreController.clearNativeLogs()
                File(activity.filesDir, "core.log").delete()
                currentLogs = ""
                renderLogs()
                Toast.makeText(activity, R.string.logs_cleared, Toast.LENGTH_SHORT).show()
            })
        }

        val root = LinearLayout(activity).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(16.dp(), 12.dp(), 16.dp(), 4.dp())
            addView(buttonRow)
            addView(scroll)
        }

        val dialog = AlertDialog.Builder(activity)
            .setTitle(R.string.traffic_logs_title)
            .setView(root)
            .setPositiveButton(R.string.logs_export_file) { _, _ -> onSaveLogFile() }
            .setNeutralButton(R.string.traffic_export_diag) { _, _ ->
                activity.lifecycleScope.launch {
                    try {
                        LogExporter.shareDiagnosticZip(activity)
                    } catch (e: Exception) {
                        Toast.makeText(
                            activity,
                            activity.getString(R.string.diag_export_failed, e.message ?: ""),
                            Toast.LENGTH_SHORT,
                        ).show()
                    }
                }
            }
            .setNegativeButton(R.string.close, null)
            .create()
        dialog.show()
        renderLogs(scrollToBottom = true)
    }

    fun showCore(
        activity: AppCompatActivity,
        onPickSo: () -> Unit,
        onCoreChanged: () -> Unit = {},
    ): CoreManagerDialog {
        val dialog = CoreManagerDialog(
            context = activity,
            onPickSoFile = onPickSo,
            onCoreChanged = onCoreChanged
        )
        dialog.show()
        return dialog
    }

    fun showVersion(activity: AppCompatActivity, onManageCore: () -> Unit) {
        val activeCore = CoreManager.getInstance(activity).getActiveCore()
        // [ANDROID-13] 运行时内核版本仅以 :core 进程的 AIDL 为真源; 未运行/未
        // 加载时回退展示已配置内核的版本号。不得回退 MirageNative.version() ——
        // 那会触发 UI 进程 System.loadLibrary("mirage_jni") 装载内核 .so。
        val nativeVer = CoreController.getCoreVersion().ifBlank { activeCore.version }

        val dialog = BottomSheetDialog(activity)
        val composeView = ComposeView(activity).apply {
            setViewCompositionStrategy(ViewCompositionStrategy.DisposeOnDetachedFromWindowOrReleasedFromPool)
            setContent {
                MirageTheme {
                    VersionSheetContent(
                        versionName = com.mirage.android.BuildConfig.VERSION_NAME,
                        versionCode = com.mirage.android.BuildConfig.VERSION_CODE,
                        buildTag = com.mirage.android.BuildConfig.BUILD_TAG,
                        buildTime = com.mirage.android.BuildConfig.BUILD_TIME,
                        isBuiltinCore = activeCore.isBuiltin,
                        customCoreName = activeCore.name,
                        nativeVer = nativeVer,
                        onManageCore = {
                            dialog.dismiss()
                            onManageCore()
                        },
                        onDismiss = {
                            dialog.dismiss()
                        }
                    )
                }
            }
        }

        dialog.setContentView(composeView)
        dialog.dismissWithAnimation = true
        dialog.behavior.apply {
            isFitToContents = true
            skipCollapsed = true
            state = BottomSheetBehavior.STATE_EXPANDED
        }

        val decorView = dialog.window?.decorView ?: composeView
        decorView.setViewTreeLifecycleOwner(activity)
        decorView.setViewTreeViewModelStoreOwner(activity)
        decorView.setViewTreeSavedStateRegistryOwner(activity)

        composeView.setViewTreeLifecycleOwner(activity)
        composeView.setViewTreeViewModelStoreOwner(activity)
        composeView.setViewTreeSavedStateRegistryOwner(activity)

        dialog.show()
    }

    fun showBackup(activity: AppCompatActivity, onSaveToFile: (() -> Unit)? = null) {
        val json = ConfigBackup.export(activity)
        val input = EditText(activity).apply {
            setText(json)
            setTextSize(12f)
            isSingleLine = false
            minLines = 8
        }
        val builder = AlertDialog.Builder(activity)
            .setTitle(R.string.backup_title)
            .setView(input)
            .setPositiveButton(R.string.copy) { _, _ ->
                val cm = activity.getSystemService(ClipboardManager::class.java)
                cm.setPrimaryClip(ClipData.newPlainText("mirage-config", json))
                Toast.makeText(activity, R.string.backup_copied, Toast.LENGTH_SHORT).show()
            }
            .setNegativeButton(R.string.close, null)
        if (onSaveToFile != null) {
            builder.setNeutralButton(R.string.backup_save_file) { _, _ ->
                onSaveToFile()
            }
        }
        builder.show()
    }

    fun showRestore(
        activity: AppCompatActivity,
        onPickFile: (() -> Unit)? = null,
        onRestored: () -> Unit = {},
    ) {
        val density = activity.resources.displayMetrics.density
        fun Int.dp(): Int = (this * density).toInt()

        val input = EditText(activity).apply {
            hint = activity.getString(R.string.restore_hint)
            setTextSize(12f)
            isSingleLine = false
            minLines = 8
        }

        var dialog: AlertDialog? = null
        val contentView: View = if (onPickFile != null) {
            val selectableBg = TypedValue().also {
                activity.theme.resolveAttribute(android.R.attr.selectableItemBackground, it, true)
            }.resourceId
            val pickButton = TextView(activity).apply {
                text = activity.getString(R.string.restore_from_file)
                textSize = 14f
                gravity = Gravity.CENTER
                isClickable = true
                setBackgroundResource(selectableBg)
                setPadding(12.dp(), 10.dp(), 12.dp(), 10.dp())
                layoutParams = LinearLayout.LayoutParams(
                    LinearLayout.LayoutParams.MATCH_PARENT,
                    LinearLayout.LayoutParams.WRAP_CONTENT,
                ).apply {
                    bottomMargin = 8.dp()
                }
                setOnClickListener {
                    dialog?.dismiss()
                    onPickFile()
                }
            }
            LinearLayout(activity).apply {
                orientation = LinearLayout.VERTICAL
                setPadding(16.dp(), 12.dp(), 16.dp(), 4.dp())
                addView(pickButton)
                addView(input)
            }
        } else {
            input
        }

        dialog = AlertDialog.Builder(activity)
            .setTitle(R.string.restore_title)
            .setView(contentView)
            .setPositiveButton(R.string.restore_merge) { _, _ ->
                doRestoreJson(activity, input.text.toString(), overwrite = false, onRestored = onRestored)
            }
            .setNeutralButton(R.string.restore_overwrite) { _, _ ->
                doRestoreJson(activity, input.text.toString(), overwrite = true, onRestored = onRestored)
            }
            .setNegativeButton(R.string.cancel, null)
            .create()
        dialog.show()
    }

    fun showRestoreConfirmForJson(
        activity: AppCompatActivity,
        json: String,
        onRestored: () -> Unit = {},
    ) {
        if (json.trim().isEmpty()) {
            Toast.makeText(activity, R.string.content_empty, Toast.LENGTH_SHORT).show()
            return
        }
        AlertDialog.Builder(activity)
            .setTitle(R.string.restore_file_confirm_title)
            .setMessage(R.string.restore_file_confirm_msg)
            .setPositiveButton(R.string.restore_merge) { _, _ ->
                doRestoreJson(activity, json, overwrite = false, onRestored = onRestored)
            }
            .setNeutralButton(R.string.restore_overwrite) { _, _ ->
                doRestoreJson(activity, json, overwrite = true, onRestored = onRestored)
            }
            .setNegativeButton(R.string.cancel, null)
            .show()
    }

    private fun doRestoreJson(
        activity: AppCompatActivity,
        rawJson: String,
        overwrite: Boolean,
        onRestored: () -> Unit,
    ) {
        val json = rawJson.trim()
        if (json.isEmpty()) {
            Toast.makeText(activity, R.string.content_empty, Toast.LENGTH_SHORT).show()
            return
        }
        runCatching {
            val (nodes, rules) = ConfigBackup.import(activity, json, overwrite = overwrite)
            NodeRepository.getInstance(activity).reload()
            val ruleRepo = RuleRepository.getInstance(activity)
            ruleRepo.reload()
            if (CoreController.isRunning()) {
                ruleRepo.applyRules()
            }
            onRestored()
            val msg = if (overwrite) R.string.restore_overwritten else R.string.restore_merged
            Toast.makeText(activity, activity.getString(msg, nodes, rules), Toast.LENGTH_LONG).show()
        }.onFailure { e ->
            val msg = if (overwrite) R.string.restore_overwrite_failed else R.string.restore_failed
            Toast.makeText(activity, activity.getString(msg, e.message ?: ""), Toast.LENGTH_LONG).show()
        }
    }
}
