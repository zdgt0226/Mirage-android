//! TUN 引擎: TUN fd → smoltcp 用户态协议栈 → Mirage 隧道。
//!
//! ```text
//! App (VpnService / NEPacketTunnelProvider 提供 TUN fd)
//!   │  dup(fd)
//!   ▼
//! [读线程]  read(TUN fd) ──包──▶ 泵任务 (Interface::poll)
//!                                  │ pre-scan: SYN→建 catcher socket / UDP→建 bound socket
//!                                  │ 数据面: smoltcp socket ⇄ Mirage 隧道 (WarmPool)
//!   ◀──包──── 泵任务 drain tx ── write(TUN fd)
//! ```
//!
//! ## 为什么 TUN 连接要"惰性建 socket"
//!
//! 移动端 TUN 是**透明代理** (包的目的地址是真实目标, 不是本机地址), 而 smoltcp 是
//! 主机栈 (只接受发给自己的连接)。解法 (与 meow/netstack-smoltcp 同思路, 零改动 vanilla
//! smoltcp):
//!
//! - **TCP**: 收到 SYN 时预扫描包头, 若 4 元组无匹配 socket, 建一个 `listen(None, dst_port)`
//!   catcher —— smoltcp 的 `ListenEndpoint.addr=None` 会接受发往**任意地址**该端口的 SYN,
//!   于是这个 SYN 被接住, socket 随即进入 Established (4 元组绑定)。每个新 4 元组一条 socket,
//!   天然支持并发 (每个 catcher 只被一条连接消费)。
//! - **UDP**: 收到数据报时若 `(dst_addr, dst_port)` 无匹配 socket, 建一个 `bind(dst_addr, dst_port)`
//!   的 socket —— smoltcp 会把发往该精确目的的数据报都投给它。
//! - **DNS**: `(dns_addr, 53)` 的 TCP/UDP 走本地 fake-IP DNS 应答器, 不代理。
//!
//! 建完 socket 立刻 spawn 对应 relay 任务 (TCP: 等 Established → 双向转发; UDP: 封装帧 →
//! 隧道), 无泵任务轮询扫描, 避免 SocketHandle 复用竞态。
//!
//! ## 平台无关
//! 本模块只依赖一个 `RawFd` (TUN 接口), Android/iOS 皆可用; 上层包装见
//! `mirage-jni` (Android) 与规划中的 `mirage-ios`。

pub mod adaptive_idle;
pub mod buffer_pool;
pub mod device;
pub mod dns;
pub mod sniffer;
pub mod tcp;
pub mod udp;

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use smoltcp::iface::{Config as IfConfig, Interface, SocketHandle, SocketSet};
use smoltcp::socket::tcp as stcp;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpProtocol, Ipv4Address, Ipv6Address};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::engine::{Engine, TUN_ADDR_V4, TUN_ADDR_V6, TUN_DNS_V4, TUN_PEER_V4, TUN_PEER_V6};
use crate::tun::buffer_pool::PooledBuf;
use crate::tun::device::TunDevice;

pub const TUN_MTU: usize = 1400;
/// TCP socket 收发缓冲 (每条连接 2×256KB)。大幅提升跨国长肥链路 (Google Play / CDN) 单流吞吐。
pub const SOCK_BUF: usize = 256 * 1024;
/// 无 4 元组的 catcher socket (SYN 来了没人连) 的存活上限, 到点由 sweeper 回收。
const CATCHER_TTL: Duration = Duration::from_secs(15);
/// Closed / TimeWait 残骸自进入该状态起至少留存的时长。
const DEAD_SOCKET_GRACE: Duration = Duration::from_secs(2);
/// 处于收尾状态 (FinWait1 / FinWait2 / Closing / LastAck) 的 socket **连续多久毫无进展**
/// 才当作孤儿回收。
///
/// 计时起点是「最近一次进展」, 不是 socket 的创建时刻。原实现拿创建时刻去比,
/// 于是任何存活超过 15 秒的连接一旦进入收尾状态就在下一轮 sweep 被立刻摘掉 ——
/// 发送缓冲里还没发出去的数据 (至多 [`SOCK_BUF`]) 连同 FIN 一起丢失, 对端随后
/// 的 ACK 撞上不存在的 socket 而收到 RST。服务端先关、且客户端读得比对端发得慢
/// 时必现 (实测: 限速读取的 10MB 下载少收 164KB 并以连接重置告终)。
const CLOSING_ORPHAN_TTL: Duration = Duration::from_secs(15);
/// 泵的定时 tick (驱动 smoltcp 计时器: 重传/窗口/超时)。
const PUMP_TICK: Duration = Duration::from_millis(25);
/// [C2] 泵空闲 tick: 无任何 smoltcp socket (无活跃/待回收连接) 时,
/// 定时 tick 从 25ms 拉长到 500ms 且跳过 `poll_smoltcp()`,
/// 降低息屏/全空闲期的无谓唤醒 (原固定 25ms = 每秒 40 次);
/// 新包到达 (rx 批) 或 socket 出现即恢复 [`PUMP_TICK`]。
const PUMP_IDLE_TICK: Duration = Duration::from_millis(500);
/// DNS 查询并发处理上限: route_rx_packet 用信号量限制 spawn 数量,
/// 防止 DNS 风暴下任务无限膨胀 (超限的查询直接丢弃, 由上层重试兜底)。
const MAX_CONCURRENT_DNS: usize = 64;
/// 泵本地 tx 积压上限: 内核写缓冲持续满 (EAGAIN 背压) 时最多暂存的包数。
/// 超限才防御性丢最老包, 避免极端背压下 OOM; IP 层尽力而为, 丢包由上层重传兜底。
const MAX_PENDING_TX: usize = 2048;
/// [NEW-05] TCP socket 总数硬上限: 每个 catcher 持有 2×256KB (512KB) 缓冲,
/// 本地应用 SYN 洪水 (或连接泄漏风暴) 可能耗尽 :core 进程内存触发 OOM。
/// 达到上限后 prescan 直接拒绝分配新 socket, 由上层重传/超时兜底。
const MAX_TCP_SOCKETS: usize = 1024;

pub struct TunConfig {
    pub mtu: usize,
    pub local_addr: Ipv4Address,
    pub dns_addr: Ipv4Address,
    pub peer_addr: Ipv4Address,
    /// TUN 接口 IPv6 地址 (/128)。**必须**与 Android `CoreService.kt` 中
    /// `builder.addAddress("fdfe:dcba:9876::1", 128)` 一致, 否则 smoltcp 的 IPv6
    /// 应答会被内核以非本地地址拒收 (IPv6 TCP 黑洞)。
    pub local_addr_v6: Ipv6Address,
    /// TUN 对端 IPv6 地址 (点对点网关, smoltcp 默认 IPv6 路由下一跳)。
    pub peer_addr_v6: Ipv6Address,
}

impl Default for TunConfig {
    fn default() -> Self {
        Self {
            mtu: TUN_MTU,
            local_addr: TUN_ADDR_V4.parse().unwrap(),
            dns_addr: TUN_DNS_V4.parse().unwrap(),
            peer_addr: TUN_PEER_V4.parse().unwrap(),
            local_addr_v6: TUN_ADDR_V6.parse().unwrap(),
            peer_addr_v6: TUN_PEER_V6.parse().unwrap(),
        }
    }
}

/// 构建 smoltcp `Interface` 并完成 TUN 透明代理的地址与路由配置:
/// - 同时注册 IPv4 (/32) 与 IPv6 (/128) 接口地址 (IPv6 地址必须与 Android 侧
///   VpnService.Builder 添加的地址一致, 否则 SYN-ACK 被内核拒收);
/// - 同时添加 IPv4 与 IPv6 默认路由 (各自指向对端网关), 消除「IPv6 包能进栈
///   但应答无路由可回」的 IPv6 TCP 黑洞;
/// - `set_any_ip(true)`: 透明代理关键开关 —— 接受发往**任意地址**的包 (TUN 里
///   目的地址是真实目标, 非本机地址), 并允许以任意源地址发出应答 (SYN-ACK 源 =
///   客户端连接的目的地址)。没有它, smoltcp 只认自己接口地址的包, SYN 进不来、
///   SYN-ACK 也发不出。
fn build_tun_interface(cfg: &TunConfig, device: &mut TunDevice, now: SmolInstant) -> Interface {
    let mut iface = Interface::new(IfConfig::new(HardwareAddress::Ip), device, now);
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(cfg.local_addr), 32));
        let _ = addrs.push(IpCidr::new(IpAddress::Ipv6(cfg.local_addr_v6), 128));
    });
    iface
        .routes_mut()
        .add_default_ipv4_route(cfg.peer_addr)
        .ok();
    iface
        .routes_mut()
        .add_default_ipv6_route(cfg.peer_addr_v6)
        .ok();
    iface.set_any_ip(true);
    iface
}

/// smoltcp 栈 + socket 集。所有 socket 访问都在这把锁下 (**不得在持锁时 await**,
/// 与上游 WG TunnelInner 同一约束)。
struct TunInner {
    iface: Interface,
    device: TunDevice,
    sockets: SocketSet<'static>,
    /// catcher/bound socket 的创建时刻 (sweeper 判断 stale 用)。
    created_at: HashMap<SocketHandle, Instant>,
    /// 收尾状态 socket 的进展记录: (最近一次进展的时刻, 当时的发送队列长度)。
    /// 发送队列变短 = 对端仍在收数据并回 ACK, 视为进展。见 [`CLOSING_ORPHAN_TTL`]。
    closing: HashMap<SocketHandle, (Instant, usize)>,
    /// Closed / TimeWait 状态首次进入的时刻 (见 [`DEAD_SOCKET_GRACE`])。
    dead_at: HashMap<SocketHandle, Instant>,
    /// 连接代次发号器: prescan 每建一条 socket 分配递增 gen 写入 [`Self::handle_gen`]。
    next_gen: u64,
    /// socket 句柄 → 连接代次。句柄有效性 O(1) 校验, 且防 smoltcp 槽位复用 (ABA):
    /// 旧句柄即使被新连接复用, 代次不同也必被拒绝。
    handle_gen: HashMap<SocketHandle, u64>,
}

/// O(1) 句柄有效性校验: 仅当代次一致才放行, 防 smoltcp 槽位复用的 ABA 误认。
pub(crate) fn handle_is_current(
    gen_map: &HashMap<SocketHandle, u64>,
    handle: SocketHandle,
    gen: u64,
) -> bool {
    gen_map.get(&handle) == Some(&gen)
}

/// 本地虚拟 TUN 管道关闭 Nagle 与 Delayed ACK: 二者任何一项都会给交互式小包
/// (ACK / 请求头)平白增加 10–40ms 延迟, 而环回语义的 TUN 管道上合包毫无收益。
fn configure_tcp_socket(sock: &mut stcp::Socket) {
    sock.set_nagle_enabled(false);
    sock.set_ack_delay(None);
}

/// socket 是否处于「本端已关闭、等对端收尾」的状态。
fn is_closing(state: stcp::State) -> bool {
    matches!(
        state,
        stcp::State::FinWait1 | stcp::State::FinWait2 | stcp::State::Closing | stcp::State::LastAck
    )
}

/// [TUN-18] 4 元组占用判定 (纯函数, 便于单测):
/// 仅活跃 socket 视为「已存在」; `Closed` / `TimeWait` 残骸不阻塞同 4 元组
/// 快速重连 —— 客户端常在 2s 宽限期 (DEAD_SOCKET_GRACE) 内以同 4 元组重连,
/// 不得被静默丢弃 (smoltcp 对撞 TimeWait 残骸的 SYN 完全不响应)。
fn is_tuple_occupied(state: stcp::State) -> bool {
    !matches!(state, stcp::State::Closed | stcp::State::TimeWait)
}

/// [NEW-05] prescan 容量准入判定 (纯函数, 便于单测):
/// socket 总数达到硬上限即拒绝分配新 catcher, 防 SYN 洪水耗尽 :core 内存 (OOM)。
fn prescan_socket_capacity_allows(socket_count: usize) -> bool {
    socket_count < MAX_TCP_SOCKETS
}

/// sweeper 的回收裁决。纯函数, 便于单测。
///
/// - `age`: 距 socket 创建的时长。
/// - `closing_idle`: 收尾状态下距最近一次进展的时长; 非收尾状态为 `None`。
/// - `dead_age`: `Closed` / `TimeWait` 状态下距首次进入该状态的时长; 其余状态为 `None`。
fn should_reap(
    state: stcp::State,
    has_remote: bool,
    age: Duration,
    closing_idle: Option<Duration>,
    dead_age: Option<Duration>,
) -> bool {
    match state {
        // 1. 超时未等到握手的空闲 catcher (无 4 元组)
        stcp::State::Listen => !has_remote && age >= CATCHER_TTL,
        // 2. Closed / TimeWait 残骸: 按进入死态的时长而非创建时长裁决, 确保长连接也有完整宽限期
        stcp::State::Closed | stcp::State::TimeWait => {
            dead_age.is_some_and(|d| d >= DEAD_SOCKET_GRACE)
        }
        // 3. 收尾状态下对端长时间无响应的孤儿。只看「多久没进展」, 不看连接多老。
        _ if is_closing(state) => closing_idle.is_some_and(|idle| idle >= CLOSING_ORPHAN_TTL),
        _ => false,
    }
}

/// TUN 引擎。`start` 后持有读线程 JoinHandle 与泵任务句柄。
pub struct TunStack {
    inner: Arc<StdMutex<TunInner>>,
    /// smoltcp 时钟起点 (TunStack::start 时初始化一次)。
    /// 所有 `iface.poll` 必须传 `smol_now(start)`, 否则 smoltcp 时钟冻结在 t=0,
    /// RTO 重传 / Delayed ACK / 零窗口探测 / RTT 估算 / KeepAlive / TIME-WAIT 全部失效。
    pub(crate) start: Instant,
    /// 引擎引用, 支持**运行时热切换** (节点切换: setNode 时替换整个 Engine)。
    engine: Arc<arc_swap::ArcSwap<Engine>>,
    wake: Arc<Notify>,
    /// 已停止标志 (stop 幂等)。
    stopped: Arc<AtomicBool>,
    /// 泵的退出信号 (stop 时 notify)。
    pub stop_notify: Arc<Notify>,
    /// 原始 TUN fd (stop 时原子关闭; 读线程持 dup 副本)。
    fd: std::sync::atomic::AtomicI32,
    /// UDP 直接数据报引擎 (按 (client,dst) 建流)。
    udp: Arc<crate::tun::udp::UdpEngine>,
    /// 用于即时唤醒 reader 读线程退出的管道写端。
    wake_pipe_write: std::sync::atomic::AtomicI32,
    /// 原始出站包通道: [`TunStack::write_raw`] 遇 EAGAIN (内核缓冲满) 时入队,
    /// 由泵合批写回 TUN fd (事件驱动背压), 取代原先「yield 3 次即静默丢包」。
    raw_tx: tokio::sync::mpsc::Sender<PooledBuf>,
    /// DNS 查询并发上限信号量 (见 [`MAX_CONCURRENT_DNS`])。
    dns_sem: Arc<tokio::sync::Semaphore>,
}

fn lock_inner(s: &Arc<StdMutex<TunInner>>) -> std::sync::MutexGuard<'_, TunInner> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

impl TunStack {
    pub fn engine(&self) -> Arc<Engine> {
        self.engine.load_full()
    }

    /// 运行时热切换引擎 (节点切换): 替换引用并安全终止旧引擎后台协程。
    pub fn swap_engine(&self, new: Arc<Engine>) {
        let old = self.engine.swap(new);
        old.shutdown();
        tracing::info!("[TUN] 引擎已热切换 (旧引擎后台协程已安全终止)");
    }

    /// 移动端网络切换/唤醒冲刷空闲池
    pub fn flush_pool(&self) {
        let eng = self.engine.load_full();
        eng.flush_pool();
    }

    /// 启动 TUN 引擎: dup fd → 读线程 + 泵任务。返回后引擎即在工作。
    pub async fn start(
        engine: Arc<Engine>,
        cfg: TunConfig,
        tun_fd: RawFd,
    ) -> std::io::Result<Arc<Self>> {
        let fd = unsafe { libc::dup(tun_fd) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // 非阻塞读: 泵 select 用不到, 但避免读线程死等。
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        };

        let start = Instant::now();
        let mut device = TunDevice::new(cfg.mtu);
        let iface = build_tun_interface(&cfg, &mut device, smol_now(start));

        let inner = Arc::new(StdMutex::new(TunInner {
            iface,
            device,
            sockets: SocketSet::new(Vec::new()),
            created_at: HashMap::new(),
            closing: HashMap::new(),
            dead_at: HashMap::new(),
            next_gen: 0,
            handle_gen: HashMap::new(),
        }));

        let mtu = cfg.mtu;
        let mut pipe_fds = [-1i32; 2];
        let has_pipe = unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } == 0;
        let (reader_pipe_read, wake_pipe_write) = if has_pipe {
            (pipe_fds[0], pipe_fds[1])
        } else {
            (-1, -1)
        };

        // 原始出站通道: write_raw 遇 EAGAIN 入队 (不 yield 不丢包), 泵侧 raw_rx 合批写回。
        let (raw_tx, raw_rx) = tokio::sync::mpsc::channel::<PooledBuf>(512);

        // TunStack 与 UdpEngine 共享**同一个** ArcSwap 槽位 ([TUN-01]):
        // swap_engine 热切换引擎时 UdpEngine 自动看到新引擎,
        // 不再持有已 shutdown 的旧引擎继续向其派发流量。
        let engine_slot = Arc::new(arc_swap::ArcSwap::from(Arc::clone(&engine)));
        let stack = Arc::new(Self {
            inner,
            start,
            udp: Arc::new(crate::tun::udp::UdpEngine::new(Arc::clone(&engine_slot))),
            wake: Arc::new(Notify::new()),
            stopped: Arc::new(AtomicBool::new(false)),
            stop_notify: Arc::new(Notify::new()),
            engine: engine_slot,
            fd: std::sync::atomic::AtomicI32::new(fd),
            wake_pipe_write: std::sync::atomic::AtomicI32::new(wake_pipe_write),
            raw_tx,
            dns_sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DNS)),
        });

        // 读线程: TUN fd → 内核 poll 阻塞唤醒(0 CPU自旋/0排队延迟) → 突发批读 → 缓冲池零拷贝入队 → 泵
        let reader_stack = stack.clone();
        let (tx, rx) = tokio::sync::mpsc::channel::<PooledBuf>(1024);
        std::thread::spawn(move || {
            let cur_fd = reader_stack.fd.load(Ordering::SeqCst);
            if cur_fd < 0 {
                if reader_pipe_read >= 0 {
                    unsafe { libc::close(reader_pipe_read) };
                }
                return;
            }
            let rfd = unsafe { libc::dup(cur_fd) };
            if rfd < 0 {
                if reader_pipe_read >= 0 {
                    unsafe { libc::close(reader_pipe_read) };
                }
                return;
            }
            let mut scratch = vec![0u8; 65536];
            let mut pfds = [
                libc::pollfd {
                    fd: rfd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: reader_pipe_read,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let poll_count = if reader_pipe_read >= 0 { 2 } else { 1 };
            loop {
                if reader_stack.stopped.load(Ordering::SeqCst) {
                    break;
                }
                // 内核事件驱动等待: 有包时微秒级立即返回; stop 时唤醒管道写入微秒级触发退出并释放 fd
                let pr = unsafe { libc::poll(pfds.as_mut_ptr(), poll_count as libc::nfds_t, 5000) };
                if pr < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if reader_stack.stopped.load(Ordering::SeqCst) {
                    break;
                }
                if poll_count > 1 && pfds[1].revents != 0 {
                    break; // 收到即时终止唤醒信号
                }
                if pfds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    break;
                }
                if pfds[0].revents & libc::POLLIN != 0 {
                    // 突发批读 (Burst Read): 快速排空内核队列已到达的数据包 (最多连续读 32 个包)
                    let mut batch = 0;
                    while batch < 32 {
                        let n = unsafe {
                            libc::read(
                                rfd,
                                scratch.as_mut_ptr() as *mut libc::c_void,
                                scratch.len(),
                            )
                        };
                        if n > 0 {
                            let pbuf = PooledBuf::from_slice(&scratch[..n as usize]);
                            if tx.blocking_send(pbuf).is_err() {
                                break; // 泵已退出
                            }
                            batch += 1;
                        } else if n == 0 {
                            break;
                        } else {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == std::io::ErrorKind::WouldBlock {
                                break; // 无更多就绪数据
                            }
                            break;
                        }
                    }
                }
            }
            unsafe { libc::close(rfd) };
            if reader_pipe_read >= 0 {
                unsafe { libc::close(reader_pipe_read) };
            }
            let _ = reader_stack.engine.clone(); // keep alive until thread exit
        });

        // pump 专用写 fd: 单独 dup 一份, 供 AsyncFd 注册 EPOLLOUT 做事件驱动背压。
        // OwnedFd 随 pump 退出自动 drop 关闭, 绝不泄漏 fd。
        let tx_fd = unsafe { libc::dup(fd) };
        if tx_fd < 0 {
            // 启动失败清理: stop() 幂等, 关主 fd 并唤醒读线程退出。
            stack.stop();
            return Err(std::io::Error::last_os_error());
        }
        unsafe {
            let flags = libc::fcntl(tx_fd, libc::F_GETFL);
            libc::fcntl(tx_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        };
        let async_tx_fd = match tokio::io::unix::AsyncFd::with_interest(
            unsafe { OwnedFd::from_raw_fd(tx_fd) },
            tokio::io::Interest::WRITABLE,
        ) {
            Ok(f) => f,
            Err(e) => {
                // with_interest 失败时已消费并关闭 tx fd; stop() 清理主 fd 与读线程。
                stack.stop();
                return Err(e);
            }
        };

        // 泵任务
        let pump_stack = stack.clone();
        tokio::spawn(pump(pump_stack, rx, raw_rx, async_tx_fd));

        // 启动本机调试 REST API (127.0.0.1:9090)。
        // 该接口无鉴权且 loopback 在 Android 上不做 App 间隔离, 仅在显式开启
        // feature = "debug-server" 时才编译并启动。
        #[cfg(feature = "debug-server")]
        crate::debug_server::start_debug_server(9090, Arc::clone(&engine), Arc::clone(&stack));

        info!("TUN 引擎已启动 (mtu={}, fd={})", mtu, fd);
        Ok(stack)
    }

    /// [C2] 是否存在任何 smoltcp socket (含待回收的 Closed/TimeWait 残骸)。
    /// 泵自适应 tick 用它决定跳过 `poll_smoltcp()` 并拉长 tick 到 500ms。
    fn has_sockets(&self) -> bool {
        let g = lock_inner(&self.inner);
        let has = g.sockets.iter().next().is_some();
        has
    }

    /// 立即移除并清理指定 smoltcp socket 及其全部管理表条目 (例如并发限流拒绝时, 防 socket 泄漏)。
    pub(crate) fn abort_and_remove_handle(&self, handle: SocketHandle) {
        let mut g = lock_inner(&self.inner);
        g.sockets.remove(handle);
        g.created_at.remove(&handle);
        g.closing.remove(&handle);
        g.dead_at.remove(&handle);
        g.handle_gen.remove(&handle);
        drop(g);
        self.wake.notify_one();
    }

    /// 停止引擎 (关闭 fd, 终止出站后台协程, 泵退出)。幂等。
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.engine.load_full().shutdown();
        let raw_fd = self.fd.swap(-1, Ordering::SeqCst);
        if raw_fd >= 0 {
            unsafe { libc::close(raw_fd) };
        }
        let wfd = self.wake_pipe_write.swap(-1, Ordering::SeqCst);
        if wfd >= 0 {
            let dummy = [1u8];
            unsafe {
                libc::write(wfd, dummy.as_ptr() as *const libc::c_void, 1);
                libc::close(wfd);
            };
        }
        self.wake.notify_waiters();
        self.stop_notify.notify_waiters();
        crate::monitor::reset_session();
        crate::tun::dns::clear_direct_cache();
    }

    /// 驱动一次 smoltcp poll (同步, 不发送唤醒信号; 泵的定时 tick 路径用)。
    fn poll_smoltcp(&self) {
        let mut g = lock_inner(&self.inner);
        let TunInner {
            iface,
            device,
            sockets,
            ..
        } = &mut *g;
        iface.poll(smol_now(self.start), device, sockets);
    }

    /// 驱动一次 smoltcp poll (同步, 从 socket 访问方调用, 如 TCP relay 写完后)。
    /// 用完必须 notify 泵去 collect tx + 写回 TUN。
    pub fn poll_now(&self) {
        self.poll_smoltcp();
        self.wake.notify_one();
    }

    /// (仅测试) 判断 socket 是否 Established。
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn is_established(&self, handle: SocketHandle) -> bool {
        let g = lock_inner(&self.inner);
        g.sockets.get::<stcp::Socket>(handle).state() == stcp::State::Established
    }
}

/// 把 pending tx 包刷回 TUN fd (非阻塞直写)。
///
/// 返回 `true` = 遇内核缓冲满 (EAGAIN/EWOULDBLOCK), 包保留在队首, 需等 AsyncFd
/// 的 writable (EPOLLOUT) 事件再续写 —— 这就是事件驱动背压, 取代原先
/// 「yield 3 次就静默丢包」的做法; `EINTR` 重试, 其他错误丢弃该包继续。
fn flush_tx(fd: RawFd, pending: &mut VecDeque<PooledBuf>) -> bool {
    while let Some(pkt) = pending.front() {
        let written = unsafe { libc::write(fd, pkt.as_ptr() as *const libc::c_void, pkt.len()) };
        if written >= 0 {
            pending.pop_front();
            continue;
        }
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno == libc::EINTR {
            continue;
        }
        if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK {
            return true;
        }
        debug!("[TUN] tx 写入失败 (errno={errno}), 丢弃该包");
        pending.pop_front();
    }
    false
}

/// 原始出站包直写: 成功即返回; `EINTR` 重试; `EAGAIN`/`EWOULDBLOCK` (内核缓冲满)
/// 时把包压入 `raw_tx` 交给泵做事件驱动背压续写 (**绝不 yield 重试、绝不静默丢包**);
/// 通道满才防御性丢弃并告警。其他 errno 丢弃该包并告警。
///
/// `write_fn` 返回 `Ok(写入字节数)` 或 `Err(errno)`, 抽成参数便于单测模拟内核行为。
fn write_raw_or_enqueue<F>(
    pkt: &[u8],
    raw_tx: &tokio::sync::mpsc::Sender<PooledBuf>,
    mut write_fn: F,
) where
    F: FnMut(&[u8]) -> Result<usize, i32>,
{
    loop {
        match write_fn(pkt) {
            Ok(_) => return,
            Err(errno) if errno == libc::EINTR => continue,
            Err(errno) if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK => {
                // 内核写缓冲满: 入队等泵续写。通道满 (512 包积压) 才丢, 并显式告警。
                if raw_tx.try_send(PooledBuf::from_slice(pkt)).is_err() {
                    debug!(
                        "[TUN] raw tx 积压通道已满, 丢弃 {} 字节出站包 (errno={errno})",
                        pkt.len()
                    );
                }
                return;
            }
            Err(errno) => {
                debug!("[TUN] raw tx 写入失败 (errno={errno}), 丢弃该包");
                return;
            }
        }
    }
}

/// [C2] 泵自适应 tick 判定 (纯函数, 便于单测):
/// 有 socket 时维持 25ms 驱动 smoltcp 计时器 (重传/零窗口探测/TIME-WAIT);
/// socket 全空时拉长到 500ms (tick 分支相应跳过 `poll_smoltcp()`)。
fn pump_tick_interval(has_sockets: bool) -> Duration {
    if has_sockets {
        PUMP_TICK
    } else {
        PUMP_IDLE_TICK
    }
}

/// 泵: rx 包 / 原始出站包 / 定时 tick / 外部唤醒 → 批处理合并 + pre-scan + 单次 poll →
/// collect tx 后经事件驱动背压写回 TUN fd。
async fn pump(
    stack: Arc<TunStack>,
    mut rx: tokio::sync::mpsc::Receiver<PooledBuf>,
    mut raw_rx: tokio::sync::mpsc::Receiver<PooledBuf>,
    async_tx_fd: tokio::io::unix::AsyncFd<OwnedFd>,
) {
    // [C2] 自适应 tick: 以可重挂的 sleep 取代固定 interval ——
    // socket 全空时拉长到 500ms 且跳过 poll; 新包到达 (rx 批) 即恢复 25ms。
    let mut tick_dur = PUMP_TICK;
    // 僵尸 socket 回收与数据面 tick 解耦: 低频每秒一次即可, 不占每批 RX 的锁开销。
    let mut sweep_tick = tokio::time::interval(Duration::from_secs(1));
    sweep_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let tx_fd = async_tx_fd.as_raw_fd();
    let mut pending_tx: VecDeque<PooledBuf> = VecDeque::new();

    loop {
        tokio::select! {
            // 停止信号恒为第一分支, 保证随时可响应退出。
            _ = stack.stop_notify.notified() => break,
            maybe_pkt = rx.recv() => {
                match maybe_pkt {
                    Some(pkt) => {
                        // 真正合批 (Batch Coalescing): 一次性消化通道中积攒的数据包 (共最多 32 个)。
                        // UDP/DNS/Fake-IP ICMP 照旧分流; 进入 smoltcp 的包先逐个 prescan
                        // (仅 SYN 包会加锁建 catcher), 再在**单次加锁**下整批入设备队列,
                        // 最后只调用 1 次 iface.poll —— 显著减少锁开销与上下文切换。
                        let mut batch: Vec<PooledBuf> = Vec::with_capacity(32);
                        if let Some(p) = stack.route_rx_packet(pkt) {
                            stack.prescan(&p);
                            batch.push(p);
                        }
                        let mut drained = 0;
                        while drained < 31 {
                            match rx.try_recv() {
                                Ok(next_pkt) => {
                                    drained += 1;
                                    if let Some(p) = stack.route_rx_packet(next_pkt) {
                                        stack.prescan(&p);
                                        batch.push(p);
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        if !batch.is_empty() {
                            let mut g = lock_inner(&stack.inner);
                            let TunInner {
                                iface,
                                device,
                                sockets,
                                ..
                            } = &mut *g;
                            for p in batch.drain(..) {
                                device.push_rx(p);
                            }
                            iface.poll(smol_now(stack.start), device, sockets);
                        }
                        stack.collect_tx(&mut pending_tx);
                        flush_tx(tx_fd, &mut pending_tx);
                        // [C2] 新包到达: 立即恢复 25ms 正常 tick (新 socket 建立后
                        // smoltcp 计时器需被及时驱动; socket 仍全空时 tick 分支会自动再拉长)。
                        tick_dur = PUMP_TICK;
                    }
                    None => break, // 读线程退出 (fd 关闭)
                }
            }
            // 原始出站包 (write_raw 遇 EAGAIN 入队): 合批直写 tx fd, 绕开 smoltcp。
            Some(pkt) = raw_rx.recv() => {
                let mut batch: Vec<PooledBuf> = Vec::with_capacity(32);
                batch.push(pkt);
                while batch.len() < 32 {
                    match raw_rx.try_recv() {
                        Ok(p) => batch.push(p),
                        Err(_) => break,
                    }
                }
                for p in batch {
                    pending_tx.push_back(p);
                }
                // 与 collect_tx 同款丢最老保护: 极端背压下防 OOM。
                let mut dropped = 0usize;
                while pending_tx.len() > MAX_PENDING_TX {
                    pending_tx.pop_front();
                    dropped += 1;
                }
                if dropped > 0 {
                    debug!(
                        "[TUN] tx 积压超过 {} 包, 防御性丢弃最老 {} 包",
                        MAX_PENDING_TX, dropped
                    );
                }
                // 遇 EAGAIN 由下方 async_tx_fd.writable() 分支续写 (事件驱动背压)。
                flush_tx(tx_fd, &mut pending_tx);
            }
            _ = tokio::time::sleep(tick_dur) => {
                // [C2] 自适应 tick: 无任何 socket 时跳过 poll_smoltcp() 并把下一拍
                // 拉长到 500ms; 有 socket 时维持 25ms 驱动 smoltcp 计时器
                // (重传/零窗口探测/TIME-WAIT 等全靠它), 再收集并刷出 tx 包。
                // 新包到达 (rx 分支) 会立即恢复 25ms 正常 tick。
                let has_sockets = stack.has_sockets();
                tick_dur = pump_tick_interval(has_sockets);
                if has_sockets {
                    stack.poll_smoltcp();
                }
                stack.collect_tx(&mut pending_tx);
                flush_tx(tx_fd, &mut pending_tx);
            }
            // 内核写缓冲就绪 (EPOLLOUT): 续写上一轮 EAGAIN 留下的积压包。
            guard = async_tx_fd.writable(), if !pending_tx.is_empty() => {
                match guard {
                    Ok(mut g) => {
                        if flush_tx(tx_fd, &mut pending_tx) {
                            // 仅在确实遇到 EAGAIN 时清除就绪标记: 防丢失边缘事件与空转。
                            g.clear_ready();
                        }
                    }
                    Err(_) => break,
                }
            }
            _ = stack.wake.notified() => {
                stack.collect_tx(&mut pending_tx);
                flush_tx(tx_fd, &mut pending_tx);
            }
            _ = sweep_tick.tick() => {
                stack.sweep();
            }
        }
    }
    // 泵退出: async_tx_fd (AsyncFd<OwnedFd>) 自动 drop 关闭 tx fd 副本;
    // stop() 幂等, 关闭主 fd 并唤醒读线程退出。
    stack.stop();
    info!("TUN 泵已退出");
}

impl TunStack {
    /// 分流一个入站 IP 包: UDP 走直接数据报路径 (绕开 smoltcp, 见 udp.rs),
    /// Fake-IP ICMP 本地反射; 返回需要交给 smoltcp 的包 (None = 已在本地处理完毕)。
    fn route_rx_packet(self: &Arc<Self>, pkt: PooledBuf) -> Option<PooledBuf> {
        // UDP: 直接数据报路径 (按 (client,dst) 建流, 回程伪源构包)
        if let Some((src, dst, payload)) = crate::tun::udp::parse_udp_datagram(&pkt) {
            if dst.port() == 53 {
                // Anycast DNS 劫持: 拦截发往任何目标 IP 的 53 端口 UDP DNS 查询，伪源原路应答，彻底消除 DNS 泄漏。
                // 移出泵主循环: 信号量限并发地 spawn 处理, 避免 DNS 风暴阻塞整条协议栈。
                match self.dns_sem.clone().try_acquire_owned() {
                    Ok(permit) => {
                        let stack = Arc::clone(self);
                        let q = payload.to_vec();
                        tokio::spawn(async move {
                            let _permit = permit;
                            crate::tun::dns::handle_dns_query(stack, src, dst, &q);
                        });
                    }
                    Err(_) => {
                        debug!(
                            "[TUN] DNS 并发处理超过上限 {}, 丢弃本次查询",
                            MAX_CONCURRENT_DNS
                        );
                    }
                }
                return None;
            }
            self.udp.feed(Arc::clone(self), src, dst, payload, &pkt);
            return None;
        }

        // ICMP Echo Request for Fake-IP: 本地反射 (ping 代理域名可通, 对齐 Clash/Sing-box 体验)
        if let Some(reply) = handle_fake_ip_icmp_echo(self, &pkt) {
            self.write_raw(&reply);
            return None;
        }

        // TCP / 其他 → smoltcp (由 pump 合批入队 + 单次 poll)
        Some(pkt)
    }

    /// 直接把一个 IP 包写回 TUN fd (UDP 回程/DNS 应答用)。无锁内核直写;
    /// 遇 EAGAIN 不再 yield 重试, 而是入队 [`Self::raw_tx`] 由泵事件驱动续写, 不丢包不阻塞。
    pub fn write_raw(&self, pkt: &[u8]) {
        let fd = self.fd.load(Ordering::SeqCst);
        if fd < 0 || self.stopped.load(Ordering::SeqCst) {
            return;
        }
        write_raw_or_enqueue(pkt, &self.raw_tx, |buf| {
            let written =
                unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
            if written >= 0 {
                Ok(written as usize)
            } else {
                Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))
            }
        })
    }

    /// 收集 smoltcp 产出的全部出站包到泵的本地积压队列 (**单次加锁**)。
    /// 实际写回由 [`flush_tx`] 以事件驱动背压完成, EAGAIN 不再静默丢包。
    fn collect_tx(&self, out: &mut VecDeque<PooledBuf>) {
        {
            let mut g = lock_inner(&self.inner);
            while let Some(p) = g.device.pop_tx() {
                out.push_back(p);
            }
        }
        // 背压上限保护: 仅当超过 MAX_PENDING_TX 才防御性丢最老包。
        let mut dropped = 0usize;
        while out.len() > MAX_PENDING_TX {
            out.pop_front();
            dropped += 1;
        }
        if dropped > 0 {
            debug!(
                "[TUN] tx 积压超过 {} 包, 防御性丢弃最老 {} 包",
                MAX_PENDING_TX, dropped
            );
        }
    }

    /// 回收过期 socket: 无人认领的 catcher、已死的残骸、以及收尾时对端无响应的孤儿。
    /// 裁决规则见 [`should_reap`]。
    fn sweep(&self) {
        let mut guard = lock_inner(&self.inner);
        let g = &mut *guard;
        let now = Instant::now();
        let mut stale: Vec<SocketHandle> = Vec::new();
        for (h, s) in g.sockets.iter() {
            let smoltcp::socket::Socket::Tcp(t) = s else {
                continue;
            };
            let state = t.state();
            let closing_idle = if is_closing(state) {
                // 发送队列每变一次就把计时归零: 对端只要还在收数据, 就不是孤儿。
                let queued = t.send_queue();
                let entry = g.closing.entry(h).or_insert((now, queued));
                if entry.1 != queued {
                    *entry = (now, queued);
                }
                Some(now.duration_since(entry.0))
            } else {
                g.closing.remove(&h);
                None
            };
            let dead_age = if matches!(state, stcp::State::Closed | stcp::State::TimeWait) {
                let entered = *g.dead_at.entry(h).or_insert(now);
                Some(now.duration_since(entered))
            } else {
                g.dead_at.remove(&h);
                None
            };
            let age = now.duration_since(g.created_at.get(&h).copied().unwrap_or(now));
            if should_reap(
                state,
                t.remote_endpoint().is_some(),
                age,
                closing_idle,
                dead_age,
            ) {
                stale.push(h);
            }
        }
        if !stale.is_empty() {
            debug!("[TUN] 回收 {} 个过期 / 僵尸 smoltcp socket", stale.len());
        }
        for h in stale {
            g.created_at.remove(&h);
            g.closing.remove(&h);
            g.dead_at.remove(&h);
            g.handle_gen.remove(&h);
            g.sockets.remove(h);
        }
    }

    /// 预扫描入站 IP 包, 为新的 TCP 连接 / UDP 目的建 smoltcp socket 并 spawn relay。
    fn prescan(self: &Arc<Self>, pkt: &[u8]) {
        if pkt.is_empty() {
            return;
        }
        match pkt[0] >> 4 {
            4 => self.prescan_ipv4(pkt),
            6 => self.prescan_ipv6(pkt),
            _ => {}
        }
    }

    fn prescan_ipv4(self: &Arc<Self>, pkt: &[u8]) {
        use smoltcp::wire::Ipv4Packet;
        let Ok(ip) = Ipv4Packet::new_checked(pkt) else {
            return;
        };
        if ip.next_header() == IpProtocol::Tcp {
            let dst = IpAddress::Ipv4(ip.dst_addr());
            let src = IpAddress::Ipv4(ip.src_addr());
            self.prescan_tcp(src, dst, ip.payload());
        }
    }

    fn prescan_ipv6(self: &Arc<Self>, pkt: &[u8]) {
        use smoltcp::wire::Ipv6Packet;
        let Ok(ip) = Ipv6Packet::new_checked(pkt) else {
            return;
        };
        if ip.next_header() == IpProtocol::Tcp {
            let dst = IpAddress::Ipv6(ip.dst_addr());
            let src = IpAddress::Ipv6(ip.src_addr());
            self.prescan_tcp(src, dst, ip.payload());
        }
    }

    /// TCP: SYN (无 ACK) 且 4 元组无匹配 → 建 catcher + spawn relay。
    fn prescan_tcp(self: &Arc<Self>, src: IpAddress, dst: IpAddress, payload: &[u8]) {
        use smoltcp::wire::TcpPacket;
        let Ok(tcp) = TcpPacket::new_checked(payload) else {
            return;
        };
        if !tcp.syn() || tcp.ack() {
            return; // 只对全新连接的第一个 SYN 建 socket
        }
        let dst_port = tcp.dst_port();
        let src_port = tcp.src_port();
        if dst_port == 0 || src_port == 0 {
            return;
        }

        let mut g = lock_inner(&self.inner);

        // [NEW-05] socket 总数硬上限: 防本地应用 SYN 洪水按 512KB/socket 分配
        // 缓冲耗尽 :core 进程内存 (OOM)。超限限频记日志并直接拒绝分配。
        if !prescan_socket_capacity_allows(g.sockets.iter().count()) {
            // 限频日志: 每秒至多一条, 防 SYN 洪水下刷爆环形日志。
            static LAST_OVERLOAD_LOG_S: AtomicU64 = AtomicU64::new(0);
            let now_s = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let last = LAST_OVERLOAD_LOG_S.load(Ordering::Relaxed);
            if now_s.saturating_sub(last) >= 1
                && LAST_OVERLOAD_LOG_S
                    .compare_exchange(last, now_s, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                warn!(
                    "[TUN] TCP socket 总数已达硬上限 {}, 拒绝新建连接 (SYN 洪水防 OOM)",
                    MAX_TCP_SOCKETS
                );
            }
            return;
        }

        // 4 元组已有活跃 socket (SYN 重传/已建连接) → 跳过。
        // [TUN-18] Closed / TimeWait 残骸不视为占用: 立即摘除 (含全部管理条目)
        // 并允许同 4 元组新建 catcher, 消除 2s 宽限期内快速重连被静默丢弃的问题。
        // 注: 收到 RST 的 socket tuple=None (local_endpoint() 为 None), 天然不
        // 命中此分支, 由 sweeper 回收; 真正阻塞重连的是 tuple 仍在的残骸。
        let mut stale: Option<SocketHandle> = None;
        for (h, s) in g.sockets.iter() {
            let smoltcp::socket::Socket::Tcp(t) = s else {
                continue;
            };
            if let (Some(local), Some(remote)) = (t.local_endpoint(), t.remote_endpoint()) {
                if local.addr == dst
                    && local.port == dst_port
                    && remote.addr == src
                    && remote.port == src_port
                {
                    if is_tuple_occupied(t.state()) {
                        // 活跃连接: SYN 重传或已建连接 → 跳过
                        return;
                    }
                    stale = Some(h);
                    break;
                }
            }
        }
        if let Some(h) = stale {
            debug!(
                "[TUN] 摘除 {}:{} 死态残骸 socket, 允许同 4 元组快速重连",
                dst, dst_port
            );
            g.created_at.remove(&h);
            g.closing.remove(&h);
            g.dead_at.remove(&h);
            g.handle_gen.remove(&h);
            g.sockets.remove(h);
        }

        let is_dns = dst_port == 53;
        let buf_size = if is_dns { 4 * 1024 } else { SOCK_BUF };

        // 建 catcher (普通数据流 512KB 极速滑动窗口，DNS 流 4KB 精简缓冲)
        let mut sock = stcp::Socket::new(
            stcp::SocketBuffer::new(vec![0u8; buf_size]),
            stcp::SocketBuffer::new(vec![0u8; buf_size]),
        );
        // 本地虚拟 TUN 管道: 关 Nagle 与 Delayed ACK (DNS 与普通 TCP 一律如此)。
        configure_tcp_socket(&mut sock);
        if !is_dns {
            sock.set_keep_alive(Some(smoltcp::time::Duration::from_secs(45)));
        }
        let handle = g.sockets.add(sock);
        let g = &mut *g;
        let listen_endpoint = if is_dns {
            // DNS over TCP: 精确绑定 DNS 地址
            smoltcp::wire::IpListenEndpoint {
                addr: Some(dst),
                port: 53,
            }
        } else {
            // 通用 catcher: 精确绑定目标 IP 与端口, 避免多目标 IP 在 443 端口产生监听竞争与错配
            smoltcp::wire::IpListenEndpoint {
                addr: Some(dst),
                port: dst_port,
            }
        };
        if let Err(e) = g
            .sockets
            .get_mut::<stcp::Socket>(handle)
            .listen(listen_endpoint)
        {
            g.sockets.remove(handle);
            debug!("[TUN] catcher listen 失败 ({}:{})", dst_port, e);
            return;
        }
        g.created_at.insert(handle, Instant::now());
        // 分配连接代次: 句柄有效性 O(1) 校验 + 防槽位复用 ABA (见 [`handle_is_current`])。
        g.next_gen += 1;
        g.handle_gen.insert(handle, g.next_gen);

        // spawn relay (TCP: 等 Established 后转发)
        let stack = self.clone_arc();
        tokio::spawn(async move {
            if is_dns {
                crate::tun::dns::relay_tcp_dns(stack, handle).await;
            } else {
                crate::tun::tcp::relay_tcp(stack, handle).await;
            }
        });
    }

    fn clone_arc(self: &Arc<Self>) -> Arc<Self> {
        Arc::clone(self)
    }
}

/// smoltcp 时钟: 以 [`TunStack::start`] 为起点。saturating 减法避免起点晚于
/// 当前时刻时的减法溢出 (原实现传 `Instant::now()` 当起点, 时钟恒 ~0µs 永久冻结)。
fn smol_now(start: Instant) -> SmolInstant {
    SmolInstant::from_micros(Instant::now().saturating_duration_since(start).as_micros() as i64)
}

/// Fake-IP ICMP Echo 本地反射 (ping 代理域名可通)。
/// 仅针对发往 Fake-IP 网段 (如 198.18.0.0/15) 的 ICMP Echo Request (type 8, code 0)
/// 原地翻转为 Echo Reply (type 0, code 0)，计算校验和后直接写回 TUN。
fn handle_fake_ip_icmp_echo(stack: &TunStack, pkt: &[u8]) -> Option<PooledBuf> {
    if pkt.len() < 28 {
        return None;
    }
    // 检查是否为 IPv4
    if (pkt[0] >> 4) != 4 {
        return None;
    }
    let ihl = ((pkt[0] & 0x0F) as usize) * 4;
    if ihl < 20 || pkt.len() < ihl + 8 {
        return None;
    }
    // 检查协议是否为 ICMP (1)
    if pkt[9] != 1 {
        return None;
    }

    let dst_ip = std::net::Ipv4Addr::new(pkt[16], pkt[17], pkt[18], pkt[19]);
    // 检查是否属于 Fake-IP (反查域名存在或在 198.18.0.0/15 段内)
    let is_fake = stack
        .engine()
        .fake_ip_reverse(&std::net::IpAddr::V4(dst_ip))
        .is_some()
        || (dst_ip.octets()[0] == 198 && (dst_ip.octets()[1] & 0xFE) == 18);
    if !is_fake {
        return None;
    }

    // 检查 ICMP Type == 8 (Echo Request), Code == 0
    let icmp_type = pkt[ihl];
    let icmp_code = pkt[ihl + 1];
    if icmp_type != 8 || icmp_code != 0 {
        return None;
    }

    let mut reply = PooledBuf::from_slice(pkt);
    // 调换源地址与目的地址
    let src_bytes = [pkt[12], pkt[13], pkt[14], pkt[15]];
    let dst_bytes = [pkt[16], pkt[17], pkt[18], pkt[19]];
    reply[12..16].copy_from_slice(&dst_bytes);
    reply[16..20].copy_from_slice(&src_bytes);
    // 重新计算 IPv4 头部校验和
    reply[10..12].copy_from_slice(&[0, 0]);
    let ip_csum = crate::tun::udp::checksum_public(&reply[0..ihl]);
    reply[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    // ICMP Type 改为 0 (Echo Reply)
    reply[ihl] = 0;
    // 重新计算 ICMP 校验和
    reply[ihl + 2..ihl + 4].copy_from_slice(&[0, 0]);
    let icmp_csum = crate::tun::udp::checksum_public(&reply[ihl..]);
    reply[ihl + 2..ihl + 4].copy_from_slice(&icmp_csum.to_be_bytes());

    debug!(
        "[TUN-ICMP] 反射 Fake-IP Echo Reply: {} → {}",
        dst_ip,
        std::net::Ipv4Addr::from(src_bytes)
    );
    Some(reply)
}

#[cfg(test)]
mod p0_perf_tests {
    use super::*;

    /// 回归: smoltcp 时钟必须随真实时间单调推进。
    ///
    /// 原实现把所有 `iface.poll` 的时钟参数写成 `smol_now(Instant::now())`,
    /// 起点恒为「现在」, 返回值恒 ~0µs —— smoltcp 时钟永久冻结在 t=0,
    /// RTO 重传 / Delayed ACK / 零窗口探测 / RTT 估算 / KeepAlive / TIME-WAIT 全部失效。
    #[test]
    fn smol_now_advances_monotonically() {
        let start = Instant::now();
        let t0 = smol_now(start);
        std::thread::sleep(Duration::from_millis(5));
        let t1 = smol_now(start);
        std::thread::sleep(Duration::from_millis(5));
        let t2 = smol_now(start);
        assert!(t1 > t0, "smoltcp 时钟必须随真实时间推进 (不得冻结在 0)");
        assert!(t2 > t1, "smoltcp 时钟必须单调递增");
        // 两段 5ms sleep 至少过去 10ms (sleep 保证不短于请求时长)。
        assert!(
            t2.total_millis() >= 10,
            "时钟起点必须是 TunStack 启动时刻, 实测 {}µs",
            t2.total_micros()
        );
    }

    /// 回归: 新建的 smoltcp TCP socket 必须关闭 Nagle 与 Delayed ACK。
    ///
    /// 本地虚拟 TUN 管道上二者任何一项都会给交互式小包平白加 10–40ms 延迟。
    #[test]
    fn tcp_socket_disables_nagle_and_ack_delay() {
        let mut sock = stcp::Socket::new(
            stcp::SocketBuffer::new(vec![0u8; 1024]),
            stcp::SocketBuffer::new(vec![0u8; 1024]),
        );
        // 前提: smoltcp 默认开启 Nagle 与 Delayed ACK。
        assert!(sock.nagle_enabled());
        assert!(sock.ack_delay().is_some());

        configure_tcp_socket(&mut sock);

        assert!(!sock.nagle_enabled(), "虚拟 TUN 管道必须关闭 Nagle");
        assert_eq!(sock.ack_delay(), None, "虚拟 TUN 管道必须关闭 Delayed ACK");
    }

    /// 回归: 句柄代次校验必须在「移除」与「槽位复用 (ABA)」两种场景下都正确拒绝旧代次。
    ///
    /// 原实现用 `sockets.iter().any(|(h, _)| h == self.handle)` O(N) 线性扫描,
    /// 且无法区分「同一槽位的新连接」与「旧连接」; 改代次校验后为 O(1) 且防 ABA。
    #[test]
    fn handle_gen_rejects_stale_or_reused_handle() {
        let mut sockets = SocketSet::new(Vec::new());
        let mut handle_gen: HashMap<SocketHandle, u64> = HashMap::new();
        let mut next_gen = 0u64;
        let new_socket = || {
            stcp::Socket::new(
                stcp::SocketBuffer::new(vec![0u8; 64]),
                stcp::SocketBuffer::new(vec![0u8; 64]),
            )
        };

        // 首条连接: 代次 1 登记后校验通过。
        let h1 = sockets.add(new_socket());
        next_gen += 1;
        handle_gen.insert(h1, next_gen);
        assert!(handle_is_current(&handle_gen, h1, next_gen));

        // 移除后: 旧句柄必须被拒绝 (sweep / abort 路径)。
        handle_gen.remove(&h1);
        sockets.remove(h1);
        assert!(!handle_is_current(&handle_gen, h1, 1));

        // ABA: smoltcp 复用同一槽位号给新连接, 代次必须递增 —— 旧代次仍被拒绝。
        let h2 = sockets.add(new_socket());
        assert_eq!(h1, h2, "前提: smoltcp 复用同一槽位号");
        next_gen += 1;
        handle_gen.insert(h2, next_gen);
        assert!(
            !handle_is_current(&handle_gen, h2, 1),
            "旧代次句柄必须被拒绝 (防 ABA 复用)"
        );
        assert!(
            handle_is_current(&handle_gen, h2, next_gen),
            "新代次必须放行"
        );
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::*;

    const LONG_LIVED: Duration = Duration::from_secs(3600);

    /// 回归: 连接再老, 只要收尾状态下刚有过进展就不得回收。
    ///
    /// 原实现拿 socket 创建时刻判「收尾超过 15 秒」, 一条存活一小时的连接进入
    /// FinWait1 的瞬间就满足条件, 发送缓冲里未发出的数据随 socket 一起被丢。
    #[test]
    fn closing_socket_with_recent_progress_survives_regardless_of_age() {
        for state in [
            stcp::State::FinWait1,
            stcp::State::FinWait2,
            stcp::State::Closing,
            stcp::State::LastAck,
        ] {
            assert!(
                !should_reap(state, true, LONG_LIVED, Some(Duration::ZERO), None),
                "{state:?}: 刚进入收尾状态就被回收"
            );
            assert!(
                !should_reap(
                    state,
                    true,
                    LONG_LIVED,
                    Some(CLOSING_ORPHAN_TTL - Duration::from_millis(1)),
                    None,
                ),
                "{state:?}: 未满孤儿时限就被回收"
            );
        }
    }

    /// 收尾状态下对端持续无响应满时限, 才当孤儿回收 —— 与连接年龄无关。
    #[test]
    fn closing_socket_is_reaped_only_after_idle_ttl() {
        for state in [
            stcp::State::FinWait1,
            stcp::State::FinWait2,
            stcp::State::Closing,
            stcp::State::LastAck,
        ] {
            assert!(should_reap(
                state,
                true,
                Duration::ZERO,
                Some(CLOSING_ORPHAN_TTL),
                None,
            ));
            // 没有进展记录 (不应出现, sweep 总会先登记) 时按不回收处理, 宁留勿错杀。
            assert!(!should_reap(state, true, LONG_LIVED, None, None));
        }
    }

    /// 另外两条既有规则保持原样, 且长连接进入 Closed / TimeWait 后同样享有完整 DEAD_SOCKET_GRACE。
    #[test]
    fn catcher_and_dead_socket_rules_unchanged() {
        // 无 4 元组的 catcher: 到 CATCHER_TTL 回收, 有 4 元组 (握手中) 不回收。
        assert!(!should_reap(
            stcp::State::Listen,
            false,
            CATCHER_TTL - Duration::from_millis(1),
            None,
            None,
        ));
        assert!(should_reap(
            stcp::State::Listen,
            false,
            CATCHER_TTL,
            None,
            None
        ));
        assert!(!should_reap(
            stcp::State::Listen,
            true,
            LONG_LIVED,
            None,
            None
        ));

        // Closed / TimeWait 残骸: 无论连接自身存活多久 (LONG_LIVED), 都必须自进入死态起满 DEAD_SOCKET_GRACE 才回收。
        for state in [stcp::State::Closed, stcp::State::TimeWait] {
            assert!(!should_reap(state, true, LONG_LIVED, None, None));
            assert!(!should_reap(
                state,
                true,
                LONG_LIVED,
                None,
                Some(Duration::ZERO)
            ));
            assert!(!should_reap(
                state,
                true,
                LONG_LIVED,
                None,
                Some(DEAD_SOCKET_GRACE - Duration::from_millis(1))
            ));
            assert!(should_reap(
                state,
                true,
                Duration::ZERO,
                None,
                Some(DEAD_SOCKET_GRACE)
            ));
            assert!(should_reap(
                state,
                true,
                LONG_LIVED,
                None,
                Some(DEAD_SOCKET_GRACE)
            ));
        }

        // 活跃连接永不回收 (LastAck 已归入 closing 状态, 由孤儿超时规则裁决)。
        for state in [
            stcp::State::SynReceived,
            stcp::State::Established,
            stcp::State::CloseWait,
        ] {
            assert!(!should_reap(state, true, LONG_LIVED, None, None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归: write_raw 遇 EAGAIN 时不得 yield 重试后静默丢包, 必须入队 raw_tx 由泵续写。
    #[test]
    fn write_raw_eagain_enqueues_instead_of_dropping() {
        let (raw_tx, mut raw_rx) = tokio::sync::mpsc::channel::<PooledBuf>(512);
        let pkt = b"raw-egress-packet";

        // 模拟内核写缓冲满: write_fn 恒返回 EAGAIN。
        write_raw_or_enqueue(pkt, &raw_tx, |_| Err(libc::EAGAIN));

        let got = raw_rx
            .try_recv()
            .expect("EAGAIN 必须入队而非丢包, 但 raw_rx 为空");
        assert_eq!(got.as_slice(), pkt, "入队字节必须与原包完全一致 (零篡改)");
        // 恰好一个包, 无重复无丢失。
        assert!(
            raw_rx.try_recv().is_err(),
            "EAGAIN 路径只应入队一次, 不得重发"
        );
    }

    /// EINTR 是瞬态错误: 重试成功后不得把包入队 raw_tx。
    #[test]
    fn write_raw_eintr_retries_without_enqueue() {
        let (raw_tx, mut raw_rx) = tokio::sync::mpsc::channel::<PooledBuf>(512);
        let pkt = b"raw-egress-packet";
        let calls = std::sync::atomic::AtomicUsize::new(0);

        write_raw_or_enqueue(pkt, &raw_tx, |_| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Err(libc::EINTR) // 首次: 瞬态中断, 必须重试
            } else {
                Ok(pkt.len()) // 重试: 成功写入
            }
        });

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "EINTR 必须重试一次"
        );
        assert!(raw_rx.try_recv().is_err(), "重试成功后不得入队 raw_tx");
    }

    /// [TUN-18] 回归防线: 4 元组占用判定必须排除 Closed/TimeWait 残骸。
    /// 客户端 2s 宽限期 (DEAD_SOCKET_GRACE) 内同 4 元组快速重连不得被静默丢弃。
    #[test]
    fn test_tuple_occupation_excludes_dead_sockets() {
        // 活跃/握手进行中/半关闭状态都占用 4 元组 (SYN 重传不得重复建 socket)。
        for state in [
            stcp::State::Listen,
            stcp::State::SynSent,
            stcp::State::SynReceived,
            stcp::State::Established,
            stcp::State::FinWait1,
            stcp::State::FinWait2,
            stcp::State::CloseWait,
            stcp::State::Closing,
            stcp::State::LastAck,
        ] {
            assert!(is_tuple_occupied(state), "{state:?} 应占用 4 元组");
        }
        // Closed / TimeWait 残骸不占用: 允许同 4 元组立即新建 catcher。
        assert!(!is_tuple_occupied(stcp::State::Closed));
        assert!(!is_tuple_occupied(stcp::State::TimeWait));
    }

    /// [NEW-05] 回归防线: socket 总数硬上限。达到上限时 prescan 必须拒绝
    /// 分配新 catcher (每 socket 512KB 缓冲), 防本地应用 SYN 洪水耗尽
    /// :core 内存触发 OOM。
    #[test]
    fn test_prescan_socket_capacity_hard_cap() {
        assert_eq!(MAX_TCP_SOCKETS, 1024);
        assert!(prescan_socket_capacity_allows(MAX_TCP_SOCKETS - 1));
        assert!(
            !prescan_socket_capacity_allows(MAX_TCP_SOCKETS),
            "达到硬上限必须拒绝新建"
        );
        assert!(!prescan_socket_capacity_allows(MAX_TCP_SOCKETS + 1));
    }

    /// [C2] 泵自适应 tick 纯函数: 有 socket → 25ms; socket 全空 → 500ms。
    #[test]
    fn test_pump_tick_interval_adapts_to_socket_presence() {
        assert_eq!(pump_tick_interval(true), PUMP_TICK);
        assert_eq!(pump_tick_interval(false), PUMP_IDLE_TICK);
        assert!(
            PUMP_IDLE_TICK > PUMP_TICK,
            "空闲 tick 必须长于正常 tick 才能降低唤醒频率"
        );
        assert_eq!(PUMP_IDLE_TICK, Duration::from_millis(500));
    }

    /// 构造一个带合法 TCP 校验和的 IPv6 TCP SYN 包 (仅测试用)。
    /// TCP 校验和覆盖 IPv6 伪头 (源/目的地址 + 零填充 + 下一头部 + 段长度) + TCP 段。
    fn build_ipv6_tcp_syn(
        src: Ipv6Address,
        src_port: u16,
        dst: Ipv6Address,
        dst_port: u16,
    ) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(60);
        // IPv6 固定头: version 6, 流标签/流量类别 0, 载荷长 20, 下一头部 TCP, hop limit 64
        pkt.push(0x60);
        pkt.extend_from_slice(&[0x00, 0x00, 0x00]);
        pkt.extend_from_slice(&20u16.to_be_bytes());
        pkt.push(u8::from(IpProtocol::Tcp));
        pkt.push(64);
        pkt.extend_from_slice(&src.octets());
        pkt.extend_from_slice(&dst.octets());
        // TCP 头: 数据偏移 5 (20B), flags=SYN, 窗口 64240, 校验和占位后填
        pkt.extend_from_slice(&src_port.to_be_bytes());
        pkt.extend_from_slice(&dst_port.to_be_bytes());
        pkt.extend_from_slice(&0u32.to_be_bytes()); // seq
        pkt.extend_from_slice(&0u32.to_be_bytes()); // ack
        pkt.push(0x50); // data offset = 5 << 4
        pkt.push(0x02); // SYN
        pkt.extend_from_slice(&64240u16.to_be_bytes()); // window
        pkt.extend_from_slice(&[0, 0]); // checksum placeholder
        pkt.extend_from_slice(&[0, 0]); // urgent pointer (2B)
        let tcp_start = 40;
        // RFC 8200 §8.1 IPv6 伪头: src(16) + dst(16) + upper-layer length(4B BE) + zeros(3B) + next_header(1B)
        let mut pseudo = Vec::with_capacity(60);
        pseudo.extend_from_slice(&src.octets());
        pseudo.extend_from_slice(&dst.octets());
        pseudo.extend_from_slice(&20u32.to_be_bytes());
        pseudo.extend_from_slice(&[0, 0, 0, u8::from(IpProtocol::Tcp)]);
        pseudo.extend_from_slice(&pkt[tcp_start..]);
        let csum = crate::tun::udp::checksum_public(&pseudo);
        pkt[tcp_start + 16..tcp_start + 18].copy_from_slice(&csum.to_be_bytes());
        pkt
    }

    /// [IPv6] 回归防线: 协议栈必须同时具备 IPv6 接口地址与默认 IPv6 路由,
    /// 使发往公网的 IPv6 TCP SYN 能得到合法 SYN-ACK (消除 IPv6 TCP 黑洞)。
    /// 仅使用 RFC 3849 文档地址 (2001:db8::/32) 与 TUN 自身 ULA 地址。
    #[test]
    fn ipv6_syn_gets_synack_via_default_route() {
        use smoltcp::wire::{Ipv6Packet, TcpPacket};

        let cfg = TunConfig::default();
        let mut device = TunDevice::new(TUN_MTU);
        let mut sockets = SocketSet::new(Vec::new());
        let mut iface = build_tun_interface(&cfg, &mut device, SmolInstant::ZERO);

        // catcher: 与 prescan 路径一致 (精确绑定目标地址与端口 443)。
        let dst_v6: Ipv6Address = "2001:db8::1".parse().unwrap();
        let src_v6: Ipv6Address = "fdfe:dcba:9876::1".parse().unwrap();
        let mut sock = stcp::Socket::new(
            stcp::SocketBuffer::new(vec![0u8; 1024]),
            stcp::SocketBuffer::new(vec![0u8; 1024]),
        );
        configure_tcp_socket(&mut sock);
        let handle = sockets.add(sock);
        sockets
            .get_mut::<stcp::Socket>(handle)
            .listen(smoltcp::wire::IpListenEndpoint {
                addr: Some(IpAddress::Ipv6(dst_v6)),
                port: 443,
            })
            .unwrap();

        // 入站: fdfe:dcba:9876::1:54321 → 2001:db8::1:443 的 TCP SYN。
        let syn = build_ipv6_tcp_syn(src_v6, 54321, dst_v6, 443);
        device.push_rx(PooledBuf::from_slice(&syn));

        iface.poll(SmolInstant::from_millis(1), &mut device, &mut sockets);

        let tx = device
            .pop_tx()
            .expect("IPv6 SYN 必须产出 SYN-ACK 应答包 (默认 IPv6 路由缺失时会黑洞)");
        let ip = Ipv6Packet::new_checked(tx.as_slice()).expect("应答包必须是合法 IPv6 包");
        assert_eq!(
            ip.src_addr(),
            dst_v6,
            "SYN-ACK 源地址必须是客户端连接的目的地址 (any_ip 模式)"
        );
        assert_eq!(ip.dst_addr(), src_v6, "SYN-ACK 目的地址必须是客户端源地址");
        assert_eq!(ip.next_header(), IpProtocol::Tcp);
        let tcp = TcpPacket::new_checked(ip.payload()).expect("应答包必须含合法 TCP 头");
        assert_eq!(tcp.src_port(), 443);
        assert_eq!(tcp.dst_port(), 54321);
        assert!(tcp.syn() && tcp.ack(), "应答包 TCP flags 必须含 SYN+ACK");
    }
}
