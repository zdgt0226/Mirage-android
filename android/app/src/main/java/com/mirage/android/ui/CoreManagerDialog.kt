package com.mirage.android.ui

import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.view.LayoutInflater
import android.widget.Toast
import androidx.activity.result.ActivityResultLauncher
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.lifecycleScope
import androidx.recyclerview.widget.LinearLayoutManager
import com.mirage.android.R
import com.mirage.android.core.CoreController
import com.mirage.android.core.CoreManager
import com.mirage.android.core.CoreSource
import com.mirage.android.data.model.CoreInfo
import com.mirage.android.databinding.DialogCoreManagerBinding
import com.mirage.android.ui.adapter.CoreAdapter
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch

/**
 * 内核管理对话框控制器。
 */
class CoreManagerDialog(
    private val context: Context,
    private val onPickSoFile: () -> Unit,
    private val onCoreChanged: () -> Unit
) {

    private val coreManager = CoreManager.getInstance(context)
    private var alertDialog: AlertDialog? = null
    private var binding: DialogCoreManagerBinding? = null
    private var adapter: CoreAdapter? = null
    private var activeDownloadJob: Job? = null

    fun show() {
        binding = DialogCoreManagerBinding.inflate(LayoutInflater.from(context))
        val b = binding!!

        b.tvDeviceAbi.text = context.getString(R.string.core_device_abi, Build.SUPPORTED_ABIS.firstOrNull() ?: "unknown")
        updateCurrentCoreView()

        adapter = CoreAdapter(
            onSelect = { core ->
                val prevActiveId = coreManager.activeCoreId.value
                coreManager.setActiveCore(core.id)
                // 仅当激活内核实际发生变化时重启 :core, 重复点选当前内核不断开运行中 VPN
                if (coreManager.activeCoreId.value != prevActiveId) {
                    CoreController.restartCoreProcess(context)
                }
                adapter?.setActiveId(core.id)
                updateCurrentCoreView()
                onCoreChanged()
                Toast.makeText(context, context.getString(R.string.core_switched, core.name), Toast.LENGTH_SHORT).show()
            },
            onDelete = { core ->
                AlertDialog.Builder(context)
                    .setTitle(R.string.core_delete_title)
                    .setMessage(context.getString(R.string.core_delete_message, core.name))
                    .setPositiveButton(R.string.delete) { _, _ ->
                        val prevActiveId = coreManager.activeCoreId.value
                        coreManager.deleteCore(core.id)
                        // 仅当删除的是当前激活内核 (导致激活 ID 变化) 时才重启 :core, 删除闲置内核不断开 VPN
                        if (coreManager.activeCoreId.value != prevActiveId) {
                            CoreController.restartCoreProcess(context)
                        }
                        refreshList()
                        updateCurrentCoreView()
                        onCoreChanged()
                    }
                    .setNegativeButton(R.string.cancel, null)
                    .show()
            }
        )

        b.recyclerCores.layoutManager = LinearLayoutManager(context)
        b.recyclerCores.adapter = adapter
        refreshList()

        updateSourceView()
        b.layoutSelectSource.setOnClickListener {
            showSourceSelectionDialog()
        }

        b.btnCheckOnlineCore.setOnClickListener {
            checkOnlineReleases()
        }

        b.btnImportCore.setOnClickListener {
            onPickSoFile()
        }

        b.btnResetBuiltin.setOnClickListener {
            val prevActiveId = coreManager.activeCoreId.value
            coreManager.resetToBuiltin()
            // 仅当此前不是内置内核时重启 :core, 已是内置时不断开运行中 VPN
            if (coreManager.activeCoreId.value != prevActiveId) {
                CoreController.restartCoreProcess(context)
            }
            adapter?.setActiveId(CoreInfo.BUILTIN_ID)
            updateCurrentCoreView()
            onCoreChanged()
            Toast.makeText(context, R.string.core_restored_builtin, Toast.LENGTH_SHORT).show()
        }

        alertDialog = AlertDialog.Builder(context)
            .setView(b.root)
            .setPositiveButton(R.string.done, null)
            .create()
        alertDialog?.setOnDismissListener {
            activeDownloadJob?.cancel()
            activeDownloadJob = null
        }

        alertDialog?.show()
    }

    private fun updateSourceView() {
        val b = binding ?: return
        val currentSource = coreManager.getActiveSource()
        b.tvCurrentSource.text = "${currentSource.name} ▾"
    }

    private fun showSourceSelectionDialog() {
        val sources = coreManager.getSources()
        val names = sources.map { it.name }.toTypedArray()
        val active = coreManager.getActiveSource()
        var selectedIdx = sources.indexOfFirst { it.id == active.id }.coerceAtLeast(0)

        AlertDialog.Builder(context)
            .setTitle(R.string.core_source_title)
            .setSingleChoiceItems(names, selectedIdx) { _, which ->
                selectedIdx = which
            }
            .setPositiveButton(R.string.ok) { _, _ ->
                val chosen = sources[selectedIdx]
                coreManager.setActiveSource(chosen.id)
                updateSourceView()
                Toast.makeText(context, context.getString(R.string.geo_source_switched, chosen.name), Toast.LENGTH_SHORT).show()
            }
            .setNeutralButton(R.string.geo_source_add_custom) { _, _ ->
                showAddCustomSourceDialog()
            }
            .setNegativeButton(R.string.cancel, null)
            .show()
    }

    private fun showAddCustomSourceDialog() {
        val etName = android.widget.EditText(context).apply { hint = context.getString(R.string.core_source_name_hint) }
        val etApiUrl = android.widget.EditText(context).apply {
            hint = "GitHub Releases API URL"
            setText(CoreManager.DEFAULT_API_URL)
        }
        val etDownloadPrefix = android.widget.EditText(context).apply {
            hint = context.getString(R.string.core_source_prefix_hint)
        }

        val layout = android.widget.LinearLayout(context).apply {
            orientation = android.widget.LinearLayout.VERTICAL
            setPadding(50, 20, 50, 20)
            addView(etName)
            addView(etApiUrl)
            addView(etDownloadPrefix)
        }

        AlertDialog.Builder(context)
            .setTitle(R.string.core_source_add_title)
            .setView(layout)
            .setPositiveButton(R.string.geo_source_save_use) { _, _ ->
                val name = etName.text.toString().trim()
                val apiUrl = etApiUrl.text.toString().trim()
                val prefix = etDownloadPrefix.text.toString().trim().takeIf { it.isNotBlank() }
                if (name.isNotEmpty() && apiUrl.isNotEmpty()) {
                    val id = "custom_" + System.currentTimeMillis()
                    val newSource = CoreSource(id, name, apiUrl, prefix, false)
                    val list = coreManager.getSources().toMutableList()
                    list.add(newSource)
                    coreManager.saveCustomSources(list)
                    coreManager.setActiveSource(id)
                    updateSourceView()
                    Toast.makeText(context, context.getString(R.string.geo_source_added, name), Toast.LENGTH_SHORT).show()
                }
            }
            .setNegativeButton(R.string.cancel, null)
            .show()
    }

    private fun checkOnlineReleases() {
        val b = binding ?: return
        val scope = (context as? androidx.lifecycle.LifecycleOwner)?.lifecycleScope 
            ?: kotlinx.coroutines.CoroutineScope(kotlinx.coroutines.Dispatchers.Main)

        b.btnCheckOnlineCore.isEnabled = false
        b.btnCheckOnlineCore.text = context.getString(R.string.core_querying_github)

        scope.launch {
            val result = coreManager.fetchOnlineReleases()

            result.onSuccess { releases ->
                b.btnCheckOnlineCore.isEnabled = true
                b.btnCheckOnlineCore.text = context.getString(R.string.core_mgr_check_github)

                if (releases.isEmpty()) {
                    Toast.makeText(context, context.getString(R.string.core_no_compatible, Build.SUPPORTED_ABIS.firstOrNull() ?: ""), Toast.LENGTH_LONG).show()
                } else {
                    val latest = releases.first()
                    val activeCore = coreManager.getActiveCore()
                    // [ANDROID-05] 走 CoreManager 统一校验入口: 仅按 64 位 SHA-256 匹配并复算磁盘实际哈希
                    val existing = kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                        coreManager.findVerifiedLocalCoreForRelease(latest)
                    }

                    if (existing != null) {
                        if (activeCore.id == existing.id) {
                            Toast.makeText(
                                context,
                                context.getString(R.string.core_already_latest, latest.tagName),
                                Toast.LENGTH_SHORT
                            ).show()
                        } else {
                            coreManager.setActiveCore(existing.id)
                            // [ANDROID-04] 切换到本地内核后须重启 :core 装载新激活内核
                            CoreController.restartCoreProcess(context)
                            refreshList()
                            updateCurrentCoreView()
                            onCoreChanged()
                            Toast.makeText(
                                context,
                                context.getString(R.string.core_found_local, latest.tagName),
                                Toast.LENGTH_LONG
                            ).show()
                        }
                    } else {
                        // 本地尚未下载该版本，启动下载并校验
                        startDownloadRelease(latest)
                    }
                }
            }.onFailure { e ->
                b.btnCheckOnlineCore.isEnabled = true
                b.btnCheckOnlineCore.text = context.getString(R.string.core_mgr_check_github)
                Toast.makeText(context, context.getString(R.string.core_query_failed, e.message ?: ""), Toast.LENGTH_LONG).show()
            }
        }
    }

    private fun startDownloadRelease(release: com.mirage.android.data.model.OnlineReleaseInfo) {
        val b = binding ?: return
        val scope = (context as? androidx.lifecycle.LifecycleOwner)?.lifecycleScope 
            ?: kotlinx.coroutines.CoroutineScope(kotlinx.coroutines.Dispatchers.Main)

        val digestHint = if (release.shortDigest != null) " [SHA-256: ${release.shortDigest}]" else ""
        b.layoutDownloadProgress.visibility = android.view.View.VISIBLE
        b.progressBarDownload.progress = 0
        b.tvDownloadStatus.text = context.getString(R.string.core_downloading_fmt, release.tagName, release.formattedSize, digestHint)
        b.tvDownloadPercent.text = "0%"
        b.btnCheckOnlineCore.isEnabled = false
        b.btnCheckOnlineCore.text = context.getString(R.string.core_downloading_btn, release.tagName)

        android.util.Log.i("Mirage", "[loader] 开始下载在线内核: ${release.tagName} from ${release.downloadUrl} (期望SHA256: ${release.expectedSha256 ?: "未指定"})")
        activeDownloadJob?.cancel()
        activeDownloadJob = scope.launch {
            val result = coreManager.downloadAndImportRelease(
                release = release,
                onStatus = { status ->
                    b.root.post {
                        b.tvDownloadStatus.text = "${release.tagName} · $status"
                    }
                },
                onProgress = { percent ->
                    b.root.post {
                        b.progressBarDownload.progress = percent
                        b.tvDownloadPercent.text = "$percent%"
                    }
                },
            )

            b.layoutDownloadProgress.visibility = android.view.View.GONE
            b.btnCheckOnlineCore.isEnabled = true
            b.btnCheckOnlineCore.text = context.getString(R.string.core_mgr_check_github)
            activeDownloadJob = null

            result.onSuccess { core ->
                android.util.Log.i("Mirage", "[loader] 在线内核下载并校验通过: ${core.name} (SHA: ${core.sha256})")
                coreManager.setActiveCore(core.id)
                // [ANDROID-04] 新下载的内核须重启 :core 进程后才真正生效
                CoreController.restartCoreProcess(context)
                refreshList()
                updateCurrentCoreView()
                onCoreChanged()
                val shaInfo = core.shortSha256?.let { " (SHA: $it)" } ?: ""
                Toast.makeText(context, context.getString(R.string.core_download_ok, core.name, shaInfo), Toast.LENGTH_LONG).show()
            }.onFailure { e ->
                android.util.Log.e("Mirage", "[loader] 在线内核下载或校验失败: ${e.message}", e)
                Toast.makeText(context, context.getString(R.string.core_download_failed, e.message ?: ""), Toast.LENGTH_LONG).show()
            }
        }
    }

    fun handleImportUri(uri: Uri) {
        try {
            val fileName = uri.lastPathSegment ?: "libmirage_custom.so"
            val displayName = fileName.substringAfterLast("/").removeSuffix(".so")

            val result = context.contentResolver.openInputStream(uri)?.use { stream ->
                coreManager.importCore(stream, displayName)
            } ?: throw IllegalArgumentException(context.getString(R.string.core_cannot_open_file))
            if (result.isSuccess) {
                val core = result.getOrThrow()
                coreManager.setActiveCore(core.id)
                // [ANDROID-04] 新导入的内核须重启 :core 进程后才真正生效
                CoreController.restartCoreProcess(context)
                refreshList()
                updateCurrentCoreView()
                onCoreChanged()
                Toast.makeText(context, context.getString(R.string.core_import_ok, core.name), Toast.LENGTH_LONG).show()
            } else {
                val msg = result.exceptionOrNull()?.message ?: context.getString(R.string.core_import_failed_default)
                AlertDialog.Builder(context)
                    .setTitle(R.string.core_import_failed_title)
                    .setMessage(msg)
                    .setPositiveButton(R.string.ok, null)
                    .show()
            }
        } catch (e: Exception) {
            AlertDialog.Builder(context)
                .setTitle(R.string.core_import_error_title)
                .setMessage(e.message)
                .setPositiveButton(R.string.ok, null)
                .show()
        }
    }

    private fun refreshList() {
        val list = coreManager.cores.value
        adapter?.submitList(list)
        adapter?.setActiveId(coreManager.activeCoreId.value)
    }

    private fun updateCurrentCoreView() {
        val b = binding ?: return
        val active = coreManager.getActiveCore()
        b.tvCurrentCoreName.text = active.name
        // [ANDROID-13] 运行时版本仅取 :core 的 AIDL; 不得回退
        // NativeLoader.getLoadedVersion() —— 那会在 UI 进程触发 System.loadLibrary。
        val loadedVer = CoreController.getCoreVersion().ifBlank { active.version }
        b.tvCurrentCoreVersion.text = "$loadedVer (${active.abi})"
    }
}
