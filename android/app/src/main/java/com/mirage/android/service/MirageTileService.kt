package com.mirage.android.service

import android.content.Intent
import android.graphics.drawable.Icon
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.VpnService
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import androidx.annotation.RequiresApi
import com.mirage.android.CoreService
import com.mirage.android.MainActivity
import com.mirage.android.R
import com.mirage.android.core.CoreController
import com.mirage.android.core.NodeStore

/**
 * 任务栏 / 下拉控制中心快捷设置磁贴 (Quick Settings Tile)。
 * 允许用户直接在系统下拉控制中心磁贴中一键开关 Mirage VPN。
 */
@RequiresApi(Build.VERSION_CODES.N)
class MirageTileService : TileService() {

    override fun onStartListening() {
        super.onStartListening()
        updateTileState(isVpnRunning())
    }

    override fun onClick() {
        super.onClick()
        val running = isVpnRunning()
        if (running) {
            // 修复 S1: 仅保留单条服务意图停止路径，彻底消除多重触发
            val stopIntent = Intent(this, CoreService::class.java).setAction(CoreService.ACTION_STOP)
            runCatching { startService(stopIntent) }
            updateTileState(false)
        } else {
            // 修复 M7: 若 VPN 尚未在系统授权，拉起主页面引导授权，避免静默失败
            if (VpnService.prepare(this) != null) {
                val appIntent = Intent(this, MainActivity::class.java).apply {
                    flags = Intent.FLAG_ACTIVITY_NEW_TASK
                }
                startActivityAndCollapseCompat(appIntent)
                return
            }

            // 检查是否有节点
            val selected = NodeStore.getSelectedUri(this)
            if (selected.isBlank()) {
                val appIntent = Intent(this, MainActivity::class.java).apply {
                    flags = Intent.FLAG_ACTIVITY_NEW_TASK
                }
                startActivityAndCollapseCompat(appIntent)
                return
            }
            // 统一启动 Intent 构造器 (与 VpnRepository.startVpn 同源):
            // 磁贴启动不得丢失用户的 DNS/IPv6/MTU/bypassLAN/QUIC/UDP Mux/分应用/规则/出站模式配置。
            val startIntent = CoreService.buildStartIntent(this, selected)
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                    startForegroundService(startIntent)
                } else {
                    startService(startIntent)
                }
                updateTileState(true)
            } catch (e: Throwable) {
                // Android 14/15+ 后台启动限制 (ForegroundServiceStartNotAllowedException 等)
                // 回退为拉起前台 Activity 触发连接
                val appIntent = Intent(this, MainActivity::class.java).apply {
                    flags = Intent.FLAG_ACTIVITY_NEW_TASK
                    putExtra("auto_connect", true)
                }
                startActivityAndCollapseCompat(appIntent)
            }
        }
    }

    private fun startActivityAndCollapseCompat(intent: Intent) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val pendingIntent = android.app.PendingIntent.getActivity(
                this,
                0,
                intent,
                android.app.PendingIntent.FLAG_UPDATE_CURRENT or android.app.PendingIntent.FLAG_IMMUTABLE
            )
            startActivityAndCollapse(pendingIntent)
        } else {
            @Suppress("DEPRECATION")
            startActivityAndCollapse(intent)
        }
    }

    private fun isVpnRunning(): Boolean {
        val isBound = CoreController.isBound()
        val coreRunning = if (isBound) CoreController.isRunning() else false
        val sentinelExists = CoreService.isSentinelActive(this)
        val hasVpnTransport = hasActiveVpnTransport()
        val isVpnPrepared = runCatching { VpnService.prepare(this) == null }.getOrDefault(false)
        return resolveTileRunningState(
            isCoreBound = isBound,
            coreReportedRunning = coreRunning,
            sentinelExists = sentinelExists,
            hasVpnTransport = hasVpnTransport,
            isVpnPrepared = isVpnPrepared,
        )
    }

    @Suppress("DEPRECATION")
    private fun hasActiveVpnTransport(): Boolean {
        val cm = getSystemService(ConnectivityManager::class.java) ?: return false
        return cm.allNetworks.any { net ->
            val caps = cm.getNetworkCapabilities(net)
            caps != null && caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN)
        }
    }

    private fun resolveActiveNodeName(): String {
        val fromSentinel = CoreService.readSentinelNodeName(this)
        if (fromSentinel.isNotBlank()) return fromSentinel
        val selectedUri = NodeStore.getSelectedUri(this)
        if (selectedUri.isBlank()) return ""
        return CoreService.resolveActiveNodeName(selectedUri, NodeStore.getNodes(this))
    }

    private fun updateTileState(active: Boolean) {
        val tile = qsTile ?: return
        val appName = getString(R.string.app_name)
        val connectedLabel = getString(R.string.tile_subtitle_connected)
        val disconnectedLabel = getString(R.string.tile_subtitle_disconnected)

        tile.state = if (active) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
        tile.icon = Icon.createWithResource(this, R.drawable.ic_notification_mirage)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            tile.label = appName
            tile.subtitle = if (active) {
                resolveActiveNodeName().ifBlank { connectedLabel }
            } else {
                disconnectedLabel
            }
        } else {
            val status = if (active) connectedLabel else disconnectedLabel
            tile.label = "$appName · $status"
        }
        tile.updateTile()
    }

    internal companion object {
        /**
         * 跨进程安全的磁贴运行态裁决逻辑 (纯逻辑 / JVM 可单测)。
         *
         * 1. 若 UI 进程已绑定 `:core`，直接以 [coreReportedRunning] 为准；
         * 2. 若未绑定（应用退至后台 / 冷启），必须同时满足:
         *    - `:core` 写入的 `filesDir/mirage_vpn_active` 哨兵文件存在（杜绝其他 VPN 如 WireGuard/Tailscale 误亮）;
         *    - 系统存在活跃 `TRANSPORT_VPN` 网络（杜绝 `:core` 崩溃/SIGKILL 后陈旧哨兵常亮）;
         *    - `VpnService.prepare(ctx) == null`（杜绝 `:core` SIGKILL 后被其他 VPN 接管导致误亮）。
         */
        fun resolveTileRunningState(
            isCoreBound: Boolean,
            coreReportedRunning: Boolean,
            sentinelExists: Boolean,
            hasVpnTransport: Boolean,
            isVpnPrepared: Boolean,
        ): Boolean {
            if (isCoreBound) {
                return coreReportedRunning
            }
            return sentinelExists && hasVpnTransport && isVpnPrepared
        }
    }
}
