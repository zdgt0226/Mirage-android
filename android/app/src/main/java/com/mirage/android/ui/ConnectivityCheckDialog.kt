package com.mirage.android.ui

import android.content.Context
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import androidx.appcompat.app.AppCompatActivity
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.setViewTreeLifecycleOwner
import androidx.lifecycle.setViewTreeViewModelStoreOwner
import androidx.savedstate.setViewTreeSavedStateRegistryOwner
import com.google.android.material.bottomsheet.BottomSheetBehavior
import com.google.android.material.bottomsheet.BottomSheetDialog
import com.mirage.android.R
import com.mirage.android.core.CoreController
import com.mirage.android.core.CoreManager
import com.mirage.android.data.repository.DnsRepository
import com.mirage.android.data.repository.NodeRepository
import com.mirage.android.ui.theme.MirageTheme
import com.mirage.android.ui.theme.mirage
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet6Address
import java.net.InetAddress
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * 连通性自检底部弹窗 (4 步顺序诊断: 物理网络 · 直连 DNS · 当前节点握手 · 运行内核)。
 */
internal object ConnectivityCheckDialog {

    private const val DNS_PROBE_TIMEOUT_MS = 3000
    private const val NODE_PROBE_TIMEOUT_MS = 5000

    private enum class CheckStatus { Checking, Ok, Warn, Fail }

    private data class CheckRowState(
        val titleRes: Int,
        val status: CheckStatus,
        val detail: String,
    )

    fun show(activity: AppCompatActivity) {
        val dialog = BottomSheetDialog(activity)
        val composeView = ComposeView(activity).apply {
            setViewCompositionStrategy(ViewCompositionStrategy.DisposeOnDetachedFromWindowOrReleasedFromPool)
            setContent {
                MirageTheme {
                    ConnectivityCheckSheetContent(
                        context = activity.applicationContext,
                        onDismiss = { dialog.dismiss() },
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

    @Composable
    private fun ConnectivityCheckSheetContent(
        context: Context,
        onDismiss: () -> Unit,
    ) {
        val colors = MaterialTheme.mirage
        val checkingText = stringResource(R.string.diag_checking)
        var runId by remember { mutableIntStateOf(0) }
        var isRunning by remember { mutableStateOf(true) }
        var rows by remember {
            mutableStateOf(initialRows(checkingText))
        }

        LaunchedEffect(runId) {
            isRunning = true
            rows = initialRows(checkingText)

            val netResult = withContext(Dispatchers.IO) { checkPhysicalNetwork(context) }
            rows = rows.toMutableList().also { it[0] = netResult }

            val dnsResult = withContext(Dispatchers.IO) { checkDirectDns(context) }
            rows = rows.toMutableList().also { it[1] = dnsResult }

            val nodeResult = withContext(Dispatchers.IO) { checkActiveNode(context) }
            rows = rows.toMutableList().also { it[2] = nodeResult }

            val coreResult = withContext(Dispatchers.IO) { checkActiveCore(context) }
            rows = rows.toMutableList().also { it[3] = coreResult }

            isRunning = false
        }

        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp),
            color = colors.card,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(20.dp),
            ) {
                Text(
                    text = stringResource(R.string.diag_check_title),
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.Bold,
                    color = colors.ink,
                )
                Spacer(modifier = Modifier.height(4.dp))
                Text(
                    text = stringResource(R.string.diag_check_summary),
                    style = MaterialTheme.typography.bodyMedium,
                    color = colors.inkSecondary,
                )

                Spacer(modifier = Modifier.height(16.dp))

                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(14.dp))
                        .background(colors.pillBg)
                        .border(1.dp, colors.pillStroke, RoundedCornerShape(14.dp)),
                ) {
                    rows.forEachIndexed { index, row ->
                        if (index > 0) {
                            HorizontalDivider(
                                thickness = 0.5.dp,
                                color = colors.outline.copy(alpha = 0.6f),
                                modifier = Modifier.padding(horizontal = 14.dp),
                            )
                        }
                        DiagnosticRow(row)
                    }
                }

                Spacer(modifier = Modifier.height(20.dp))

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    OutlinedButton(
                        onClick = onDismiss,
                        modifier = Modifier.weight(1f),
                    ) {
                        Text(text = stringResource(R.string.close))
                    }
                    Button(
                        onClick = { runId += 1 },
                        enabled = !isRunning,
                        modifier = Modifier.weight(1f),
                    ) {
                        Text(text = stringResource(R.string.diag_rerun))
                    }
                }
            }
        }
    }

    @Composable
    private fun DiagnosticRow(row: CheckRowState) {
        val colors = MaterialTheme.mirage
        val badgeColor = when (row.status) {
            CheckStatus.Ok -> colors.connected
            CheckStatus.Warn -> colors.ginger
            CheckStatus.Fail -> colors.error
            CheckStatus.Checking -> colors.disconnected
        }
        val detailColor = when (row.status) {
            CheckStatus.Warn -> colors.ginger
            CheckStatus.Fail -> colors.error
            CheckStatus.Ok, CheckStatus.Checking -> colors.inkSecondary
        }

        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 14.dp, vertical = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(
                modifier = Modifier.size(16.dp),
                contentAlignment = Alignment.Center,
            ) {
                if (row.status == CheckStatus.Checking) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(14.dp),
                        strokeWidth = 2.dp,
                        color = colors.blue,
                    )
                } else {
                    Box(
                        modifier = Modifier
                            .size(10.dp)
                            .clip(CircleShape)
                            .background(badgeColor),
                    )
                }
            }
            Spacer(modifier = Modifier.width(12.dp))
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = stringResource(row.titleRes),
                    style = MaterialTheme.typography.titleSmall,
                    color = colors.ink,
                )
                Spacer(modifier = Modifier.height(2.dp))
                Text(
                    text = row.detail,
                    style = MaterialTheme.typography.bodyMedium.copy(fontFeatureSettings = "tnum"),
                    color = detailColor,
                )
            }
        }
    }

    private fun initialRows(checkingText: String): List<CheckRowState> = listOf(
        CheckRowState(R.string.diag_step_network, CheckStatus.Checking, checkingText),
        CheckRowState(R.string.diag_step_dns, CheckStatus.Checking, checkingText),
        CheckRowState(R.string.diag_step_node, CheckStatus.Checking, checkingText),
        CheckRowState(R.string.diag_step_core, CheckStatus.Checking, checkingText),
    )

    @Suppress("DEPRECATION")
    private fun checkPhysicalNetwork(context: Context): CheckRowState {
        val cm = context.getSystemService(ConnectivityManager::class.java)
            ?: return CheckRowState(
                R.string.diag_step_network,
                CheckStatus.Fail,
                context.getString(R.string.diag_net_none),
            )

        fun isPhysical(caps: NetworkCapabilities?): Boolean {
            if (caps == null) return false
            return !caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
                caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)
        }

        val activeCaps = cm.activeNetwork?.let { cm.getNetworkCapabilities(it) }
        var chosenCaps: NetworkCapabilities? = if (isPhysical(activeCaps)) activeCaps else null
        if (chosenCaps == null || !chosenCaps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
            for (net in cm.allNetworks) {
                val caps = cm.getNetworkCapabilities(net)
                if (!isPhysical(caps)) continue
                if (caps!!.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
                    chosenCaps = caps
                    break
                }
                if (chosenCaps == null) {
                    chosenCaps = caps
                }
            }
        }

        if (chosenCaps == null) {
            return CheckRowState(
                R.string.diag_step_network,
                CheckStatus.Fail,
                context.getString(R.string.diag_net_none),
            )
        }

        val transport = when {
            chosenCaps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "Wi-Fi"
            chosenCaps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "Cellular"
            chosenCaps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "Ethernet"
            else -> "Network"
        }
        val validated = chosenCaps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
        return if (validated) {
            CheckRowState(
                R.string.diag_step_network,
                CheckStatus.Ok,
                context.getString(R.string.diag_net_ok, transport),
            )
        } else {
            CheckRowState(
                R.string.diag_step_network,
                CheckStatus.Warn,
                context.getString(R.string.diag_net_unvalidated, transport),
            )
        }
    }

    private fun checkDirectDns(context: Context): CheckRowState {
        val directDns = DnsRepository.getInstance(context).getDirectDns()
        val rttMs = probeUdpDnsExampleCom(directDns, DNS_PROBE_TIMEOUT_MS)
        return if (rttMs != null) {
            CheckRowState(
                R.string.diag_step_dns,
                CheckStatus.Ok,
                context.getString(R.string.diag_dns_ok, directDns, rttMs),
            )
        } else {
            CheckRowState(
                R.string.diag_step_dns,
                CheckStatus.Fail,
                context.getString(R.string.diag_dns_fail, directDns),
            )
        }
    }

    /**
     * 发送标准 RFC 1035 UDP DNS A 查询 (example.com) 验证直连 DNS 可达性与 RTT。
     * 按目标地址族显式绑定本地 socket (IPv4 绑 0.0.0.0 / IPv6 绑 ::)。
     */
    private fun probeUdpDnsExampleCom(serverIp: String, timeoutMs: Int): Long? = runCatching {
        val targetAddr = InetAddress.getByName(serverIp)
        val bindAddr = if (targetAddr is Inet6Address) {
            InetAddress.getByName("::")
        } else {
            InetAddress.getByName("0.0.0.0")
        }
        val txId = (System.nanoTime() and 0xFFFF).toInt()
        val query = byteArrayOf(
            (txId ushr 8).toByte(), (txId and 0xFF).toByte(),
            0x01, 0x00, // RD=1
            0x00, 0x01, // QDCOUNT=1
            0x00, 0x00, // ANCOUNT=0
            0x00, 0x00, // NSCOUNT=0
            0x00, 0x00, // ARCOUNT=0
            7, 'e'.code.toByte(), 'x'.code.toByte(), 'a'.code.toByte(), 'm'.code.toByte(),
            'p'.code.toByte(), 'l'.code.toByte(), 'e'.code.toByte(),
            3, 'c'.code.toByte(), 'o'.code.toByte(), 'm'.code.toByte(),
            0x00,
            0x00, 0x01, // QTYPE=A
            0x00, 0x01, // QCLASS=IN
        )

        DatagramSocket(0, bindAddr).use { socket ->
            socket.soTimeout = timeoutMs
            val respBuf = ByteArray(512)
            val respPacket = DatagramPacket(respBuf, respBuf.size)
            val startNs = System.nanoTime()
            socket.send(DatagramPacket(query, query.size, targetAddr, 53))
            socket.receive(respPacket)
            val elapsedMs = ((System.nanoTime() - startNs) / 1_000_000L).coerceAtLeast(1L)
            val validResp = respPacket.length >= 12 &&
                respBuf[0] == query[0] &&
                respBuf[1] == query[1] &&
                (respBuf[2].toInt() and 0x80) != 0
            if (validResp) elapsedMs else null
        }
    }.getOrNull()

    private fun checkActiveNode(context: Context): CheckRowState {
        val node = NodeRepository.getInstance(context).getSelectedNode()
            ?: return CheckRowState(
                R.string.diag_step_node,
                CheckStatus.Warn,
                context.getString(R.string.diag_node_none),
            )

        val rtt = CoreController.testNode(node.uri, NODE_PROBE_TIMEOUT_MS)
        return if (rtt >= 0L) {
            CheckRowState(
                R.string.diag_step_node,
                CheckStatus.Ok,
                context.getString(R.string.diag_node_ok, node.displayName, rtt),
            )
        } else {
            CheckRowState(
                R.string.diag_step_node,
                CheckStatus.Fail,
                context.getString(R.string.diag_node_fail, node.displayName),
            )
        }
    }

    private fun checkActiveCore(context: Context): CheckRowState {
        val activeCore = CoreManager.getInstance(context).getActiveCore()
        val ver = CoreController.getCoreVersion().ifBlank { activeCore.version }
        return if (activeCore.isBuiltin) {
            CheckRowState(
                R.string.diag_step_core,
                CheckStatus.Ok,
                context.getString(R.string.diag_core_builtin, ver),
            )
        } else {
            CheckRowState(
                R.string.diag_step_core,
                CheckStatus.Warn,
                context.getString(R.string.diag_core_custom_warn, "${activeCore.name} ($ver)"),
            )
        }
    }
}
