package com.mirage.android.core

import android.net.LocalSocket
import android.net.LocalSocketAddress
import android.util.Log
import java.io.Closeable
import java.io.InputStream
import java.io.OutputStream
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.ServerSocket
import java.net.Socket
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

/**
 * 临时本地 HTTP CONNECT 代理桥接器（GeoManager 与 CoreManager 共用）。
 *
 * 因 `com.mirage.android` 自身被排除在 VpnService 之外以防止路由回环，
 * 应用内发起的 HTTPS 下载若直接调用 `URL.openConnection()` 会绕过 VPN 裸连物理网卡。
 * 本桥接器在回环地址开放临时代理端口，将 `HttpsURLConnection` 的 `CONNECT host:443`
 * 经抽象 Unix 域套接字 `@mirage_internal_proxy.sock` 转发到 `:core` 进程当前活跃的
 * Mirage 加密隧道中，生命周期严格绑定于单次更新调用（`use {}` / `finally` 立即关闭）。
 */
internal class TunnelHttpProxyBridge : Closeable {

    private val server = ServerSocket(0, 8, InetAddress.getLoopbackAddress())
    private val closed = AtomicBoolean(false)
    val tunnelErrors = AtomicInteger(0)
    val proxy: Proxy = Proxy(
        Proxy.Type.HTTP,
        InetSocketAddress(InetAddress.getLoopbackAddress(), server.localPort),
    )

    init {
        Thread({
            while (!closed.get()) {
                val client = try {
                    server.accept()
                } catch (_: Exception) {
                    break
                }
                Thread({ handleClient(client) }, "mirage-internal-proxy-worker").apply {
                    isDaemon = true
                    start()
                }
            }
        }, "mirage-internal-proxy-accept").apply {
            isDaemon = true
            start()
        }
    }

    private fun handleClient(client: Socket) {
        var upstream: LocalSocket? = null
        try {
            client.soTimeout = 15_000
            val clientIn = client.getInputStream()
            val clientOut = client.getOutputStream()

            val requestLine = readAsciiLine(clientIn, 1024) ?: return
            // 逐字节消费 HTTP 头部直至空行，避免缓冲预读吞掉 TLS ClientHello
            while (true) {
                val hdr = readAsciiLine(clientIn, 4096) ?: return
                if (hdr.isEmpty()) break
            }

            val parts = requestLine.trim().split(Regex("\\s+"))
            if (parts.size < 2 || !parts[0].equals("CONNECT", ignoreCase = true)) {
                clientOut.write("HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n".toByteArray())
                clientOut.flush()
                return
            }
            val authority = parts[1].trim()
            val colonIdx = authority.lastIndexOf(':')
            if (colonIdx <= 0 || authority.substring(colonIdx + 1) != "443") {
                clientOut.write("HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n".toByteArray())
                clientOut.flush()
                return
            }

            val ls = LocalSocket()
            upstream = ls
            // Android LocalSocket 必须在 connect() 创建底层 fd 之后才能设置 soTimeout，
            // 否则会抛 IOException: socket not created。
            ls.connect(
                LocalSocketAddress(INTERNAL_PROXY_SOCKET, LocalSocketAddress.Namespace.ABSTRACT),
            )
            ls.soTimeout = 15_000

            val upOut = ls.outputStream
            val upIn = ls.inputStream
            upOut.write("CONNECT $authority\n".toByteArray(Charsets.US_ASCII))
            upOut.flush()

            val statusLine = readAsciiLine(upIn, 128)?.trim() ?: ""
            if (statusLine != "OK") {
                tunnelErrors.incrementAndGet()
                Log.w(TAG, "内部隧道代理握手失败 ($authority): $statusLine")
                clientOut.write("HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n".toByteArray())
                clientOut.flush()
                return
            }

            clientOut.write("HTTP/1.1 200 Connection Established\r\n\r\n".toByteArray())
            clientOut.flush()

            client.soTimeout = 45_000
            ls.soTimeout = 45_000

            val upThread = Thread({
                pump(clientIn, upOut)
                runCatching { ls.shutdownOutput() }
            }, "mirage-internal-proxy-up").apply {
                isDaemon = true
                start()
            }
            pump(upIn, clientOut)
            runCatching { client.shutdownOutput() }
            runCatching { upThread.join(2000) }
        } catch (e: Exception) {
            tunnelErrors.incrementAndGet()
            Log.d(TAG, "内部隧道代理连接结束: ${e.javaClass.simpleName}: ${e.message}")
        } finally {
            runCatching { upstream?.close() }
            runCatching { client.close() }
        }
    }

    override fun close() {
        if (closed.compareAndSet(false, true)) {
            runCatching { server.close() }
        }
    }

    companion object {
        private const val TAG = "TunnelHttpProxyBridge"
        private const val INTERNAL_PROXY_SOCKET = "mirage_internal_proxy.sock"

        fun startIfAvailable(): TunnelHttpProxyBridge? {
            // 直接探测 @mirage_internal_proxy.sock：该抽象套接字仅在 :core 活跃运行期间存在，
            // 断开 VPN 时立即卸载，不依赖 UI 侧 AIDL 绑定状态，探测耗时 <0.1ms。
            return try {
                LocalSocket().use { probe ->
                    probe.connect(
                        LocalSocketAddress(INTERNAL_PROXY_SOCKET, LocalSocketAddress.Namespace.ABSTRACT),
                    )
                }
                TunnelHttpProxyBridge()
            } catch (e: Exception) {
                Log.d(TAG, "内部隧道代理未就绪，使用直连: ${e.message}")
                null
            }
        }

        private fun readAsciiLine(input: InputStream, maxLen: Int): String? {
            val sb = StringBuilder(64)
            while (sb.length < maxLen) {
                val b = input.read()
                if (b == -1) return if (sb.isEmpty()) null else sb.toString()
                if (b == '\n'.code) break
                if (b != '\r'.code) sb.append(b.toChar())
            }
            return sb.toString()
        }

        private fun pump(input: InputStream, output: OutputStream) {
            val buf = ByteArray(32 * 1024)
            try {
                while (true) {
                    val n = input.read(buf)
                    if (n <= 0) break
                    output.write(buf, 0, n)
                    output.flush()
                }
            } catch (_: Exception) {
            }
        }
    }
}
