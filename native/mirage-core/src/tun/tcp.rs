//! TCP 数据面: smoltcp TcpSocket → tokio 流适配 + 与 Mirage 隧道的双向中继。
//!
//! 完全复用上游 WG 模块 `WgTcpStream` 的桥接模式:
//! - smoltcp 的**轮询式** socket 用 `register_recv_waker`/`register_send_waker` 接到
//!   tokio waker (需 `async` feature), 无数据时 Pending 而不是 sleep。
//! - 每次 `send_slice`/`recv_slice` 之后必须在**同一次持锁期间**驱动 smoltcp 生成
//!   IP 包 (否则要等下一个 25ms tick, 每个往返白加延迟), 释放锁后再 notify 泵刷出 tx。
//! - socket 关闭必须**先 poll 再 remove**: FIN 是 poll 遍历仍在 SocketSet 里的 socket
//!   时才生成的; remove 在 poll 之后, 否则 FIN 永远发不出去。
//! - 句柄有效性用连接代次 (`handle_gen`) O(1) 校验, 防 smoltcp 槽位复用 (ABA)。
//! - 读写半程拆分用 [`TunTcpStream::into_split`] (共享 `Arc<TunTcpInner>`, 无额外锁),
//!   不用 `tokio::io::split` (后者对同一连接读写互斥)。

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tracing::{debug, warn};

use crate::proxy::outbound::Address;
use crate::proxy::tunnel::Tunnel;
use crate::tun::{handle_is_current, lock_inner, smol_now, TunInner, TunStack};

/// 活跃 TCP 连接计数 (含隧道/直连, 流量监测用)。
pub static TCP_ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// RAII: 退出时 TCP_ACTIVE-1。
struct TcpActiveGuard;
impl Drop for TcpActiveGuard {
    fn drop(&mut self) {
        TCP_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 建连 (SYN→Established) 超时。catcher 被 SYN 接住后一般一个 RTT 内完成握手。
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// [TUN-09] 区分「对端 RST 异常重置」与「正常 FIN 关闭」。纯函数, 便于单测。
///
/// smoltcp 收到 RST 后 socket 直接进入 `Closed`; 正常双端 FIN 关闭在本地未关闭前
/// 依次经历 `CloseWait` / `FinWait1` / `FinWait2` / `Closing` / `LastAck` /
/// `TimeWait`, 双方全部关闭完毕后才到达 `Closed`。因此 `Closed && !local_closed`
/// (本地从未调用过 close()) 只能是对端 RST 异常重置; 本地已主动关闭
/// (local_closed=true) 后到达 `Closed` 属正常结束, 不得误判为 RST。
fn is_peer_rst_closed(state: tcp::State, local_closed: bool) -> bool {
    state == tcp::State::Closed && !local_closed
}

/// 一条已建立连接的共享状态: 读/写半程 (`into_split`) 与未拆分的 [`TunTcpStream`]
/// 都经 `Arc` 共享它, 全部引用 drop 后才在 [`TunTcpInner::drop`] 里优雅 `close()`。
struct TunTcpInner {
    stack: Arc<TunStack>,
    handle: SocketHandle,
    /// 建连时登记的连接代次: O(1) 句柄有效性校验, 防 smoltcp 槽位复用 (ABA)。
    conn_gen: u64,
    alive: Arc<AtomicBool>,
    /// [TUN-09] 本地是否已主动发起关闭 (close()/poll_shutdown/Drop)。
    /// 用于区分对端 RST (直接 Closed) 与正常双端 FIN 关闭 (排空后才 Closed)。
    local_closed: AtomicBool,
}

impl TunTcpInner {
    /// 句柄是否仍对应当前连接 (代次一致)。调用方需已持 `TunInner` 锁。
    fn is_current(&self, g: &TunInner) -> bool {
        handle_is_current(&g.handle_gen, self.handle, self.conn_gen)
    }

    /// 优雅关闭: 发 FIN 并**在同一次持锁期间** poll 一次, 释放锁后仅 notify 泵。
    fn close(&self) {
        if !self.alive.swap(false, Ordering::Relaxed) {
            return;
        }
        // [TUN-09] 登记本地主动关闭: 后续 poll_read 遇到 Closed 状态时
        // 视为正常双端 FIN 结束 (EOF) 而非对端 RST。
        self.local_closed.store(true, Ordering::Relaxed);
        {
            let mut g = lock_inner(&self.stack.inner);
            if self.is_current(&g) {
                let TunInner {
                    iface,
                    device,
                    sockets,
                    ..
                } = &mut *g;
                sockets.get_mut::<tcp::Socket>(self.handle).close();
                iface.poll(smol_now(self.stack.start), device, sockets);
            }
        }
        self.stack.wake.notify_one();
    }

    fn poll_read(&self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let mut g = lock_inner(&self.stack.inner);
        let mut total = 0usize;
        let done = {
            if !self.is_current(&g) {
                return Poll::Ready(Ok(())); // Socket 已释放，视为 EOF
            }
            let TunInner { sockets, .. } = &mut *g;
            let sock = sockets.get_mut::<tcp::Socket>(self.handle);
            if sock.can_recv() {
                let mut err = None;
                while sock.can_recv() && buf.remaining() > 0 {
                    match sock.recv_slice(buf.initialize_unfilled()) {
                        Ok(n) if n > 0 => {
                            buf.advance(n);
                            total += n;
                        }
                        Ok(_) => break,
                        Err(e) => {
                            err = Some(io::Error::new(
                                io::ErrorKind::ConnectionReset,
                                format!("{e:?}"),
                            ));
                            break;
                        }
                    }
                }
                if let Some(e) = err {
                    return Poll::Ready(Err(e));
                }
                Some(total)
            } else if !sock.may_recv() {
                // [TUN-09] 对端 RST 异常重置 → ConnectionReset: 上层 relay 快速 abort
                // 关闭, 而非当作正常 EOF 向远端发 close_notify/FIN 再白等 30s 排空。
                if is_peer_rst_closed(sock.state(), self.local_closed.load(Ordering::Relaxed)) {
                    return Poll::Ready(Err(io::Error::from(io::ErrorKind::ConnectionReset)));
                }
                // 对端已 FIN → EOF
                None
            } else {
                sock.register_recv_waker(cx.waker());
                return Poll::Pending;
            }
        };
        let polled = done.is_some_and(|n| n > 0);
        if polled {
            // **同一次持锁期间**驱动 smoltcp (生成 ACK/窗口更新等 IP 包),
            // 不再二次抢锁调 poll_now()。
            let TunInner {
                iface,
                device,
                sockets,
                ..
            } = &mut *g;
            iface.poll(smol_now(self.stack.start), device, sockets);
        }
        // 必须先释放锁再唤醒泵, 避免泵线程在另一核立即抢锁自旋/阻塞。
        drop(g);
        if polled {
            self.stack.wake.notify_one();
        }
        Poll::Ready(Ok(()))
    }

    fn poll_write(&self, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let mut g = lock_inner(&self.stack.inner);
        let n = {
            if !self.is_current(&g) {
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
            }
            let TunInner { sockets, .. } = &mut *g;
            let sock = sockets.get_mut::<tcp::Socket>(self.handle);
            if !sock.may_send() {
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
            }
            if !sock.can_send() {
                sock.register_send_waker(cx.waker());
                return Poll::Pending;
            }
            sock.send_slice(data)
                .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, format!("{e:?}")))?
        };
        if n > 0 {
            // **同一次持锁期间**驱动 smoltcp 生成本次写入的 IP 包。
            let TunInner {
                iface,
                device,
                sockets,
                ..
            } = &mut *g;
            iface.poll(smol_now(self.stack.start), device, sockets);
        }
        // 必须先释放锁再唤醒泵, 避免泵线程在另一核立即抢锁自旋/阻塞。
        drop(g);
        if n > 0 {
            self.stack.wake.notify_one();
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        {
            let mut g = lock_inner(&self.stack.inner);
            if self.is_current(&g) {
                let TunInner {
                    iface,
                    device,
                    sockets,
                    ..
                } = &mut *g;
                iface.poll(smol_now(self.stack.start), device, sockets);
            }
        }
        self.stack.wake.notify_one();
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.close();
        Poll::Ready(Ok(()))
    }
}

impl Drop for TunTcpInner {
    fn drop(&mut self) {
        // 读/写半程全部 drop 后才执行优雅 close, 保持原 RAII 语义。
        self.close();
    }
}

/// 一条已建立的 TCP 连接 (smoltcp 侧)。
pub struct TunTcpStream {
    inner: Arc<TunTcpInner>,
    /// 缓存的源端 (src ip, src port) —— 对应客户端本地端口。
    src: Option<(std::net::IpAddr, u16)>,
    /// 缓存的目标 (dst ip, dst port) —— socket 建立后从 local_endpoint 取一次。
    dst: Option<(std::net::IpAddr, u16)>,
}

impl TunTcpStream {
    /// 从 catcher socket 构造; 等到 Established 才返回。
    pub async fn from_catcher(stack: Arc<TunStack>, handle: SocketHandle) -> io::Result<Self> {
        // 取预扫描时登记的连接代次 (O(1)): socket 已被回收则立即拒绝。
        let conn_gen = {
            let g = lock_inner(&stack.inner);
            g.handle_gen
                .get(&handle)
                .copied()
                .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionAborted, "连接已被清理"))?
        };
        let inner = Arc::new(TunTcpInner {
            stack,
            handle,
            conn_gen,
            alive: Arc::new(AtomicBool::new(true)),
            local_closed: AtomicBool::new(false),
        });
        let stream = Self {
            inner: Arc::clone(&inner),
            src: None,
            dst: None,
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, stream.wait_established()).await {
            Ok(r) => r?,
            Err(_) => {
                // 超时: stream 在此 drop, inner 引用计数归零时 close + remove, 不留残骸。
                return Err(io::Error::new(io::ErrorKind::TimedOut, "TCP 握手超时"));
            }
        }
        Ok(stream)
    }

    async fn wait_established(&self) -> io::Result<()> {
        std::future::poll_fn(|cx| {
            let mut g = lock_inner(&self.inner.stack.inner);
            if !self.inner.is_current(&g) {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "连接已被清理",
                )));
            }
            let TunInner { sockets, .. } = &mut *g;
            let sock = sockets.get_mut::<tcp::Socket>(self.inner.handle);
            match sock.state() {
                tcp::State::Established => Poll::Ready(Ok(())),
                tcp::State::Closed | tcp::State::TimeWait => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "连接被拒绝/重置",
                ))),
                _ => {
                    sock.register_recv_waker(cx.waker());
                    sock.register_send_waker(cx.waker());
                    Poll::Pending
                }
            }
        })
        .await
    }

    /// 目标地址 (dst ip:port) —— 连接建立后调用。
    pub fn destination(&mut self) -> Option<(std::net::IpAddr, u16)> {
        if let Some(d) = self.dst {
            return Some(d);
        }
        let g = lock_inner(&self.inner.stack.inner);
        if !self.inner.is_current(&g) {
            return None;
        }
        let sock = g.sockets.get::<tcp::Socket>(self.inner.handle);
        let d = sock.local_endpoint().map(|ep| (ep.addr.into(), ep.port));
        drop(g);
        self.dst = d;
        d
    }

    /// 源地址 (src ip:port) —— 连接建立后调用 (对应客户端本地端口与临时地址)。
    pub fn source(&mut self) -> Option<(std::net::IpAddr, u16)> {
        if let Some(s) = self.src {
            return Some(s);
        }
        let g = lock_inner(&self.inner.stack.inner);
        if !self.inner.is_current(&g) {
            return None;
        }
        let sock = g.sockets.get::<tcp::Socket>(self.inner.handle);
        let s = sock.remote_endpoint().map(|ep| (ep.addr.into(), ep.port));
        drop(g);
        self.src = s;
        s
    }

    /// 取一个强制切断句柄, 见 [`TunTcpAbortHandle`]。
    pub fn abort_handle(&self) -> TunTcpAbortHandle {
        TunTcpAbortHandle {
            stack: self.inner.stack.clone(),
            handle: self.inner.handle,
            conn_gen: self.inner.conn_gen,
            alive: self.inner.alive.clone(),
        }
    }

    /// 关闭连接并触发优雅半关闭 (由 sweep 延迟深度回收，杜绝向客户端回送 TCP RST)。
    pub fn close(&self) {
        self.inner.close();
    }

    /// 拆成互不阻塞的读/写半程: 两半程经 `Arc<TunTcpInner>` 共享连接状态,
    /// 无额外 `tokio::sync::Mutex` (取代 `tokio::io::split` 的同连接读写互斥);
    /// 全部半程 drop 后才优雅关闭 socket。
    pub fn into_split(self) -> (TunTcpReadHalf, TunTcpWriteHalf) {
        let inner = self.inner;
        (
            TunTcpReadHalf {
                inner: Arc::clone(&inner),
            },
            TunTcpWriteHalf { inner },
        )
    }
}

/// 读半程: 实现 [`AsyncRead`], 与写半程共享连接状态, 读写互不阻塞。
pub struct TunTcpReadHalf {
    inner: Arc<TunTcpInner>,
}

impl AsyncRead for TunTcpReadHalf {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.inner.poll_read(cx, buf)
    }
}

/// 写半程: 实现 [`AsyncWrite`], 与读半程共享连接状态, 读写互不阻塞。
pub struct TunTcpWriteHalf {
    inner: Arc<TunTcpInner>,
}

impl AsyncWrite for TunTcpWriteHalf {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_shutdown(cx)
    }
}

impl AsyncRead for TunTcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.inner.poll_read(cx, buf)
    }
}

impl AsyncWrite for TunTcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_shutdown(cx)
    }
}

/// 强制切断一条连接用的句柄 (用户在连接列表里点「断开」)。
///
/// 与 [`TunTcpStream::close`] 的优雅半关闭相反: 向客户端回 RST, 并丢弃发送缓冲里
/// 尚未发出的数据。优雅关闭会把缓冲排空后才发 FIN, 读得慢的客户端因此还要再收
/// 一阵数据才知道连接没了 —— 那不是「断开」该有的语义 (RFC 9293 §3.10.5 ABORT)。
///
/// 流在转发循环里被 [`TunTcpStream::into_split`] 拆进两个半程之后就拿不到了, 所以
/// 在拆分之前先取一个句柄留在外面。它与流共享 `alive`: 这里先置位, 流随后 drop
/// 时的优雅 `close()` 即成空操作, 不会在 RST 之后再补一个 FIN。
#[derive(Clone)]
pub struct TunTcpAbortHandle {
    stack: Arc<TunStack>,
    handle: SocketHandle,
    conn_gen: u64,
    alive: Arc<AtomicBool>,
}

impl TunTcpAbortHandle {
    pub fn abort(&self) {
        if !self.alive.swap(false, Ordering::Relaxed) {
            return;
        }
        {
            let mut g = lock_inner(&self.stack.inner);
            if handle_is_current(&g.handle_gen, self.handle, self.conn_gen) {
                let TunInner {
                    iface,
                    device,
                    sockets,
                    ..
                } = &mut *g;
                sockets.get_mut::<tcp::Socket>(self.handle).abort();
                // **同一次持锁期间**驱动 smoltcp 发出 RST, 释放锁后仅 notify 泵。
                iface.poll(smol_now(self.stack.start), device, sockets);
            }
        }
        self.stack.wake.notify_one();
    }
}

/// 半关闭排空阶段的无进展空闲上限: 一侧关闭后继续排空另一侧时,
/// 若连续该时长没有任何字节进展则放弃排空 (取代旧的 3s/2s 墙钟超时)。
const HALF_CLOSE_DRAIN_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

/// 服务端先正常关闭 (FIN/close_notify) 后的上行排空无进展上限:
/// 浏览器/微信 Keep-Alive 池在服务端关连接后往往很久不回 FIN, 用 30s 会造成大量
/// 512KB smoltcp socket 滞留; 3s 仍按字节进展续命, 活跃上传不中断, 空闲连接 3s 快收。
const SERVER_CLOSED_UPLOAD_DRAIN_IDLE: std::time::Duration = std::time::Duration::from_secs(3);

/// IM/推送类应用长连接保活: 空闲超时触发前若后台溯源判定为 IM 应用,
/// 把超时抬升到至少 900s, 防止微信/QQ/Telegram 等长连接被过早掐断
/// (也防止被 zombie_decays 越缩越短)。
fn effective_idle_timeout(current: std::time::Duration, is_im_app: bool) -> std::time::Duration {
    if is_im_app {
        current.max(std::time::Duration::from_secs(900))
    } else {
        current
    }
}

/// 半关闭排空: 只要 `progress_counter` 仍在增长就持续等待 `fut` (按字节进展续命),
/// 每个 `drain_idle` 窗口检查一次, 无进展才返回 `None` 放弃。
async fn drain_while_progressing<F, T>(
    fut: F,
    progress_counter: &std::sync::atomic::AtomicU64,
    drain_idle: std::time::Duration,
) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    tokio::pin!(fut);
    let mut last = progress_counter.load(std::sync::atomic::Ordering::Relaxed);
    loop {
        tokio::select! {
            res = &mut fut => return Some(res),
            _ = tokio::time::sleep(drain_idle) => {
                let cur = progress_counter.load(std::sync::atomic::Ordering::Relaxed);
                if cur == last {
                    return None;
                }
                last = cur;
            }
        }
    }
}

/// [C3] TLS ClientHello 透明故障转移上限: 1 次首试 + 最多 2 次重放
/// (对齐上游 hikyaku maxReplays = 2)。
const MAX_TLS_REPLAY_ATTEMPTS: usize = 3;
/// [C3] 透明故障转移首响应等待上限 (仅前两次尝试生效, 防半死 NAT 池连接
/// 卡死到空闲超时; 末次不截断, 交由常规双向转发的自适应空闲超时兑底)。
const TLS_FIRST_RESP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
/// [C3] 允许重放的 TLS ClientHello 最大缓冲 (64KB, 对齐上游 hikyaku maxReplayBuffer)。
const MAX_TLS_REPLAY_BYTES: usize = 65536;

/// [C3] 判断首包是否为完整、可安全重放的 TLS ClientHello 记录。
/// 严格校验: 记录头 `len >= 9 && 0x16 && 0x03 x && buf[2] <= 0x04`、
/// 记录长度收齐 (`5 + rec_len <= len` 且总长 `<= 64KB`)、HandshakeType=0x01。
/// 仅对此类幂等握手做透明故障转移: 重放只会让源站开启新 TLS 握手,
/// 绝不重复执行明文 HTTP POST 等有副作用的请求; 同时要求整条 ClientHello
/// 记录已收齐, 保证源站必先回 ServerHello, 等首响应不会死锁。
fn is_complete_tls_client_hello(buf: &[u8]) -> bool {
    if buf.len() < 9 || buf.len() > MAX_TLS_REPLAY_BYTES {
        return false;
    }
    // 记录头: ContentType=Handshake(0x16), 主版本 0x03, 次版本 <= 0x04;
    // buf[5] = HandshakeType (ClientHello=0x01)。
    if buf[0] != 0x16 || buf[1] != 0x03 || buf[2] > 0x04 || buf[5] != 0x01 {
        return false;
    }
    let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    5 + rec_len <= buf.len()
}

/// 建立经 Mirage 隧道的出站流 (domain 或裸 IP)。
/// 建立经 Mirage 隧道的出站流 (domain 或裸 IP)，支持策略指定出口节点/地区优选组。
/// 返回 `(隧道, 实际使用的 WarmPool, 策略出口标签)`，供上层绑定 active_fd_guard 与监控展示。
async fn connect_tunnel(
    stack: &TunStack,
    dst: (std::net::IpAddr, u16),
    direct_domain: Option<String>,
    target_node: Option<&str>,
) -> anyhow::Result<(
    Tunnel,
    std::sync::Arc<crate::proxy::pool::WarmPool>,
    Option<String>,
)> {
    let target = if let Some(domain) = direct_domain {
        Address::Domain(domain, dst.1)
    } else {
        Address::Socket(std::net::SocketAddr::new(dst.0, dst.1))
    };

    // 按策略目标取 Mirage pool (未指定/回落则走默认主池; 指定单节点或 group:<名> 走懒加载轻量副池)。
    let (pool, exit_label) = stack
        .engine()
        .resolve_outbound_pool(target_node)
        .ok_or_else(|| anyhow::anyhow!("默认出站不存在或不是 Mirage"))?;

    let hp = target.host_port();
    let tb = hp.as_bytes();
    let mut hdr = Vec::with_capacity(2 + tb.len());
    hdr.extend_from_slice(&(tb.len() as u16).to_be_bytes());
    hdr.extend_from_slice(tb);

    // 0-RTT 首包/目标头重试机制：
    // 若从 WarmPool 取得的空闲隧道因蜂窝移动 CGNAT 超时已半死，
    // 在首次写入目标头时可能触发 EPIPE/ECONNRESET 或写失败。
    // 自动丢弃该坏死隧道并从连接池获取新鲜隧道重试（最多重试 2 次）。
    let mut last_err = None;
    for attempt in 0..2 {
        let mut tunnel = match pool.get().await {
            Ok(t) => t,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        match tunnel.writer.send_data(&hdr).await {
            Ok(()) => return Ok((tunnel, pool, exit_label)),
            Err(e) => {
                warn!("[TUN-TCP] 隧道发送目标头失败 (attempt={attempt}): {e}, 自动重试新鲜隧道");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("获取隧道失败")))
}

/// TCP relay 任务入口: 等 Established → 解析目标 → 建隧道 → 双向转发。
pub async fn relay_tcp(stack: Arc<TunStack>, handle: SocketHandle) {
    TCP_ACTIVE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _guard = TcpActiveGuard;
    let mut stream = match TunTcpStream::from_catcher(stack.clone(), handle).await {
        Ok(s) => s,
        Err(e) => {
            debug!("[TUN-TCP] 建连失败: {e}");
            return; // stream drop → socket 清理
        }
    };
    let Some(dst) = stream.destination() else {
        warn!("[TUN-TCP] 无法取目标地址, 丢弃连接");
        return;
    };
    let src = stream.source();
    debug!("[TUN-TCP] 新连接 → {}", format!("{}:{}", dst.0, dst.1));

    // 分流: fake-IP 反查域名 / 裸 IP 智能嗅探 (TLS SNI / HTTP Host)
    let mut direct_domain = stack.engine().fake_ip_reverse(&dst.0);
    let mut initial_payload: Vec<u8> = Vec::new();

    // 性能快速通道: 若该 IP 已经为国内 IP 或私有局域网 IP，无需消耗 CPU/网络嗅探，直接跳过快速直连
    let should_sniff = direct_domain.is_none()
        && !crate::direct::is_cn_ip(dst.0)
        && !crate::direct::is_private_ip(dst.0);

    if should_sniff {
        let mut sniff_buf = [0u8; 2048];
        // 将超时从 150ms 压缩至 40ms (移动端 smoltcp 缓冲区读取为 0ms，非 HTTP/TLS 最多等待 40ms 放行)
        if let Ok(Ok(n)) = tokio::time::timeout(
            std::time::Duration::from_millis(40),
            stream.read(&mut sniff_buf),
        )
        .await
        {
            if n > 0 {
                let sniffed = crate::tun::sniffer::Sniffer::sniff_tcp(&sniff_buf[..n]);
                if let Some(h) = sniffed.host {
                    debug!(
                        "[TUN-TCP] 智能嗅探提取域名 ({:?}): {} (目标: {}:{})",
                        sniffed.protocol, h, dst.0, dst.1
                    );
                    direct_domain = Some(h);
                }
                initial_payload.extend_from_slice(&sniff_buf[..n]);
            }
        }
    }

    let (action, source, matched_rule, target_node) = crate::direct::route_decision_full(
        direct_domain.as_deref(),
        Some(dst.0),
        Some(dst.1),
        Some("tcp"),
    );

    if action == crate::direct::RuleAction::Block {
        let target_name = direct_domain
            .as_deref()
            .map(|d| d.to_string())
            .unwrap_or_else(|| dst.0.to_string());
        let (cid, _, _, _) = crate::monitor::record_conn_start_with_app(
            "TCP",
            &format!("{}:{}", target_name, dst.1),
            &dst.0.to_string(),
            &matched_rule,
            "BLOCK",
            None,
        );
        if let Some(s) = src {
            let s_ip = s.0;
            let s_port = s.1;
            let d_ip = dst.0;
            let d_port = dst.1;
            tokio::task::spawn_blocking(move || {
                if let Some(pkg) =
                    crate::attribution::resolve_package(6, s_ip, s_port, d_ip, d_port)
                {
                    crate::monitor::update_conn_app(cid, pkg);
                }
            });
        }
        crate::monitor::record_conn_close(cid, 0, 0, "Blocked");
        stream.close();
        debug!("[TUN-TCP] 规则拦截: 阻断连接 → {}:{}", target_name, dst.1);
        return;
    }

    if action == crate::direct::RuleAction::Direct {
        relay_direct(
            stack.clone(),
            stream,
            dst,
            direct_domain.clone(),
            initial_payload,
            matched_rule,
            source,
            src,
        )
        .await;
        return;
    }

    relay_proxy(
        stack,
        stream,
        dst,
        direct_domain,
        initial_payload,
        matched_rule,
        target_node,
        src,
    )
    .await;
}

/// 代理路径: smoltcp socket ⇄ Mirage 加密隧道
#[allow(clippy::too_many_arguments)]
async fn relay_proxy(
    stack: Arc<TunStack>,
    mut stream: TunTcpStream,
    dst: (std::net::IpAddr, u16),
    direct_domain: Option<String>,
    initial_payload: Vec<u8>,
    matched_rule: String,
    target_node: Option<String>,
    src: Option<(std::net::IpAddr, u16)>,
) {
    let connect_start = std::time::Instant::now();
    let (tunnel, mut active_pool, exit_label) =
        match connect_tunnel(&stack, dst, direct_domain.clone(), target_node.as_deref()).await {
            Ok(res) => res,
            Err(e) => {
                debug!("[TUN-TCP] 隧道建立失败 ({}:{}): {e}", dst.0, dst.1);
                return;
            }
        };
    let connect_ms = connect_start.elapsed().as_millis() as u32;

    let target_name = if let Some(dom) = &direct_domain {
        format!("{}:{}", dom, dst.1)
    } else {
        format!("{}:{}", dst.0, dst.1)
    };
    let resolved_ip_display = if crate::direct::is_fake_ip(dst.0) {
        "远程代理解析 (Fake-IP)".to_string()
    } else {
        dst.0.to_string()
    };
    let action_display = match &exit_label {
        Some(lbl) => format!("PROXY ({lbl})"),
        None => "PROXY".to_string(),
    };
    let (cid, conn_up, conn_down, conn_abort) = crate::monitor::record_conn_start_with_app(
        "TCP",
        &target_name,
        &resolved_ip_display,
        &matched_rule,
        &action_display,
        None,
    );
    // 后台溯源解析出的 IM/推送应用身份: 用于把双向空闲超时抬升到至少 900s,
    // 防止微信等长连接被过早掉断。
    let is_im_app = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(s) = src {
        let s_ip = s.0;
        let s_port = s.1;
        let d_ip = dst.0;
        let d_port = dst.1;
        let is_im_app_attr = is_im_app.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(pkg) = crate::attribution::resolve_package(6, s_ip, s_port, d_ip, d_port) {
                if crate::attribution::is_im_or_push_package(&pkg) {
                    is_im_app_attr.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                crate::monitor::update_conn_app(cid, pkg);
            }
        });
    }
    crate::monitor::record_conn_timings(cid, 0, connect_ms, 0, 0);

    // 预读首包（若嗅探阶段未预读，且客户端已推流，用 60ms 快速预读，用于 0-RTT 首包写入和故障重试；数据到达即返，无额外开销）
    let mut initial_data = initial_payload;
    if initial_data.is_empty() {
        let mut buf = [0u8; 16384];
        if let Ok(Ok(n)) =
            tokio::time::timeout(std::time::Duration::from_millis(60), stream.read(&mut buf)).await
        {
            if n > 0 {
                initial_data.extend_from_slice(&buf[..n]);
            }
        }
    }

    // 拆成读写半程: upload (app→tunnel) / download (tunnel→app)
    let mut active_fd = tunnel.get_raw_fd();
    let (mut tun_reader, mut tun_writer) = (tunnel.reader, tunnel.writer);

    // 发送首包数据：若发送失败，说明从池中取到的隧道可能由于运营商 CGNAT 静默超时已半死，
    // 此时立即重连一条新鲜隧道重试发送，完全对上层应用透明
    if !initial_data.is_empty() {
        if tun_writer.send_data(&initial_data).await.is_err() {
            warn!("[TUN-TCP] 首次推入 initial_data 失败，首选隧道已断开，尝试使用新隧道重试...");
            match connect_tunnel(&stack, dst, direct_domain.clone(), target_node.as_deref()).await {
                Ok((mut retry_tunnel, retry_pool, _)) => {
                    if let Err(e) = retry_tunnel.writer.send_data(&initial_data).await {
                        warn!("[TUN-TCP] 重试隧道发送 initial_data 再次失败: {e}");
                        crate::monitor::record_conn_close(cid, 0, 0, "Initial Write Failed");
                        return;
                    }
                    active_fd = retry_tunnel.get_raw_fd();
                    active_pool = retry_pool;
                    tun_reader = retry_tunnel.reader;
                    tun_writer = retry_tunnel.writer;
                }
                Err(e) => {
                    warn!("[TUN-TCP] 重建隧道失败: {e}");
                    crate::monitor::record_conn_close(cid, 0, 0, "Initial Write Failed");
                    return;
                }
            }
        }
        conn_up.fetch_add(
            initial_data.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    // [C3] TLS ClientHello 透明故障转移: 首包为完整收齐的 TLS ClientHello
    // (幂等握手) 且客户端尚未收到任何下行字节前, 若首条上游响应遇 IO 错误 /
    // EOF / 静默超时 (前两次尝试以 8s 截断, 末次不截断), 且绝不是 close_notify
    // 正常关闭 → 自动释放坏死半开隧道, 经 connect_tunnel 取新鲜隧道重放
    // initial_payload (最多额外重放 2 次), 浏览器/App 完全无感知。
    // 非 TLS 明文流 / 未收齐 ClientHello / close_notify / 服务端目标不可达
    // (隧道本身健康) 绝不重放; 重放不重复计入 conn_up。
    let mut tls_first_resp: Option<Vec<u8>> = None;
    if is_complete_tls_client_hello(&initial_data) {
        for attempt in 1..MAX_TLS_REPLAY_ATTEMPTS {
            match tokio::time::timeout(TLS_FIRST_RESP_TIMEOUT, tun_reader.recv_data()).await {
                Ok(Ok(data)) => {
                    // 首响应到达: 隧道健康, 交由常规双向转发 (首响应字节先写回客户端)。
                    tls_first_resp = Some(data);
                    break;
                }
                Ok(Err(e)) => {
                    // close_notify = 对端正常关闭; 0x18 目标不可达 = 隧道健康、
                    // 服务端路由问题 —— 两者绝不重放; 其余 IO 错误/EOF/解密失败
                    // 视为半开隧道坏死, 落到下方重放。
                    if crate::crypto::aead::is_close_notify(&e)
                        || crate::crypto::aead::target_unreachable_reason(&e).is_some()
                    {
                        break;
                    }
                    warn!(
                        "[TUN-TCP] TLS ClientHello failover: attempt {attempt} 首响应失败 ({e}), 换新隧道重放"
                    );
                }
                Err(_) => {
                    warn!(
                        "[TUN-TCP] TLS ClientHello failover: attempt {attempt} 首响应静默超过 {:?}, 换新隧道重放",
                        TLS_FIRST_RESP_TIMEOUT
                    );
                }
            }
            // 释放坏死半开隧道 (旧 reader/writer 随赋值 drop 关闭 socket),
            // 取新鲜隧道重放首包 (connect_tunnel 已发目标头, 此处仅重放 ClientHello)。
            match connect_tunnel(&stack, dst, direct_domain.clone(), target_node.as_deref()).await {
                Ok((mut fresh_tunnel, fresh_pool, _)) => {
                    if let Err(e) = fresh_tunnel.writer.send_data(&initial_data).await {
                        warn!("[TUN-TCP] TLS failover 新鲜隧道重放失败: {e}");
                        crate::monitor::record_conn_close(cid, 0, 0, "TLS Replay Failed");
                        return;
                    }
                    active_fd = fresh_tunnel.get_raw_fd();
                    active_pool = fresh_pool;
                    tun_reader = fresh_tunnel.reader;
                    tun_writer = fresh_tunnel.writer;
                }
                Err(e) => {
                    warn!("[TUN-TCP] TLS failover 获取新鲜隧道失败: {e}");
                    crate::monitor::record_conn_close(cid, 0, 0, "TLS Failover Failed");
                    return;
                }
            }
        }
        // 末次尝试 (或重放用尽): 不再单独等首响应 (不截断慢源站),
        // 直接交常规双向转发, 由其自适应空闲超时兜底。
    }

    // 有裸 fd (物理 TCP 隧道) 时上行读错误意味着连接被异常截断, 直接 shutdown 传输写方向
    // (FIN) 告知对端截断; 无裸 fd (嵌套隧道) 无法 fd 级 shutdown, 仍走 close_notify。
    let has_physical_fd = active_fd.is_some();

    let _active_guard = active_fd.map(|fd| active_pool.active_fd_guard(fd));

    let local_abort = stream.abort_handle();
    // into_split: 读/写半程共享 Arc<TunTcpInner>, 无额外锁且不互斥
    // (取代 tokio::io::split 的同连接读写互斥)。
    let (mut local_rd, mut local_wr) = stream.into_split();

    let start_time = std::time::Instant::now();
    let effective_ip = if crate::direct::is_fake_ip(dst.0) {
        None
    } else {
        Some(dst.0)
    };
    let dom_ref = direct_domain.as_deref();
    let dst_port = dst.1;
    let up_atomic = conn_up.clone();

    // 跨事务多请求复用判定与双向活跃时间戳 (HTTP/1.1 Keep-Alive / HTTP/2 多路复用)
    let request_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1));
    let server_has_downloaded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let last_active = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
        crate::tun::adaptive_idle::unix_now_secs(),
    ));

    let req_counter_up = request_count.clone();
    let srv_flag_up = server_has_downloaded.clone();
    let last_act_up = last_active.clone();
    let is_im_flag_up = is_im_app.clone();
    let upload = async move {
        let mut up_bytes: u64 = 0;
        let mut timed_out = false;
        let mut client_rst = false;
        let mut buf = [0u8; 65536];
        let mut timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
            effective_ip,
            dst_port,
            dom_ref,
            false,
            None,
        );
        loop {
            match tokio::time::timeout(timeout_dur, local_rd.read(&mut buf)).await {
                Ok(Ok(0)) => {
                    let _ = tun_writer.send_close_notify().await;
                    break;
                }
                Ok(Ok(n)) => {
                    if tun_writer.send_data(&buf[..n]).await.is_err() {
                        break;
                    }
                    if up_bytes == 0 {
                        timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
                            effective_ip,
                            dst_port,
                            dom_ref,
                            true,
                            None,
                        );
                        timeout_dur = effective_idle_timeout(
                            timeout_dur,
                            is_im_flag_up.load(std::sync::atomic::Ordering::Relaxed),
                        );
                    }
                    up_bytes += n as u64;
                    up_atomic.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                    last_act_up.store(
                        crate::tun::adaptive_idle::unix_now_secs(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    // [A1] 实际写入隧道数据: 刷新连接最后活跃时间戳 (看门狗活跃连接统计用)。
                    crate::monitor::mark_conn_active(cid);
                    // 若在接收服务端响应后，客户端再次发起上行写入，计入一次新的请求复用 (Request Cycle)
                    if srv_flag_up.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        req_counter_up.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                Ok(Err(e)) => {
                    // [TUN-09] 客户端 RST 异常重置: 不向隧道发 close_notify/FIN,
                    // 标记异常后由循环外快速 abort 关闭, 不再白等 30s 排空。
                    if e.kind() == io::ErrorKind::ConnectionReset {
                        client_rst = true;
                        break;
                    }
                    // 异常截断: 有物理 fd 时直接关传输写方向 (FIN) 让对端判截断,
                    // 而非伪造正常结束 (close_notify 语义是"完整收尾")。
                    if has_physical_fd {
                        let _ = tun_writer.shutdown_transport().await;
                    } else {
                        let _ = tun_writer.send_close_notify().await;
                    }
                    break;
                }
                Err(_) => {
                    timeout_dur = effective_idle_timeout(
                        timeout_dur,
                        is_im_flag_up.load(std::sync::atomic::Ordering::Relaxed),
                    );
                    let now = crate::tun::adaptive_idle::unix_now_secs();
                    let last = last_act_up.load(std::sync::atomic::Ordering::Relaxed);
                    if now.saturating_sub(last) < timeout_dur.as_secs() {
                        // 下行仍在活跃推流，上行继续等待，不中断连接
                        continue;
                    }
                    debug!(
                        "[TUN-TCP] 全双工空闲超时 ({}s), 优雅关闭",
                        timeout_dur.as_secs()
                    );
                    let _ = tun_writer.send_close_notify().await;
                    timed_out = true;
                    break;
                }
            }
        }
        (up_bytes, timed_out, client_rst)
    };

    let down_atomic = conn_down.clone();
    let srv_flag_down = server_has_downloaded.clone();
    let last_act_down = last_active.clone();
    let local_abort_down = local_abort.clone();
    let is_im_flag_down = is_im_app.clone();
    let download = async move {
        let mut down_bytes: u64 = 0;
        let mut timed_out = false;
        let mut aborted = false;
        let mut timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
            effective_ip,
            dst_port,
            dom_ref,
            false,
            None,
        );
        // [C3] 故障转移探测阶段预取的首响应字节: 先写回客户端再进入常规转发
        // (计入下行流量、触发 TTFB 统计与连接活跃标记; 写失败由后续
        // recv_data_to 的同一写半程错误路径兜底 abort)。
        if let Some(resp) = tls_first_resp {
            if !resp.is_empty() {
                let ttfb_ms = start_time.elapsed().as_millis() as u32;
                crate::monitor::record_conn_timings(cid, 0, connect_ms, 0, ttfb_ms);
                let _ = local_wr.write_all(&resp).await;
                down_bytes += resp.len() as u64;
                down_atomic.fetch_add(resp.len() as u64, std::sync::atomic::Ordering::Relaxed);
                last_act_down.store(
                    crate::tun::adaptive_idle::unix_now_secs(),
                    std::sync::atomic::Ordering::Relaxed,
                );
                crate::monitor::mark_conn_active(cid);
                srv_flag_down.store(true, std::sync::atomic::Ordering::Relaxed);
                // 首响应已到达 → 与循环内 down_bytes==0 分支同口径切换到
                // 活跃传输空闲超时 (否则 down_bytes 已非 0, 该切换会被跳过)。
                timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
                    effective_ip,
                    dst_port,
                    dom_ref,
                    true,
                    None,
                );
                timeout_dur = effective_idle_timeout(
                    timeout_dur,
                    is_im_flag_down.load(std::sync::atomic::Ordering::Relaxed),
                );
            }
        }
        loop {
            match tokio::time::timeout(timeout_dur, tun_reader.recv_data_to(&mut local_wr)).await {
                Ok(Ok(Some(n))) => {
                    if down_bytes == 0 {
                        let ttfb_ms = start_time.elapsed().as_millis() as u32;
                        crate::monitor::record_conn_timings(cid, 0, connect_ms, 0, ttfb_ms);
                        timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
                            effective_ip,
                            dst_port,
                            dom_ref,
                            true,
                            None,
                        );
                        timeout_dur = effective_idle_timeout(
                            timeout_dur,
                            is_im_flag_down.load(std::sync::atomic::Ordering::Relaxed),
                        );
                    }
                    down_bytes += n as u64;
                    down_atomic.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                    last_act_down.store(
                        crate::tun::adaptive_idle::unix_now_secs(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    // [A1] 实际从隧道收到数据并写回客户端: 刷新连接最后活跃时间戳。
                    crate::monitor::mark_conn_active(cid);
                    srv_flag_down.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(Ok(None)) => break, // 对端正常 close_notify
                Ok(Err(e)) => {
                    // 含 0x18 PeerTargetUnreachable / 裸 EOF-RST / 解密失败: 一律视为异常截断,
                    // 循环外改走 abort() 回 RST 快速失败 (不再优雅 shutdown 补 FIN)。
                    if let Some(reason) = crate::crypto::aead::target_unreachable_reason(&e) {
                        debug!(
                            "[TUN-TCP] 服务端报告目标不可达 {}:{} (reason={:#04x}), 回送 RST 快速失败",
                            dst.0, dst.1, reason
                        );
                    }
                    aborted = true;
                    break;
                }
                Err(_) => {
                    timeout_dur = effective_idle_timeout(
                        timeout_dur,
                        is_im_flag_down.load(std::sync::atomic::Ordering::Relaxed),
                    );
                    let now = crate::tun::adaptive_idle::unix_now_secs();
                    let last = last_act_down.load(std::sync::atomic::Ordering::Relaxed);
                    if now.saturating_sub(last) < timeout_dur.as_secs() {
                        // 上行近期有活跃传输，下行继续等待
                        continue;
                    }
                    debug!(
                        "[TUN-TCP] 全双工空闲超时 ({}s), 优雅关闭",
                        timeout_dur.as_secs()
                    );
                    timed_out = true;
                    break;
                }
            }
        }
        if aborted {
            // 异常截断: abort() 向客户端回 RST; 此时不得再 shutdown() 补发 FIN
            // (RST 之后再 FIN 会被对端判为残留/乱序)。
            local_abort_down.abort();
        } else {
            let _ = local_wr.shutdown().await;
        }
        (down_bytes, timed_out, aborted)
    };

    tokio::pin!(upload);
    tokio::pin!(download);
    let mut up = 0u64;
    let mut down = 0u64;
    let close_reason;

    tokio::select! {
        _ = conn_abort.notified() => {
            tracing::info!("[TUN-TCP] 连接 #{} 被主动切断 (DELETE /connections/{})", cid, cid);
            local_abort.abort();
            close_reason = crate::tun::adaptive_idle::CloseReason::ClientClosed;
        }
        (u, u_timeout, u_client_rst) = &mut upload => {
            up = u;
            if u_client_rst {
                // [TUN-09] 客户端 RST 异常重置: abort() 回 RST 快速关闭,
                // 不向远端发正常 FIN, 也不再白等 30s 排空下行。
                local_abort.abort();
                close_reason = crate::tun::adaptive_idle::CloseReason::Error;
            } else if u_timeout {
                // 双向共享 last_active 已达空闲超时: 不再排空续命, 直接结束释放连接,
                // 避免 IdleTimeout 误排空造成 smoltcp socket 僵尸堆积。
                close_reason = crate::tun::adaptive_idle::CloseReason::IdleTimeout;
            } else {
                close_reason = crate::tun::adaptive_idle::CloseReason::ClientClosed;
                // 客户端先 FIN: 服务端可能仍在慢响应下载, 按 30s 无进展上限排空下行。
                if let Some((d, _, _)) =
                    drain_while_progressing(&mut download, &conn_down, HALF_CLOSE_DRAIN_IDLE).await
                {
                    down = d;
                }
            }
        }
        (d, d_timeout, d_aborted) = &mut download => {
            down = d;
            if d_timeout {
                close_reason = crate::tun::adaptive_idle::CloseReason::IdleTimeout;
            } else {
                close_reason = crate::tun::adaptive_idle::CloseReason::ServerClosed;
            }
            // 空闲超时或异常截断 (已回送 RST): 不再排空, 直接结束;
            // 仅服务端正常 close_notify 时, 按 3s 短上限排空剩余上行请求。
            if !d_aborted && !d_timeout {
                if let Some((u, _, _)) = drain_while_progressing(
                    &mut upload,
                    &conn_up,
                    SERVER_CLOSED_UPLOAD_DRAIN_IDLE,
                )
                .await
                {
                    up = u;
                }
            }
        }
    }
    let final_up = conn_up.load(std::sync::atomic::Ordering::Relaxed).max(up);
    let final_down = conn_down
        .load(std::sync::atomic::Ordering::Relaxed)
        .max(down);
    let duration_ms = start_time.elapsed().as_millis() as u64;
    crate::monitor::record_conn_close_with_duration(
        cid,
        final_up,
        final_down,
        &format!("{:?}", close_reason),
        duration_ms,
    );
    let req_total = request_count.load(std::sync::atomic::Ordering::Relaxed);
    // 复用或大流量长连接 (避免单请求大文件下载被误判为一次性短探测触发 zombie decay)
    let is_reused =
        req_total >= 2 || final_down >= 512 * 1024 || (final_up + final_down) >= 1024 * 1024;
    crate::tun::adaptive_idle::record_conn_metrics(
        direct_domain.as_deref(),
        final_up,
        final_down,
        duration_ms,
        close_reason,
        is_reused,
    );
    debug!(
        "[TUN-TCP] {}:{} 关闭 (↑{} ↓{}, 耗时{}ms, 原因:{:?}, 请求数:{}, 复用:{})",
        dst.0,
        dst.1,
        crate::tun::udp::human_bytes(final_up),
        crate::tun::udp::human_bytes(final_down),
        duration_ms,
        close_reason,
        req_total,
        is_reused
    );
}

/// Fake-IP 直连目标 IP 解析裁决结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectTarget {
    Ip(std::net::IpAddr),
    RouterIp(std::net::IpAddr),
    /// 允许降级走隧道代理 (公网域名，外发无泄密风险)
    FallbackProxy,
    /// 绝不可外发: 局域网域名解析失败，若转代理会把内网主机名泄露给远端并且必定连不通
    Drop,
}

/// 直连目标 IP 的来源分类 (方案 D 双重置信校验用, SSRF 防线):
/// 区分「显式局域网/路由器域名解析」与「普通域名上游 DNS 解析」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirectTargetKind {
    /// 显式局域网/路由器域名解析 (RouterIp / 系统解析器的私有地址): 允许私有 IP 直连
    Lan,
    /// 普通域名上游解析 (Ip): Rule 模式必须为可信中国大陆公网 IP;
    /// 全局直连模式放行任意合法公网 IP (仍严禁私有/回环/Fake-IP)
    Public,
}

/// 方案 D (双重置信校验 + Fake-IP SSRF 防线) 纯裁决: 直连目标 IP 是否允许
/// 建立 protect() 直连 socket。
///
/// - 裸 IP 目标 (非 Fake-IP): 保持既有直连语义 (私有局域网/国内 IP, 以及
///   全局直连模式下用户显式授权直连的裸 IP)。
/// - Fake-IP 域名连接: 仅显式局域网/路由器域名解析 ([`DirectTargetKind::Lan`]
///   来源) 允许私有 IP 直连; 普通上游解析 ([`DirectTargetKind::Public`]) 在
///   Rule 模式下必须为可信中国大陆公网 IP (is_cn_ip), 否则立即回退隧道代理;
///   全局直连模式 (DecisionSource::GlobalMode) 放行任意合法公网 IP, 但仍
///   严禁私有/回环/Fake-IP —— 绝不以 protect() socket 直连本机或内网。
pub(crate) fn plan_d_allows_direct(
    is_fake: bool,
    kind: DirectTargetKind,
    target_ip: std::net::IpAddr,
    source: crate::direct::DecisionSource,
) -> bool {
    if !is_fake {
        return true;
    }
    match kind {
        DirectTargetKind::Lan => crate::direct::is_private_ip(target_ip),
        DirectTargetKind::Public => {
            if source == crate::direct::DecisionSource::GlobalMode {
                // 全局直连模式: 放行任意合法公网 IP, 但仍严禁私有/回环/Fake-IP
                // (SSRF 防线: 绝不以 protect() socket 直连本机或内网)。
                !crate::direct::is_private_ip(target_ip) && !crate::direct::is_fake_ip(target_ip)
            } else {
                crate::direct::is_cn_ip(target_ip)
            }
        }
    }
}

/// 局域网域名解析等待上限 (系统 getaddrinfo 为阻塞调用，避免拖死连接建立)
const LAN_RESOLVE_TIMEOUT_MS: u64 = 800;

/// 判定是否允许为该域名向国内上游公共 DNS 发起真实解析。
///
/// 纯函数，无 I/O: `resolve_direct_target` 与单元测试共用同一份判定，
/// 确保「显式 Rule 直连不得因缺少端口/协议参数被误降级」(N1) 这类回归可被测试捕获。
pub(crate) fn may_query_upstream(dom: &str, source: crate::direct::DecisionSource) -> bool {
    // 局域网域名: 任何来源都严禁向国内 DNS 查询 (防内网主机名外泄至公共 DNS)
    if crate::direct::is_lan_or_router_domain(dom) {
        return false;
    }
    // 全局直连模式: 用户显式授权全部流量直连, 已知境外域名同样必须解析
    // 真实 IP (否则直连目标无解, 数据面只能静默回退代理)。
    if source == crate::direct::DecisionSource::GlobalMode {
        return true;
    }
    // 已知境外域名: 其余来源一律严禁向国内 DNS 查询 (防 GFW 投毒 + 防泄露)
    if crate::direct::is_known_non_cn_domain(dom) {
        return false;
    }
    // 用户显式书写的 Direct 规则可能带端口/协议等复合条件，此处只有域名，
    // 无法复现原始裁决，因此直接信任上游传下来的 DecisionSource::Rule。
    source == crate::direct::DecisionSource::Rule || crate::direct::should_resolve_upstream(dom)
}

/// 统一裁决 Fake-IP 直连域名应访问的真实目标 IP 或降级策略 (带来源分类,
/// 供方案 D 双重置信校验使用)。
pub(crate) async fn resolve_direct_target_kind(
    dom: &str,
    source: crate::direct::DecisionSource,
) -> (DirectTarget, DirectTargetKind) {
    // 1. 本地已学习的直连缓存 (高优先级快速通道; direct_dns_lookup 仅返回
    //    is_direct==true 的可信条目, 即国内公网 IP)
    if let Some(real_ip) = crate::tun::dns::direct_dns_lookup(dom) {
        return (DirectTarget::Ip(real_ip), DirectTargetKind::Public);
    }

    // 2. 局域网 / 路由器管理域名: 绝对守卫，此分支只能落到本地地址，永不外发
    if crate::direct::is_lan_or_router_domain(dom) {
        if let Some(router_ip) = crate::direct::default_router_ip_for_domain(dom) {
            return (DirectTarget::RouterIp(router_ip), DirectTargetKind::Lan);
        }
        // .local / .lan / .home.arpa / .corp 等无固定网关映射的内网主机名:
        // 交给系统解析器 (DHCP 下发的本地 DNS / mDNS)，绝不查国内公共 DNS。
        let d = dom.to_string();
        let resolved = tokio::time::timeout(
            std::time::Duration::from_millis(LAN_RESOLVE_TIMEOUT_MS),
            tokio::task::spawn_blocking(move || crate::direct::resolve_direct_domain(&d)),
        )
        .await;
        if let Ok(Ok(Some(ip))) = resolved {
            // 只接受私有地址。系统解析器在 VPN 生效时可能把查询绕回本模块的
            // Fake-IP 应答，is_private_ip 对 Fake-IP 返回 false，可直接拦掉这种自环。
            if crate::direct::is_private_ip(ip) {
                return (DirectTarget::Ip(ip), DirectTargetKind::Lan);
            }
            debug!(
                "[TUN-TCP/direct] 局域网域名 [{}] 解析出非私有地址 {}，判定为自环或污染，丢弃",
                dom, ip
            );
        }
        return (DirectTarget::Drop, DirectTargetKind::Lan);
    }

    // 3. 全局直连模式 (mode 2): 用户显式授权全部流量直连, 经上游解析任意合法
    //    公网 IP (境外域名同样放行); 解析失败/超时返回 Drop 直接丢弃连接,
    //    绝不返回 FallbackProxy 静默回退代理 (否则违背「全局直连」语义)。
    if source == crate::direct::DecisionSource::GlobalMode {
        if let Some(real_v4) = crate::tun::dns::resolve_upstream_any_public(dom).await {
            return (
                DirectTarget::Ip(std::net::IpAddr::V4(real_v4)),
                DirectTargetKind::Public,
            );
        }
        debug!(
            "[TUN-TCP/direct] 全局直连域名 [{}] 真实解析失败或超时, 丢弃连接 (禁止回退代理)",
            dom
        );
        return (DirectTarget::Drop, DirectTargetKind::Public);
    }

    // 4. 兜底 Default 来源: 未命中显式规则且未被本地可信白名单收录，防泄露降级代理
    if source == crate::direct::DecisionSource::Default {
        return (DirectTarget::FallbackProxy, DirectTargetKind::Public);
    }

    // 5. 允许向上游国内 DNS 查询。走到这里的来源只可能是
    //    Rule (用户显式直连) / CnDomain / DynamicLearned。
    if may_query_upstream(dom, source) {
        if let Some(real_v4) = crate::tun::dns::resolve_upstream(dom).await {
            return (
                DirectTarget::Ip(std::net::IpAddr::V4(real_v4)),
                DirectTargetKind::Public,
            );
        }
    }

    // 6. 真实解析超时、无有效结果或被安全门控拦截，平滑回退代理
    (DirectTarget::FallbackProxy, DirectTargetKind::Public)
}

/// 统一裁决 Fake-IP 直连域名应访问的真实目标 IP 或降级策略
pub async fn resolve_direct_target(
    dom: &str,
    source: crate::direct::DecisionSource,
) -> DirectTarget {
    resolve_direct_target_kind(dom, source).await.0
}

/// 直连 socket 重传硬上限 (毫秒): 发送队列非空时 Linux 内核会停止发送 Keepalive 探测,
/// 退回 `tcp_retries2` 指数退避重传 (最长可达 13–30 分钟)。没有该硬上限时,
/// 微信等直连 IM 在蜂窝 CGNAT 静默掉表或息屏后半开, 发消息会一直卡在「等待」。
/// 12s 硬上限保证未确认数据在一拍内速断, 应用层立即重连。
#[cfg(any(target_os = "linux", target_os = "android"))]
const DIRECT_TCP_USER_TIMEOUT_MS: libc::c_int = 12_000;

/// 给直连 TCP socket 设置 KeepAlive 与重传硬上限参数:
/// 15s 探测 / 5s 间隔 / 3 次重试 (击穿 30s CGNAT 静默掉表阈值) +
/// TCP_USER_TIMEOUT 12s (发送队列非空时未确认数据重传的硬上限)。
#[cfg(unix)]
fn apply_direct_tcp_timeouts(raw_fd: libc::c_int) {
    // SAFETY: raw_fd 是调用方持有的有效 socket fd, setsockopt 仅写入内核套接字选项。
    unsafe {
        let idle: libc::c_int = 15;
        libc::setsockopt(
            raw_fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPIDLE,
            &idle as *const _ as *const libc::c_void,
            std::mem::size_of_val(&idle) as libc::socklen_t,
        );
        let intvl: libc::c_int = 5;
        libc::setsockopt(
            raw_fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPINTVL,
            &intvl as *const _ as *const libc::c_void,
            std::mem::size_of_val(&intvl) as libc::socklen_t,
        );
        let cnt: libc::c_int = 3;
        libc::setsockopt(
            raw_fd,
            libc::IPPROTO_TCP,
            libc::TCP_KEEPCNT,
            &cnt as *const _ as *const libc::c_void,
            std::mem::size_of_val(&cnt) as libc::socklen_t,
        );
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let user_timeout: libc::c_int = DIRECT_TCP_USER_TIMEOUT_MS;
            libc::setsockopt(
                raw_fd,
                libc::IPPROTO_TCP,
                libc::TCP_USER_TIMEOUT,
                &user_timeout as *const _ as *const libc::c_void,
                std::mem::size_of_val(&user_timeout) as libc::socklen_t,
            );
        }
    }
}

/// 直连路径: smoltcp socket ⇄ 真实 TCP socket (protect 绕过 TUN，带自动回退代理)。
#[allow(clippy::too_many_arguments)]
async fn relay_direct(
    stack: Arc<TunStack>,
    stream: TunTcpStream,
    dst: (std::net::IpAddr, u16),
    direct_domain: Option<String>,
    initial_payload: Vec<u8>,
    matched_rule: String,
    source: crate::direct::DecisionSource,
    src: Option<(std::net::IpAddr, u16)>,
) {
    let engine = stack.engine();
    let is_fake = engine.is_fake_ip(&dst.0);

    // 如果目标是 Fake-IP，必须先解析出真实 IP (或局域网路由器 IP)；
    // 来源分类 (target_kind) 供方案 D 双重置信校验使用
    let (target_ip, target_kind, dns_ms) = if is_fake {
        if let Some(ref dom) = direct_domain {
            let dns_start = std::time::Instant::now();
            let (target, kind) = resolve_direct_target_kind(dom, source).await;
            match target {
                DirectTarget::Ip(real_ip) => {
                    (real_ip, kind, dns_start.elapsed().as_millis() as u32)
                }
                DirectTarget::RouterIp(router_ip) => {
                    debug!(
                        "[TUN-TCP/direct] 局域网管理域名 [{}] 使用默认网关 IP: {}",
                        dom, router_ip
                    );
                    (router_ip, kind, 0)
                }
                DirectTarget::FallbackProxy => {
                    if source == crate::direct::DecisionSource::Default {
                        warn!(
                            "[TUN-TCP/direct] 域名 [{}] 命中 Default Direct 规则，因属于未收录/非明确国内域名，触发防泄露降级策略转走隧道代理",
                            dom
                        );
                    } else {
                        debug!("[TUN-TCP/direct] 直连域名 [{}] 真实解析失败或超时，自动平滑回退走隧道代理", dom);
                    }
                    return relay_proxy(
                        stack,
                        stream,
                        dst,
                        direct_domain,
                        initial_payload,
                        matched_rule,
                        None,
                        src,
                    )
                    .await;
                }
                DirectTarget::Drop => {
                    // 局域网域名解析不出私有地址: 转代理会把内网主机名发给远端且必然连不通，
                    // 直接关闭连接让上层应用快速失败。
                    let (cid, _, _, _) = crate::monitor::record_conn_start_with_app(
                        "TCP",
                        &format!("{}:{}", dom, dst.1),
                        &dst.0.to_string(),
                        &matched_rule,
                        "DIRECT",
                        None,
                    );
                    if let Some(s) = src {
                        let s_ip = s.0;
                        let s_port = s.1;
                        let d_ip = dst.0;
                        let d_port = dst.1;
                        tokio::task::spawn_blocking(move || {
                            if let Some(pkg) =
                                crate::attribution::resolve_package(6, s_ip, s_port, d_ip, d_port)
                            {
                                crate::monitor::update_conn_app(cid, pkg);
                            }
                        });
                    }
                    crate::monitor::record_conn_close(cid, 0, 0, "LAN Domain Unresolved");
                    stream.close();
                    warn!("[TUN-TCP/direct] 局域网域名 [{}] 无法解析出私有地址，关闭连接 (禁止外发内网主机名)", dom);
                    return;
                }
            }
        } else {
            debug!(
                "[TUN-TCP/direct] 目标为 Fake-IP ({}) 但无对应域名映射，无法直连",
                dst.0
            );
            return;
        }
    } else {
        (dst.0, DirectTargetKind::Public, 0)
    };

    // 方案 D (双重置信校验 + Fake-IP SSRF 防线, 详见 plan_d_allows_direct):
    // Fake-IP 域名连接时, 仅显式局域网/路由器域名解析 (Lan 来源) 允许私有 IP 直连;
    // 普通上游解析 (Public 来源) 在 Rule 模式下必须为可信中国大陆公网 IP, 否则立即
    // 回退隧道代理; 全局直连模式放行任意合法公网 IP, 但仍严禁私有/回环/Fake-IP。
    // 哪怕未来出现任何公网 DNS 私有 IP 泄露, 也绝不会以 protect() socket 直连本机或内网。
    if !plan_d_allows_direct(is_fake, target_kind, target_ip, source) {
        if source == crate::direct::DecisionSource::GlobalMode {
            // 全局直连模式: 解析目标为私有/回环/Fake-IP 时绝不回退代理 (否则违背
            // 「全局直连」语义), 直接关闭连接让上层应用快速失败。
            let target_name = direct_domain
                .as_deref()
                .map(|d| format!("{}:{}", d, dst.1))
                .unwrap_or_else(|| format!("{}:{}", target_ip, dst.1));
            let (cid, _, _, _) = crate::monitor::record_conn_start_with_app(
                "TCP",
                &target_name,
                &target_ip.to_string(),
                &matched_rule,
                "DIRECT",
                None,
            );
            if let Some(s) = src {
                let s_ip = s.0;
                let s_port = s.1;
                let d_ip = dst.0;
                let d_port = dst.1;
                tokio::task::spawn_blocking(move || {
                    if let Some(pkg) =
                        crate::attribution::resolve_package(6, s_ip, s_port, d_ip, d_port)
                    {
                        crate::monitor::update_conn_app(cid, pkg);
                    }
                });
            }
            crate::monitor::record_conn_close(cid, 0, 0, "Global Direct Blocked Non-Public IP");
            stream.close();
            warn!(
                "[TUN-TCP/direct] 全局直连拦截非公网目标: 域名 [{:?}] 解析 IP ({}) 为私有/回环/Fake-IP, 关闭连接 (禁止回退代理)",
                direct_domain, target_ip
            );
            return;
        }
        debug!(
            "[TUN-TCP/direct] 方案D双重置信拦截: 域名 [{:?}] 本地解析 IP ({}) 不属于可信直连目标，自动切换走隧道代理",
            direct_domain, target_ip
        );
        return relay_proxy(
            stack,
            stream,
            dst,
            direct_domain,
            initial_payload,
            matched_rule,
            None,
            src,
        )
        .await;
    }

    let target_display = if let Some(ref dom) = direct_domain {
        format!("{}:{}", dom, dst.1)
    } else {
        format!("{}:{}", target_ip, dst.1)
    };

    let (cid, conn_up, conn_down, conn_abort) = crate::monitor::record_conn_start_with_app(
        "TCP",
        &target_display,
        &target_ip.to_string(),
        &matched_rule,
        "DIRECT",
        None,
    );
    // 后台溯源解析出的 IM/推送应用身份: 用于把双向空闲超时抬升到至少 900s,
    // 防止微信等长连接被过早掉断。
    let is_im_app = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(s) = src {
        let s_ip = s.0;
        let s_port = s.1;
        let d_ip = dst.0;
        let d_port = dst.1;
        let is_im_app_attr = is_im_app.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(pkg) = crate::attribution::resolve_package(6, s_ip, s_port, d_ip, d_port) {
                if crate::attribution::is_im_or_push_package(&pkg) {
                    is_im_app_attr.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                crate::monitor::update_conn_app(cid, pkg);
            }
        });
    }
    use std::os::unix::io::AsRawFd;
    let addr = std::net::SocketAddr::new(target_ip, dst.1);
    let sock = match addr {
        std::net::SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
        std::net::SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
    };
    let sock = match sock {
        Ok(s) => s,
        Err(e) => {
            crate::monitor::record_conn_close(cid, 0, 0, "Socket Creation Failed");
            debug!("[TUN-TCP/direct] 建 socket 失败: {e}");
            return;
        }
    };
    let raw_fd = sock.as_raw_fd();
    // 启用 TCP KeepAlive 并显式指定移动蜂窝网 NAT 活跃参数 (15s 探测, 5s 间隔, 3次重试, 击穿 30s CGNAT 阈值)
    // + TCP_USER_TIMEOUT 12s 重传硬上限 (详见 apply_direct_tcp_timeouts)
    let _ = sock.set_keepalive(true);
    #[cfg(unix)]
    {
        apply_direct_tcp_timeouts(raw_fd);
        // TCP MSS Clamping: 显式将出站 SYN 通告的 MSS 限制在安全阈值内，杜绝蜂窝网络 PMTU 黑洞 (如移动基站 1400/1432 MTU 下 3~4KB TLS 证书大包静默丢弃)
        // IPv4: 1360 (1400 MTU - 20 IP - 20 TCP), IPv6: 1340 (1400 MTU - 40 IPv6 - 20 TCP)
        let mss: libc::c_int = if addr.is_ipv4() { 1360 } else { 1340 };
        // SAFETY: raw_fd 是调用方持有的有效 socket fd, setsockopt 仅写入内核套接字选项。
        unsafe {
            libc::setsockopt(
                raw_fd,
                libc::IPPROTO_TCP,
                libc::TCP_MAXSEG,
                &mss as *const _ as *const libc::c_void,
                std::mem::size_of_val(&mss) as libc::socklen_t,
            );
        }
    }
    // protect: 直连 socket 也要绕过 TUN (否则 0.0.0.0/0→tun0 环路)
    crate::protect::protect(raw_fd);
    let is_strict_cn = direct_domain
        .as_ref()
        .map(|d| crate::direct::is_cn_domain_strict(d))
        .unwrap_or(false);
    let is_raw_cn_ip = direct_domain.is_none() && crate::direct::is_cn_ip(target_ip);
    let connect_start = std::time::Instant::now();

    // 针对国内裸 IPv6 直连 (如 Bilibili/淘宝等 App 的 HTTPDNS 并发 Happy Eyeballs):
    // 移动蜂窝网络环境下的 IPv6 路由常常处于劣势或黑洞。若国内 IPv6 直连死等 2500ms，会导致 Happy Eyeballs 整体大幅延误。
    // 将国内裸 IPv6 握手超时压缩至 800ms，超时即刻向客户端回送 RST，促使客户端应用层秒级回退至 IPv4 成功握手。
    let connect_timeout = if is_raw_cn_ip && target_ip.is_ipv6() {
        std::time::Duration::from_millis(800)
    } else {
        std::time::Duration::from_millis(2500)
    };

    let mut remote = match tokio::time::timeout(connect_timeout, sock.connect(addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            if is_raw_cn_ip || is_strict_cn || source == crate::direct::DecisionSource::GlobalMode {
                crate::monitor::record_conn_close(cid, 0, 0, "Direct Connect Failed");
                debug!("[TUN-TCP/direct] 直连目标 {addr} 失败: {e}");
                return;
            }
            crate::monitor::record_conn_close(cid, 0, 0, "Connect Failed (Fallback Proxy)");
            debug!("[TUN-TCP/direct] 直连 {addr} 失败: {e}，自动回退走隧道代理");
            return relay_proxy(
                stack,
                stream,
                dst,
                direct_domain,
                initial_payload,
                matched_rule,
                None,
                src,
            )
            .await;
        }
        Err(_) => {
            if is_raw_cn_ip || is_strict_cn || source == crate::direct::DecisionSource::GlobalMode {
                crate::monitor::record_conn_close(cid, 0, 0, "Direct Connect Timeout");
                debug!(
                    "[TUN-TCP/direct] 直连目标 {addr} 握手超时 ({:?})",
                    connect_timeout
                );
                return;
            }
            crate::monitor::record_conn_close(cid, 0, 0, "Connect Timeout (Fallback Proxy)");
            debug!("[TUN-TCP/direct] 直连 {addr} 超时，自动回退走隧道代理");
            return relay_proxy(
                stack,
                stream,
                dst,
                direct_domain,
                initial_payload,
                matched_rule,
                None,
                src,
            )
            .await;
        }
    };
    let connect_ms = connect_start.elapsed().as_millis() as u32;
    crate::monitor::record_conn_timings(cid, dns_ms, connect_ms, 0, 0);
    let _ = remote.set_nodelay(true);

    // 如果嗅探期间读取了首包，先写入真实 socket
    if !initial_payload.is_empty() {
        if remote.write_all(&initial_payload).await.is_err() {
            crate::monitor::record_conn_close(cid, 0, 0, "Write Initial Payload Failed");
            return;
        }
        conn_up.fetch_add(
            initial_payload.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        crate::monitor::add_up(initial_payload.len() as u64);
    }

    // 双向转发 (smoltcp 侧 TunTcpStream ↔ 真实 socket)
    let local_abort = stream.abort_handle();
    let (mut lr, mut lw) = stream.into_split();
    let (mut rr, mut rw) = remote.into_split();
    let start_time = std::time::Instant::now();
    let dom_ref = direct_domain.as_deref();
    let dst_port = dst.1;
    let up_atomic = conn_up.clone();

    // 跨事务多请求复用判定与双向活跃时间戳 (HTTP/1.1 Keep-Alive / HTTP/2 多路复用)
    let request_count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1));
    let server_has_downloaded = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let last_active = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
        crate::tun::adaptive_idle::unix_now_secs(),
    ));

    let req_counter_to = request_count.clone();
    let srv_flag_to = server_has_downloaded.clone();
    let last_act_to = last_active.clone();
    let is_im_flag_to = is_im_app.clone();
    let to_tunnel = async move {
        let mut up_bytes: u64 = 0;
        let mut timed_out = false;
        let mut aborted = false;
        let mut client_rst = false;
        let mut buf = [0u8; 65536];
        let mut timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
            Some(target_ip),
            dst_port,
            dom_ref,
            false,
            None,
        );
        loop {
            match tokio::time::timeout(timeout_dur, lr.read(&mut buf)).await {
                // 客户端 FIN (半关闭): 透传 shutdown 写半程, 让真实服务端读到完整结束。
                Ok(Ok(0)) => {
                    let _ = rw.shutdown().await;
                    break;
                }
                Ok(Ok(n)) => {
                    if rw.write_all(&buf[..n]).await.is_err() {
                        // 写真实 socket 失败 (RST / ETIMEDOUT / EPIPE 等): 异常断链,
                        // 交由循环外立即回 RST 速断, 不再等排空。
                        aborted = true;
                        break;
                    }
                    if up_bytes == 0 {
                        timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
                            Some(target_ip),
                            dst_port,
                            dom_ref,
                            true,
                            None,
                        );
                        timeout_dur = effective_idle_timeout(
                            timeout_dur,
                            is_im_flag_to.load(std::sync::atomic::Ordering::Relaxed),
                        );
                    }
                    up_bytes += n as u64;
                    up_atomic.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                    crate::monitor::add_up(n as u64);
                    last_act_to.store(
                        crate::tun::adaptive_idle::unix_now_secs(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    // 若在接收服务端响应后，客户端再次发起上行写入，计入一次新的请求复用 (Request Cycle)
                    if srv_flag_to.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        req_counter_to.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                Ok(Err(e)) => {
                    // [TUN-09] 客户端 RST 异常重置: 标记异常, 由循环外快速 abort 关闭
                    // (当前 lr.read 的 Err 来源均为 ConnectionReset, 其他种类保持原 break 语义)。
                    if e.kind() == io::ErrorKind::ConnectionReset {
                        client_rst = true;
                    }
                    break;
                }
                Err(_) => {
                    timeout_dur = effective_idle_timeout(
                        timeout_dur,
                        is_im_flag_to.load(std::sync::atomic::Ordering::Relaxed),
                    );
                    let now = crate::tun::adaptive_idle::unix_now_secs();
                    let last = last_act_to.load(std::sync::atomic::Ordering::Relaxed);
                    if now.saturating_sub(last) < timeout_dur.as_secs() {
                        continue;
                    }
                    timed_out = true;
                    break;
                }
            }
        }
        (up_bytes, timed_out, aborted, client_rst)
    };
    let down_atomic = conn_down.clone();
    let srv_flag_from = server_has_downloaded.clone();
    let last_act_from = last_active.clone();
    let is_im_flag_from = is_im_app.clone();
    let local_abort_from = local_abort.clone();
    let from_tunnel = async move {
        let mut down_bytes: u64 = 0;
        let mut timed_out = false;
        let mut aborted = false;
        let mut buf = [0u8; 65536];
        let mut timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
            Some(target_ip),
            dst_port,
            dom_ref,
            false,
            None,
        );
        loop {
            match tokio::time::timeout(timeout_dur, rr.read(&mut buf)).await {
                // 远端 FIN (半关闭): 透传 shutdown 写半程, 让客户端读到完整结束。
                Ok(Ok(0)) => {
                    let _ = lw.shutdown().await;
                    break;
                }
                Ok(Ok(n)) => {
                    // 远端 greedy 合批: 当前帧读完立刻 try_read 续取, 直到 buf 满或
                    // WouldBlock/0/Err, 多个小帧合并为一次 write_all, 减少 smoltcp 侧唤醒。
                    let mut total = n;
                    while total < buf.len() {
                        match rr.try_read(&mut buf[total..]) {
                            Ok(0) => break,
                            Ok(m) => total += m,
                            Err(_) => break, // WouldBlock 等: 暂无更多数据
                        }
                    }
                    if lw.write_all(&buf[..total]).await.is_err() {
                        break;
                    }
                    if down_bytes == 0 {
                        let ttfb_ms = start_time.elapsed().as_millis() as u32;
                        crate::monitor::record_conn_timings(cid, dns_ms, connect_ms, 0, ttfb_ms);
                        timeout_dur = crate::tun::adaptive_idle::compute_adaptive_timeout(
                            Some(target_ip),
                            dst_port,
                            dom_ref,
                            true,
                            None,
                        );
                        timeout_dur = effective_idle_timeout(
                            timeout_dur,
                            is_im_flag_from.load(std::sync::atomic::Ordering::Relaxed),
                        );
                    }
                    down_bytes += total as u64;
                    down_atomic.fetch_add(total as u64, std::sync::atomic::Ordering::Relaxed);
                    crate::monitor::add_down(total as u64);
                    last_act_from.store(
                        crate::tun::adaptive_idle::unix_now_secs(),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                    srv_flag_from.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(Err(_)) => {
                    // 读真实 socket 出错 (RST / ETIMEDOUT 等): 异常断链,
                    // 循环外立即回 RST 速断, 让应用层快速重连。
                    aborted = true;
                    break;
                }
                Err(_) => {
                    timeout_dur = effective_idle_timeout(
                        timeout_dur,
                        is_im_flag_from.load(std::sync::atomic::Ordering::Relaxed),
                    );
                    let now = crate::tun::adaptive_idle::unix_now_secs();
                    let last = last_act_from.load(std::sync::atomic::Ordering::Relaxed);
                    if now.saturating_sub(last) < timeout_dur.as_secs() {
                        continue;
                    }
                    timed_out = true;
                    break;
                }
            }
        }
        if aborted {
            // 异常断链: abort() 向客户端回 RST; 此时不得再优雅 shutdown() 补发 FIN
            // (RST 之后再 FIN 会被对端判为残留/乱序)。
            local_abort_from.abort();
        }
        (down_bytes, timed_out, aborted)
    };
    tokio::pin!(to_tunnel);
    tokio::pin!(from_tunnel);
    let mut up: u64 = 0;
    let mut down: u64 = 0;
    let close_reason;

    tokio::select! {
        _ = conn_abort.notified() => {
            tracing::info!("[TUN-TCP/direct] 直连 #{} 被主动切断", cid);
            local_abort.abort();
            close_reason = crate::tun::adaptive_idle::CloseReason::ClientClosed;
        }
        (u, u_timeout, u_aborted, u_client_rst) = &mut to_tunnel => {
            up = u;
            if u_aborted || u_client_rst {
                // 写真实 socket 失败 (RST / ETIMEDOUT / EPIPE 等) 或客户端 RST 异常重置
                // ([TUN-09]): 立即 abort() 回 RST 速断, 跳过 drain_while_progressing
                // (等已断的对端响应无意义, 也不再白等 30s 排空)。
                local_abort.abort();
                close_reason = crate::tun::adaptive_idle::CloseReason::Error;
            } else if u_timeout {
                // 双向共享 last_active 已达空闲超时: 不再排空续命, 直接结束释放连接。
                close_reason = crate::tun::adaptive_idle::CloseReason::IdleTimeout;
            } else {
                close_reason = crate::tun::adaptive_idle::CloseReason::ClientClosed;
                // 客户端先 FIN: 服务端可能仍在慢响应, 按 30s 无进展上限排空下行。
                if let Some((d, _, _)) =
                    drain_while_progressing(&mut from_tunnel, &conn_down, HALF_CLOSE_DRAIN_IDLE)
                        .await
                {
                    down = d;
                }
            }
        }
        (d, d_timeout, d_aborted) = &mut from_tunnel => {
            down = d;
            if d_aborted {
                // 异常断链: from_tunnel 内已经 local_abort_from.abort() 向客户端回 RST,
                // 跳过排空直接结束。
                close_reason = crate::tun::adaptive_idle::CloseReason::Error;
            } else if d_timeout {
                // 空闲超时: 不再排空续命, 直接结束。
                close_reason = crate::tun::adaptive_idle::CloseReason::IdleTimeout;
            } else {
                close_reason = crate::tun::adaptive_idle::CloseReason::ServerClosed;
                // 服务端正常关闭 (FIN): 按 3s 短上限排空剩余上行, 快收空闲连接。
                if let Some((u, _, _, _)) =
                    drain_while_progressing(&mut to_tunnel, &conn_up, SERVER_CLOSED_UPLOAD_DRAIN_IDLE)
                        .await
                {
                    up = u;
                }
            }
        }
    }
    let final_up = conn_up.load(std::sync::atomic::Ordering::Relaxed).max(up);
    let final_down = conn_down
        .load(std::sync::atomic::Ordering::Relaxed)
        .max(down);
    let duration_ms = start_time.elapsed().as_millis() as u64;
    crate::monitor::record_conn_close_with_duration(
        cid,
        final_up,
        final_down,
        &format!("{:?}", close_reason),
        duration_ms,
    );
    let req_total = request_count.load(std::sync::atomic::Ordering::Relaxed);
    let is_reused = req_total >= 2;
    crate::tun::adaptive_idle::record_conn_metrics(
        direct_domain.as_deref(),
        final_up,
        final_down,
        duration_ms,
        close_reason,
        is_reused,
    );
    debug!(
        "[TUN-TCP/direct] {}:{} 直连关闭 (↑{} ↓{}, 耗时{}ms, 原因:{:?}, 请求数:{}, 复用:{})",
        dst.0,
        dst.1,
        crate::tun::udp::human_bytes(final_up),
        crate::tun::udp::human_bytes(final_down),
        duration_ms,
        close_reason,
        req_total,
        is_reused
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[tokio::test]
    async fn test_resolve_direct_target_matrix() {
        let _guard = crate::direct::acquire_test_guard();
        crate::direct::set_outbound_mode(0);
        let _ = crate::direct::set_custom_rules(r#"{"rules": [], "default_action": "direct"}"#);
        crate::tun::dns::clear_direct_cache();

        // 1. 直连缓存命中 (最高优先级快速通道)
        let cached_domain = "cached.cn-service.org";
        let cached_ip = Ipv4Addr::new(114, 114, 114, 114);
        crate::tun::dns::insert_direct_cache(cached_domain.to_string(), cached_ip, true);
        let res =
            resolve_direct_target(cached_domain, crate::direct::DecisionSource::Default).await;
        assert_eq!(res, DirectTarget::Ip(IpAddr::V4(cached_ip)));

        // 2. 局域网主流路由器管理域名 (前置绝对守卫，直接返回网关 IP)
        let res_tp = resolve_direct_target("tplogin.cn", crate::direct::DecisionSource::Lan).await;
        assert_eq!(
            res_tp,
            DirectTarget::RouterIp(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)))
        );

        let res_mi = resolve_direct_target("miwifi.com", crate::direct::DecisionSource::Lan).await;
        assert_eq!(
            res_mi,
            DirectTarget::RouterIp(IpAddr::V4(Ipv4Addr::new(192, 168, 31, 1)))
        );

        // 3. 攻击者伪造的子串域名 (如 tplogin.cn.attacker.com): 绝不命中 RouterIp，Default 下安全降级为 FallbackProxy
        let res_spoof = resolve_direct_target(
            "tplogin.cn.attacker.com",
            crate::direct::DecisionSource::Default,
        )
        .await;
        assert_eq!(res_spoof, DirectTarget::FallbackProxy);

        // 4. Default 兜底来源下的未知长尾境外域名: 防泄露安全门控立即降级为 FallbackProxy (绝不发公网 DNS 查询)
        let res_default = resolve_direct_target(
            "obscure.foreign-site.org",
            crate::direct::DecisionSource::Default,
        )
        .await;
        assert_eq!(res_default, DirectTarget::FallbackProxy);

        // 5. 已知境外域名 (如 google.com): 即使传入 DecisionSource::Rule，为防 GFW 投毒与泄漏也绝不查询国内上游，返回 FallbackProxy
        let res_google =
            resolve_direct_target("google.com", crate::direct::DecisionSource::Rule).await;
        assert_eq!(res_google, DirectTarget::FallbackProxy);

        // 6. 直连缓存对显式 Rule 来源同样是最高优先快速通道
        let corp_domain = "api.mycorp.example";
        let corp_ip = Ipv4Addr::new(192, 168, 10, 50);
        crate::tun::dns::insert_direct_cache(corp_domain.to_string(), corp_ip, true);
        let res_corp =
            resolve_direct_target(corp_domain, crate::direct::DecisionSource::Rule).await;
        assert_eq!(res_corp, DirectTarget::Ip(IpAddr::V4(corp_ip)));
    }

    /// N1 回归防线: 显式 Rule 直连的域名，即使 `should_resolve_upstream` 因
    /// 缺少端口/协议参数无法复现原始复合规则匹配，也必须允许查询上游真实 IP，
    /// 绝不能被静默降级为走代理。
    ///
    /// 测的是纯判定函数而非缓存命中路径，因此改坏门控时这里会变红。
    #[test]
    fn test_may_query_upstream_gate() {
        use crate::direct::DecisionSource;
        let _guard = crate::direct::acquire_test_guard();
        assert!(crate::direct::set_custom_rules(
            r#"{
            "rules": [
                {
                    "id": "corp_rule",
                    "name": "Corp App",
                    "enabled": true,
                    "logic": "AND",
                    "conditions": [
                        {"type": "domain_suffix", "pattern": "mycorp.example"},
                        {"type": "port", "pattern": "8080"}
                    ],
                    "action": "direct"
                }
            ],
            "default_action": "proxy"
        }"#
        ));

        // 该复合 AND 规则在只有域名时无法复现匹配，是 N1 的根因
        assert!(
            !crate::direct::should_resolve_upstream("api.mycorp.example"),
            "前提校验: 仅凭域名无法复现带端口条件的 AND 规则"
        );
        // 但携带 DecisionSource::Rule 时必须放行，否则 N1 复发
        assert!(
            may_query_upstream("api.mycorp.example", DecisionSource::Rule),
            "显式 Rule 直连绝不能因缺少端口参数被拒绝解析 (N1 回归)"
        );

        // Default 兜底来源: 不放行，防明文 DNS 泄露
        assert!(!may_query_upstream(
            "api.mycorp.example",
            DecisionSource::Default
        ));
        assert!(!may_query_upstream(
            "obscure.foreign-site.org",
            DecisionSource::Default
        ));

        // 已知境外域名: 任何来源都不放行 (防 GFW 投毒)
        assert!(!may_query_upstream("google.com", DecisionSource::Rule));
        assert!(!may_query_upstream("telegram.org", DecisionSource::Rule));

        // 局域网域名: 任何来源都不放行 (防内网主机名外泄至公共 DNS)
        assert!(!may_query_upstream("nas.local", DecisionSource::Rule));
        assert!(!may_query_upstream("tplogin.cn", DecisionSource::Rule));

        // 静态国内白名单与国别 TLD: 无需 Rule 也放行
        assert!(may_query_upstream("bilibili.com", DecisionSource::CnDomain));
        assert!(may_query_upstream("example.cn", DecisionSource::CnDomain));

        // 全局直连模式: 已知境外域名同样必须放行 (否则直连无解析目标, 静默回退代理)
        assert!(
            may_query_upstream("google.com", DecisionSource::GlobalMode),
            "全局直连模式下已知境外域名必须允许上游解析"
        );
        assert!(may_query_upstream(
            "telegram.org",
            DecisionSource::GlobalMode
        ));
        // 局域网域名: GlobalMode 下同样严禁向公共 DNS 查询 (绝对守卫)
        assert!(!may_query_upstream("nas.local", DecisionSource::GlobalMode));
        assert!(!may_query_upstream(
            "tplogin.cn",
            DecisionSource::GlobalMode
        ));
    }

    /// F1 回归防线: 无固定网关映射的内网域名 (.local/.lan/.corp/.home.arpa)
    /// 必须判定为 Drop，绝不能被送去隧道代理 (会泄露内网主机名且必然连不通)。
    #[tokio::test]
    async fn test_lan_domain_never_falls_back_to_proxy() {
        let _guard = crate::direct::acquire_test_guard();

        for dom in ["nas.local", "printer.lan", "gitlab.corp", "host.home.arpa"] {
            let (action, source, _) =
                crate::direct::route_decision_sourced(Some(dom), None, Some(80), Some("tcp"));
            assert_eq!(
                action,
                crate::direct::RuleAction::Direct,
                "{dom} 必须判定为直连"
            );
            assert_eq!(
                source,
                crate::direct::DecisionSource::Lan,
                "{dom} 来源必须是 Lan"
            );

            let target = resolve_direct_target(dom, source).await;
            assert_ne!(
                target,
                DirectTarget::FallbackProxy,
                "{dom} 是内网域名，绝不可回退隧道代理"
            );
            // CI/测试环境无内网 DNS，解析不出私有地址即为 Drop
            assert_eq!(
                target,
                DirectTarget::Drop,
                "{dom} 解析失败时必须丢弃而非外发"
            );
        }

        // 有固定网关映射的路由器域名仍然直接返回网关 IP
        assert_eq!(
            resolve_direct_target("tplogin.cn", crate::direct::DecisionSource::Lan).await,
            DirectTarget::RouterIp(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)))
        );
    }

    /// [TUN-02] 方案 D 双重置信校验: Fake-IP 路径下普通上游解析 IP (Public)
    /// 必须为可信中国大陆公网 IP; 私有 IP (哪怕经公网 DNS 泄露) 立即拦截回退代理;
    /// 仅显式局域网/路由器域名解析 (Lan 来源) 允许私有 IP 直连。
    #[test]
    fn test_plan_d_fake_ip_private_ip_guard() {
        use crate::direct::DecisionSource;
        // Fake-IP + 普通解析来源 (Public) + Rule 模式: 私有 IP 一律拦截 (SSRF 防线)
        for ip in [
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),   // Loopback
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),    // RFC 1918
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)), // 私有局域网
        ] {
            assert!(
                !plan_d_allows_direct(true, DirectTargetKind::Public, ip, DecisionSource::Rule),
                "Fake-IP 普通解析来源的私有 IP {ip} 必须被方案 D 拦截回退代理"
            );
        }
        // Fake-IP + 普通解析来源 (Public): 国内公网 IP 允许直连
        assert!(plan_d_allows_direct(
            true,
            DirectTargetKind::Public,
            IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)),
            DecisionSource::Rule
        ));
        // Fake-IP + 显式局域网/路由器解析 (Lan): 私有 IP 允许直连
        assert!(plan_d_allows_direct(
            true,
            DirectTargetKind::Lan,
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            DecisionSource::Rule
        ));
        // 裸 IP 目标 (非 Fake-IP): 保持既有直连语义
        assert!(plan_d_allows_direct(
            false,
            DirectTargetKind::Public,
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            DecisionSource::Rule
        ));
    }

    /// [全局直连模式] 方案 D 双重置信校验: GlobalMode 下 Public 来源放行任意
    /// 合法公网 IP (含非 CN IP), 但仍严禁私有/回环/Fake-IP (SSRF 防线);
    /// Lan 来源语义不变 (仅私有 IP 直连)。
    #[test]
    fn test_plan_d_global_mode_allows_public_blocks_private() {
        use crate::direct::DecisionSource;
        // GlobalMode + Public: 境外公网 IP (RFC 5737 TEST-NET-3) 放行
        assert!(
            plan_d_allows_direct(
                true,
                DirectTargetKind::Public,
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
                DecisionSource::GlobalMode
            ),
            "全局直连模式必须放行非 CN 公网 IP, 否则直连静默回退代理"
        );
        // GlobalMode + Public: 国内公网 IP 同样放行
        assert!(plan_d_allows_direct(
            true,
            DirectTargetKind::Public,
            IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)),
            DecisionSource::GlobalMode
        ));
        // GlobalMode + Public: 私有/回环/Fake-IP 一律拦截 (SSRF 防线)
        for ip in [
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),      // Loopback
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),       // RFC 1918
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),    // 私有局域网
            IpAddr::V4(Ipv4Addr::new(169, 254, 10, 1)),   // Link-local
            IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),     // Fake-IP 虚拟网段
            IpAddr::V4(Ipv4Addr::new(198, 19, 255, 255)), // Fake-IP 边界
        ] {
            assert!(
                !plan_d_allows_direct(
                    true,
                    DirectTargetKind::Public,
                    ip,
                    DecisionSource::GlobalMode
                ),
                "全局直连模式下 {ip} 为私有/回环/Fake-IP, 必须被方案 D 拦截"
            );
        }
        // GlobalMode + Lan: 仅私有 IP 直连 (语义不变)
        assert!(plan_d_allows_direct(
            true,
            DirectTargetKind::Lan,
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            DecisionSource::GlobalMode
        ));
        assert!(!plan_d_allows_direct(
            true,
            DirectTargetKind::Lan,
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
            DecisionSource::GlobalMode
        ));
        // 裸 IP 目标 (非 Fake-IP): GlobalMode 同样保持既有直连语义
        assert!(plan_d_allows_direct(
            false,
            DirectTargetKind::Public,
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            DecisionSource::GlobalMode
        ));
        // 非 GlobalMode 来源: 境外公网 IP 仍被拦截 (原方案 D 逻辑完全不变)
        assert!(!plan_d_allows_direct(
            true,
            DirectTargetKind::Public,
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
            DecisionSource::Rule
        ));
        assert!(!plan_d_allows_direct(
            true,
            DirectTargetKind::Public,
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
            DecisionSource::Default
        ));
    }

    /// [TUN-02] 普通非 LAN 域名的非直连缓存条目 (is_direct==false, 如境外 IP/
    /// 历史泄露条目) 绝不会被 resolve_direct_target 当作直连目标返回,
    /// 而是平滑降级代理 (FallbackProxy)。
    #[tokio::test]
    async fn test_resolve_direct_target_never_returns_non_direct_entries() {
        let _guard = crate::direct::acquire_test_guard();
        crate::direct::set_outbound_mode(0);
        let _ = crate::direct::set_custom_rules(r#"{"rules": [], "default_action": "proxy"}"#);
        crate::tun::dns::clear_direct_cache();

        // 模拟非直连缓存条目 (is_direct==false): direct_dns_lookup 绝不返回,
        // resolve_direct_target 也绝不把它当作直连目标
        crate::tun::dns::insert_direct_cache(
            "poisoned.example.com".to_string(),
            Ipv4Addr::new(192, 0, 2, 50), // RFC 5737 TEST-NET-1
            false,
        );
        assert!(crate::tun::dns::direct_dns_lookup("poisoned.example.com").is_none());
        let target =
            resolve_direct_target("poisoned.example.com", crate::direct::DecisionSource::Rule)
                .await;
        assert_eq!(target, DirectTarget::FallbackProxy);

        // 局域网域名不受影响: 路由器管理域名仍返回网关 IP 且来源标记为 Lan
        let (router_target, kind) =
            resolve_direct_target_kind("tplogin.cn", crate::direct::DecisionSource::Lan).await;
        assert_eq!(
            router_target,
            DirectTarget::RouterIp(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)))
        );
        assert_eq!(kind, DirectTargetKind::Lan);

        crate::tun::dns::clear_direct_cache();
    }

    /// [全局直连模式] resolve_direct_target_kind: GlobalMode 下经上游解析任意
    /// 合法公网 IP (含境外域名); 解析失败/超时返回 Drop, 绝不返回 FallbackProxy
    /// (否则静默回退代理, 违背「全局直连」语义)。局域网域名守卫不受影响。
    #[tokio::test]
    async fn test_resolve_direct_target_kind_global_mode() {
        let _guard = crate::direct::acquire_test_guard();
        crate::direct::set_outbound_mode(2);
        crate::tun::dns::clear_direct_cache();

        // 1. 非直连缓存条目 (is_direct=false, 境外公网 IP, 模拟 NonCn 分支写入):
        //    GlobalMode 必须能取到真实 IP 作直连目标 (步骤 1 direct_dns_lookup
        //    仅返回 is_direct==true, 故经 resolve_upstream_any_public 缓存快路径)
        let foreign_ip = Ipv4Addr::new(203, 0, 113, 10); // RFC 5737 TEST-NET-3
        crate::tun::dns::insert_direct_cache(
            "global-foreign.example".to_string(),
            foreign_ip,
            false,
        );
        let (target, kind) = resolve_direct_target_kind(
            "global-foreign.example",
            crate::direct::DecisionSource::GlobalMode,
        )
        .await;
        assert_eq!(target, DirectTarget::Ip(IpAddr::V4(foreign_ip)));
        assert_eq!(kind, DirectTargetKind::Public);

        // 2. 解析失败 (.example 保留 TLD 无委托, NXDOMAIN/超时均返回 None):
        //    必须返回 Drop, 绝不返回 FallbackProxy
        let (target_fail, kind_fail) = resolve_direct_target_kind(
            "global-unresolvable.example",
            crate::direct::DecisionSource::GlobalMode,
        )
        .await;
        assert_eq!(
            target_fail,
            DirectTarget::Drop,
            "全局直连模式解析失败必须丢弃, 绝不静默回退代理"
        );
        assert_eq!(kind_fail, DirectTargetKind::Public);

        // 3. 局域网域名不受 GlobalMode 影响: 路由器管理域名仍返回网关 IP (Lan 来源)
        let (target_lan, kind_lan) =
            resolve_direct_target_kind("tplogin.cn", crate::direct::DecisionSource::GlobalMode)
                .await;
        assert_eq!(
            target_lan,
            DirectTarget::RouterIp(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)))
        );
        assert_eq!(kind_lan, DirectTargetKind::Lan);

        crate::tun::dns::clear_direct_cache();
        crate::direct::set_outbound_mode(0);
    }

    /// 半关闭续命防线 1: 只要进度计数器持续增长, 即使总时长超过 drain_idle 也继续排空 (Some)。
    #[tokio::test]
    async fn test_drain_while_progressing_extends_on_progress() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let fut = async {
            // 每 15ms 推进一次, 总时长 (75ms) 超过 drain_idle (40ms): 每次检查都能看到新字节。
            for _ in 0..5 {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            "done"
        };
        let res =
            drain_while_progressing(fut, &counter, std::time::Duration::from_millis(40)).await;
        assert_eq!(res, Some("done"));
    }

    /// 半关闭续命防线 2: 零进展熬满整个 drain_idle → 放弃排空 (None)。
    #[tokio::test]
    async fn test_drain_while_progressing_gives_up_without_progress() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let res = drain_while_progressing(
            std::future::pending::<&str>(),
            &counter,
            std::time::Duration::from_millis(40),
        )
        .await;
        assert_eq!(res, None);
    }

    /// 半关闭续命防线 3: future 立即完成 → 立刻 Some, 不等待任何空闲窗口。
    #[tokio::test]
    async fn test_drain_while_progressing_immediate_completion() {
        let counter = std::sync::atomic::AtomicU64::new(0);
        let res = drain_while_progressing(
            async { 42u64 },
            &counter,
            std::time::Duration::from_millis(40),
        )
        .await;
        assert_eq!(res, Some(42));
    }

    /// IM 长连接保活防线: 非 IM 应用保持原超时, IM 应用抬升至至少 900s。
    #[test]
    fn test_effective_idle_timeout_upgrades_im_app() {
        // 非 IM 应用: 原值保持不变 (如 15s / 30s)
        assert_eq!(
            effective_idle_timeout(std::time::Duration::from_secs(15), false),
            std::time::Duration::from_secs(15)
        );
        assert_eq!(
            effective_idle_timeout(std::time::Duration::from_secs(30), false),
            std::time::Duration::from_secs(30)
        );
        // IM 应用: 抬升至至少 900s
        assert_eq!(
            effective_idle_timeout(std::time::Duration::from_secs(15), true),
            std::time::Duration::from_secs(900)
        );
        assert_eq!(
            effective_idle_timeout(std::time::Duration::from_secs(30), true),
            std::time::Duration::from_secs(900)
        );
        // 原本已 >= 900s 则保持不变
        let long = std::time::Duration::from_secs(1200);
        assert_eq!(effective_idle_timeout(long, true), long);
    }

    /// 僵尸连接防线: 服务端先关后的上行排空上限必须短于半关闭排空上限 (3s < 30s)。
    #[test]
    fn test_server_closed_upload_drain_idle_shorter_than_half_close() {
        assert!(SERVER_CLOSED_UPLOAD_DRAIN_IDLE < HALF_CLOSE_DRAIN_IDLE);
        assert_eq!(
            SERVER_CLOSED_UPLOAD_DRAIN_IDLE,
            std::time::Duration::from_secs(3)
        );
    }

    /// [TUN-09] 回归防线: 对端 RST 与正常 FIN 关闭的纯判定。
    /// smoltcp 收到 RST 后直接进入 Closed; 正常双端 FIN 关闭在本地未关闭前
    /// 处于 CloseWait / FinWait1 / FinWait2 / Closing / LastAck / TimeWait,
    /// 双方关闭完毕后才到 Closed。只有 `Closed && !local_closed` 才是 RST。
    #[test]
    fn test_is_peer_rst_closed() {
        // 对端 RST: 本地从未主动关闭却已到 Closed → 异常重置
        assert!(is_peer_rst_closed(tcp::State::Closed, false));
        // 本地已主动关闭 (close()/shutdown/Drop 置位), 双端 FIN 完毕后到达 Closed
        // → 正常结束, 绝不可误判为 RST (否则上层会误 abort 并多发 RST)。
        assert!(!is_peer_rst_closed(tcp::State::Closed, true));
        // 其余所有状态 (含正常 FIN 收尾各阶段与建连阶段) 一律不是 RST。
        for state in [
            tcp::State::Listen,
            tcp::State::SynSent,
            tcp::State::SynReceived,
            tcp::State::Established,
            tcp::State::FinWait1,
            tcp::State::FinWait2,
            tcp::State::CloseWait,
            tcp::State::Closing,
            tcp::State::LastAck,
            tcp::State::TimeWait,
        ] {
            assert!(
                !is_peer_rst_closed(state, false),
                "{state:?} (local_closed=false) 不得被误判为 RST"
            );
            assert!(
                !is_peer_rst_closed(state, true),
                "{state:?} (local_closed=true) 不得被误判为 RST"
            );
        }
    }

    /// Linux 下直连 socket 超时参数在真实 socket 上生效:
    /// TCP_USER_TIMEOUT 经 getsockopt 读回 12_000ms, KeepAlive 参数与预期一致。
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn direct_tcp_timeouts_applied_to_real_socket() {
        use std::os::unix::io::AsRawFd;
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        let raw_fd = sock.as_raw_fd();
        apply_direct_tcp_timeouts(raw_fd);

        let get_opt = |opt: libc::c_int| -> libc::c_int {
            let mut val: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: sock 持有有效 socket fd。
            let rc = unsafe {
                libc::getsockopt(
                    raw_fd,
                    libc::IPPROTO_TCP,
                    opt,
                    &mut val as *mut _ as *mut libc::c_void,
                    &mut len,
                )
            };
            assert_eq!(rc, 0, "getsockopt(option={opt}) 应成功");
            val
        };
        assert_eq!(get_opt(libc::TCP_USER_TIMEOUT), DIRECT_TCP_USER_TIMEOUT_MS);
        assert_eq!(DIRECT_TCP_USER_TIMEOUT_MS, 12_000);
        assert_eq!(get_opt(libc::TCP_KEEPIDLE), 15);
        assert_eq!(get_opt(libc::TCP_KEEPINTVL), 5);
        assert_eq!(get_opt(libc::TCP_KEEPCNT), 3);
    }
}

/// [C3] TLS ClientHello 透明故障转移校验纯函数单元测试。
#[cfg(test)]
mod tls_client_hello_tests {
    use super::is_complete_tls_client_hello;

    /// 构造一条完整合法的 TLS ClientHello 记录:
    /// 记录头 (0x16 0x03 0x03 + 2B 长度) + 握手头 (0x01 + 3B 长度) + 载荷。
    fn full_client_hello() -> Vec<u8> {
        let mut buf = vec![0x16, 0x03, 0x03];
        // 握手体: 1B 类型 + 3B 长度 + 8B 载荷 = 12B
        let handshake_len: u16 = 12;
        buf.extend_from_slice(&handshake_len.to_be_bytes());
        buf.push(0x01); // HandshakeType = ClientHello
        buf.extend_from_slice(&[0x00, 0x00, 0x08]); // 握手长度 8
        buf.extend_from_slice(&[0xAA; 8]); // 载荷
        buf
    }

    #[test]
    fn complete_client_hello_is_accepted() {
        assert!(
            is_complete_tls_client_hello(&full_client_hello()),
            "完整 ClientHello 必须判定为可重放"
        );
    }

    #[test]
    fn truncated_client_hello_is_rejected() {
        let full = full_client_hello();
        // 记录长度未收齐 (5 + rec_len > buf.len()) → 拒绝
        let truncated = &full[..full.len() - 1];
        assert!(
            !is_complete_tls_client_hello(truncated),
            "截断帧不得判定为完整"
        );
        // 过短 (不足 9B 记录头 + 握手头) → 拒绝
        assert!(!is_complete_tls_client_hello(&full[..8]));
    }

    #[test]
    fn non_tls_plaintext_is_rejected() {
        // 明文 HTTP 请求, 首字节非 0x16 → 拒绝 (绝不重放有副作用的明文 POST)
        assert!(!is_complete_tls_client_hello(b"POST /pay HTTP/1.1\r\n\r\n"));
        assert!(!is_complete_tls_client_hello(
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"
        ));
    }

    #[test]
    fn oversized_frame_is_rejected() {
        // 总长超过 64KB 上限 → 拒绝 (防超大帧放大重放开销)
        let mut big = full_client_hello();
        big.resize(65537, 0x42);
        assert!(
            !is_complete_tls_client_hello(&big),
            "超过 64KB 的帧不得判定为可重放"
        );
        // 恰好 64KB 且记录长度自洽 → 接受
        let mut at_limit = full_client_hello();
        at_limit.resize(65536, 0x42);
        // 修正记录长度为 65536-5, 使 5+rec_len == buf.len()
        let rec_len = (65536usize - 5) as u16;
        at_limit[3..5].copy_from_slice(&rec_len.to_be_bytes());
        assert!(
            is_complete_tls_client_hello(&at_limit),
            "恰好 64KB 且长度自洽应判定为可重放"
        );
    }

    #[test]
    fn wrong_handshake_type_or_version_is_rejected() {
        let mut buf = full_client_hello();
        buf[5] = 0x02; // ServerHello 而非 ClientHello
        assert!(!is_complete_tls_client_hello(&buf));

        let mut buf2 = full_client_hello();
        buf2[0] = 0x17; // ApplicationData 而非 Handshake
        assert!(!is_complete_tls_client_hello(&buf2));
    }
}
