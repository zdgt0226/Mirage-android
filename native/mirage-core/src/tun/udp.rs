//! UDP 数据面: TUN 数据报 → 直接解析 → Mirage 隧道 (UDP 模式)。
//!
//! **为什么不经 smoltcp**: smoltcp 的 UdpSocket 按 (dst_addr, dst_port) 分发, 且
//! "首个匹配即交付", 无法把**同一个目的**的多客户端数据报分开回程 (每个客户端需要独立
//! 回包)。上游 `transparent_udp.rs` 正是按 (client, dst) 建流 + 伪源回包 —— 这里沿用
//! 同思路, 在 TUN 层直接解析 IP/UDP 头, 手工构造回程 IP 包 (v4/v6 校验和), 完全绕开
//! smoltcp 的 UDP socket。
//!
//! 流模型:
//! ```text
//! FlowKey = (src_ip, src_port, dst_ip, dst_port)     // 客户端 → 目标
//! 每个流 = 一条 Mirage UDP 隧道 (pool.get() + [0x00] 哨兵)
//! 上行: TUN 数据报 → 隧道帧 [2B len][ATYP][ADDR][2B port][payload]
//! 下行: 隧道帧 → 回程 IP 包 (src=dst_ip:dst_port, dst=src_ip:src_port) → TUN
//! ```
//!
//! fake-IP 目的 → 反查域名 → ATYP=0x03 (服务端远程解析, 抗污染);
//! 裸 IP 目的 → ATYP=0x01/0x04。

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use smoltcp::wire::{IpProtocol, Ipv4Packet, Ipv6Packet, UdpPacket};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::engine::Engine;
use crate::tun::TunStack;

const UDP_IDLE: Duration = Duration::from_secs(60);
/// 首下行超时 (对齐上游 FIRST_DOWNLINK_TIMEOUT)。
const FIRST_DOWNLINK_TIMEOUT: Duration = Duration::from_secs(8);
/// 并发 UDP 流上限 (每流一条隧道, 别抽干 WarmPool; 超限回送 ICMP Port Unreachable
/// → 客户端 QUIC 快速回落 TCP, 不再静默丢包黑洞)。
const MAX_FLOWS: usize = 512;
/// 回程累积缓冲区硬上限 ([TUN-16]): 畸形帧风暴导致始终解不出完整帧时,
/// 封顶 256KB 并拆流, 防无界累积 OOM。
const MAX_UDP_ACC_BYTES: usize = 256 * 1024;
static NEXT_FLOW_ID: AtomicU64 = AtomicU64::new(1);
/// WireGuard 直连探测窗口: 窗口内未收到合法 WG 握手回包 (Type 2/3) 即平滑回落
/// Mirage 代理路径 (覆盖常见 RTT + 一次客户端重传间隔, 不显著拖慢非 WG 流)。
const WG_DIRECT_PROBE_TIMEOUT: Duration = Duration::from_millis(2500);
/// 探测期缓存数据报上限: 回落代理时补发, 防止丢包。
const WG_PROBE_BUFFER_CAP: usize = 8;

/// 人类可读字节数 (日志用)。
pub fn human_bytes(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.1}M", n as f64 / (1 << 20) as f64)
    } else if n >= 1 << 10 {
        format!("{:.1}K", n as f64 / (1 << 10) as f64)
    } else {
        format!("{n}B")
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FlowKey {
    pub src: IpAddr,
    pub src_port: u16,
    pub dst: IpAddr,
    pub dst_port: u16,
}

/// UDP 流管理器 (挂在 TunStack 上)。
pub struct UdpEngine {
    flows: StdMutex<HashMap<FlowKey, Arc<UdpFlow>>>,
    /// 引擎引用 ([TUN-01]): 与 `TunStack.engine` 共享**同一个** `ArcSwap` 槽位。
    /// 运行时热切换 (setNode / failover) 时 `feed()` 经 `load_full()` 自动看到新引擎,
    /// 不再持有已 shutdown 的旧引擎继续向其派发流量。
    engine: Arc<arc_swap::ArcSwap<Engine>>,
}

struct UdpFlow {
    /// 上行 channel: 泵线程 try_send 数据报; relay 任务负责封帧进隧道。
    tx: tokio::sync::mpsc::Sender<(SocketAddr, SocketAddr, Vec<u8>)>,
}

impl UdpEngine {
    pub fn new(engine: Arc<arc_swap::ArcSwap<Engine>>) -> Self {
        Self {
            flows: StdMutex::new(HashMap::new()),
            engine,
        }
    }

    /// 泵线程调用: 把一个 TUN 数据报送进对应流。无流则建 (超限丢)。
    pub fn feed(
        &self,
        stack: Arc<TunStack>,
        src: SocketAddr,
        dst: SocketAddr,
        payload: &[u8],
        raw_pkt: &[u8],
    ) {
        let key = FlowKey {
            src: src.ip(),
            src_port: src.port(),
            dst: dst.ip(),
            dst_port: dst.port(),
        };

        // 已有流 O(1) 快路径: 短锁查表, 命中即克隆 tx 并**立即释放锁**后直接投递,
        // 免除每包重跑 fake_ip_reverse + should_block + should_direct (规则决策只在新流首包做)。
        let fast_tx = {
            let map = self.flows.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).map(|f| f.tx.clone())
        };
        if let Some(tx) = fast_tx {
            let _ = tx.try_send((src, dst, payload.to_vec()));
            return;
        }

        // 新流首包: 锁外执行规则判定 (恒取当前引擎, [TUN-01])。
        let engine = self.engine.load_full();
        let fake_domain = engine.fake_ip_reverse(&dst.ip());

        // 规则拦截 (Block / Reject): 立即回送 ICMP Port Unreachable 并丢弃
        if crate::direct::should_block(fake_domain.as_deref(), Some(dst.ip())) {
            if let Some(icmp) = build_icmp_port_unreachable(raw_pkt) {
                stack.write_raw(&icmp);
            }
            debug!("[TUN-UDP] 规则拦截: 阻断 UDP {} → {}", src, dst);
            return;
        }

        // 屏蔽海外 QUIC (UDP 443): 仅对海外/代理连接回送 ICMP Port Unreachable, 促使客户端 Cronet/OkHttp 瞬间降级到 HTTP/2 TCP 隧道;
        // 国内直连 (如国内视频、腾讯、阿里等 QUIC) 正常放行直连传输。
        // 仅拦截真正的 QUIC Initial 首包 (is_quic_initial 精确识别), 避免误伤监听 UDP 443 的 WireGuard 等非 QUIC 协议。
        if dst.port() == 443 && crate::direct::is_block_quic() && is_quic_initial(payload) {
            let is_direct = crate::direct::should_direct(fake_domain.as_deref(), Some(dst.ip()));
            if !is_direct {
                if let Some(icmp) = build_icmp_port_unreachable(raw_pkt) {
                    stack.write_raw(&icmp);
                }
                debug!("[TUN-UDP] 屏蔽海外 QUIC: 拦截 {} → {} (回送 ICMP Port Unreachable), 触发即时 HTTP/2 降级", src, dst);
                return;
            }
        }

        // 放行 → 重新加锁建流: 二次检查 (并发首包可能已建则复用), 未建则新建。
        let mut map = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        // 流数到上限且确为新流: 先显式释放锁, 再回送 ICMP Port Unreachable 通知客户端
        // 立即回落 TCP (取代静默丢包黑洞; 持锁跨 write_raw 会拉长临界区, 故先 drop)。
        if map.get(&key).is_none() && map.len() >= MAX_FLOWS {
            drop(map);
            debug!(
                "[TUN-UDP] 流数到上限 {}, 回送 ICMP Port Unreachable 触发快速回落 TCP",
                MAX_FLOWS
            );
            if let Some(icmp) = build_icmp_port_unreachable(raw_pkt) {
                stack.write_raw(&icmp);
            }
            return;
        }
        let tx = match map.get(&key) {
            Some(f) => f.tx.clone(),
            None => {
                // 上限已在上方同锁内检查过, 此处可安全建流。
                let (tx, rx) = tokio::sync::mpsc::channel::<(SocketAddr, SocketAddr, Vec<u8>)>(256);
                let flow = Arc::new(UdpFlow { tx: tx.clone() });
                map.insert(key, flow);
                GLOBAL_FLOW_COUNT.store(map.len(), std::sync::atomic::Ordering::Relaxed);
                let stack = Arc::clone(&stack);
                let eng = self.engine.load_full();
                tokio::spawn(async move {
                    udp_flow_relay(stack, eng, key, rx).await;
                });
                tx
            }
        };
        // 锁外投递, 避免持锁跨 try_send。
        drop(map);
        let _ = tx.try_send((src, dst, payload.to_vec()));
    }

    /// 释放流并同步更新计数 (RAII 自动清理，杜绝 FD / 内存泄露)
    pub fn remove_flow(&self, key: &FlowKey) {
        let mut map = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
        GLOBAL_FLOW_COUNT.store(map.len(), std::sync::atomic::Ordering::Relaxed);
    }
}

/// 全局 UDP 流数 (流量监测用; 由 TunStack 启动时注册)。
static GLOBAL_FLOW_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 流量监测读取 (JNI)。
pub fn flow_count_global() -> usize {
    GLOBAL_FLOW_COUNT.load(std::sync::atomic::Ordering::Relaxed)
}

struct FlowGuard {
    stack: Arc<TunStack>,
    key: FlowKey,
}
impl Drop for FlowGuard {
    fn drop(&mut self) {
        self.stack.udp.remove_flow(&self.key);
    }
}

/// 单流的双向中继。
async fn udp_flow_relay(
    stack: Arc<TunStack>,
    engine: Arc<Engine>,
    key: FlowKey,
    mut rx: tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>,
) {
    let _guard = FlowGuard {
        stack: stack.clone(),
        key,
    };
    let flow_id = NEXT_FLOW_ID.fetch_add(1, Ordering::Relaxed);

    // 复合分流规则决策 (含可选策略指定出口节点/地区优选组)
    let reverse_domain = engine.fake_ip_reverse(&key.dst);
    let (action, source, matched_rule, target_node) = crate::direct::route_decision_full(
        reverse_domain.as_deref(),
        Some(key.dst),
        Some(key.dst_port),
        Some("udp"),
    );

    if action == crate::direct::RuleAction::Block {
        let target_str = reverse_domain
            .as_deref()
            .map(|d| d.to_string())
            .unwrap_or_else(|| format!("{}:{}", key.dst, key.dst_port));
        let (cid, _, _, _) = crate::monitor::record_conn_start_with_app(
            "UDP",
            &target_str,
            &key.dst.to_string(),
            &matched_rule,
            "BLOCK",
            None,
        );
        let s_ip = key.src;
        let s_port = key.src_port;
        let d_ip = key.dst;
        let d_port = key.dst_port;
        tokio::task::spawn_blocking(move || {
            if let Some(pkg) = crate::attribution::resolve_package(17, s_ip, s_port, d_ip, d_port) {
                crate::monitor::update_conn_app(cid, pkg);
            }
        });
        crate::monitor::record_conn_close(cid, 0, 0, "Blocked");
        return;
    }

    if action == crate::direct::RuleAction::Direct {
        match udp_flow_direct(
            stack.clone(),
            engine.clone(),
            key,
            reverse_domain.clone(),
            rx,
            matched_rule.clone(),
            source,
        )
        .await
        {
            // 直连路径已处理完毕 (或已明确丢弃)
            None => return,
            // 直连不可用 (防泄露门控拦截 / 方案D 判定为非国内 IP): 接回代理路径继续
            Some(returned_rx) => rx = returned_rx,
        }
    }

    // ── WG 握手直连探测预检 (仅 Default+Proxy+裸 IP; 严格尊重 Block/用户规则/Global Mode/Fake-IP) ──
    // 首包先从 rx 取出: 若是标准 WireGuard Handshake Initiation, 先尝试直连探测
    // (修复 tui-android wireproxy 的 WG 握手包默认命中 UDP 代理路径后, 服务端/链路
    // 不支持时首下行超时无法握手的问题); 否则缓存入 `prefetched`, 代理路径优先消费,
    // 确保首包不丢。
    let mut prefetched: VecDeque<(SocketAddr, SocketAddr, Vec<u8>)> = VecDeque::new();
    if action == crate::direct::RuleAction::Proxy
        && source == crate::direct::DecisionSource::Default
        && !engine.is_fake_ip(&key.dst)
    {
        let first_pkt = match tokio::time::timeout(UDP_IDLE, rx.recv()).await {
            Ok(Some(v)) => v,
            // 通道关闭或长时间无包: 无可转发, 直接退出 (FlowGuard 清理流表槽位)。
            _ => return,
        };
        if should_try_wireguard_direct_probe(action, source, false, &first_pkt.2) {
            match try_wireguard_direct_flow(stack.clone(), key, first_pkt, rx).await {
                // 直连已接管整个流 (探测成功并中继完毕, 或 rx 已关闭)
                None => return,
                // 探测失败: 回落代理路径, 探测期缓存的包需经代理补发。
                Some((buffered, returned_rx)) => {
                    rx = returned_rx;
                    prefetched.extend(buffered);
                }
            }
        } else {
            // 非 WG 首包: 缓存, 代理路径优先消费。
            prefetched.push_back(first_pkt);
        }
    }

    // 取出站节点池 (未指定/回落走默认主池; 指定单节点或 group:<名> 走懒加载轻量副池)
    let (pool, exit_label) = match engine.resolve_outbound_pool(target_node.as_deref()) {
        Some(res) => res,
        None => return,
    };
    let pool = &pool;

    // 目标描述: fake-IP → 域名 (ATYP=0x03); 否则裸 IP
    let (target_domain, target_ip) = if let Some(domain) = engine.fake_ip_reverse(&key.dst) {
        (Some(domain), None)
    } else {
        (None, Some(key.dst))
    };
    let target_display = if let Some(d) = &target_domain {
        format!("{}:{}", d, key.dst_port)
    } else {
        format!("{}:{}", key.dst, key.dst_port)
    };
    let resolved_str = if engine.is_fake_ip(&key.dst) {
        "远程代理解析 (Fake-IP)".to_string()
    } else if let Some(ip) = target_ip {
        ip.to_string()
    } else {
        key.dst.to_string()
    };
    let action_display = match &exit_label {
        Some(lbl) => format!("PROXY ({lbl})"),
        None => "PROXY".to_string(),
    };
    let (cid, conn_up, conn_down, conn_abort) = crate::monitor::record_conn_start_with_app(
        "UDP",
        &target_display,
        &resolved_str,
        &matched_rule,
        &action_display,
        None,
    );
    let s_ip = key.src;
    let s_port = key.src_port;
    let d_ip = key.dst;
    let d_port = key.dst_port;
    tokio::task::spawn_blocking(move || {
        if let Some(pkg) = crate::attribution::resolve_package(17, s_ip, s_port, d_ip, d_port) {
            crate::monitor::update_conn_app(cid, pkg);
        }
    });

    // ── UDP Mux 路径: 多流复用 K 条长命共享隧道 (脱钩 pool_size 限制) ──
    if crate::proxy::udp_mux::udp_mux_enabled() {
        let mtun = match crate::proxy::udp_mux::get_mux_tunnel(pool, &key).await {
            Ok(t) => t,
            Err(e) => {
                debug!("[TUN-UDP] Mirage-MUX 隧道不可用: {e}");
                crate::monitor::record_conn_close(cid, 0, 0, "Mux Connect Failed");
                return;
            }
        };
        let sid = mtun.alloc_sid();
        let (_sid_guard, got_downlink) =
            match mtun.try_register(sid, stack.clone(), key, Some(conn_down.clone())) {
                Some(v) => v,
                None => {
                    debug!("[TUN-UDP] Mirage-MUX 单隧道 sid 到上限, 丢弃 (客户端回落 TCP)");
                    crate::monitor::record_conn_close(cid, 0, 0, "Mux Sid Limit Reached");
                    return;
                }
            };

        debug!(
            "[TUN-UDP] #{} 新 Mux 会话 {} → {} (sid={})",
            flow_id,
            fmt_flow(&key),
            target_display,
            sid
        );

        let shared_tx = mtun.uplink();
        let up_atomic = conn_up.clone();
        let started = std::time::Instant::now();
        let mut sent: u64 = 0;
        let mut close_reason = "Closed";

        loop {
            let to = if got_downlink.load(Ordering::Relaxed) {
                UDP_IDLE
            } else {
                crate::proxy::udp_mux::MUX_FIRST_DOWNLINK.saturating_sub(started.elapsed())
            };
            if to.is_zero() {
                close_reason = "First Downlink Timeout";
                break; // 首下行窗口内无下行 → 快拆释放 sid
            }

            // 优先消费缓存包 (非 WG 首包 / WG 探测回落缓存), 再等 rx 新包。
            let recv_fut = async {
                if let Some(v) = prefetched.pop_front() {
                    Some(v)
                } else {
                    match tokio::time::timeout(to, rx.recv()).await {
                        Ok(Some(v)) => Some(v),
                        _ => None,
                    }
                }
            };
            tokio::select! {
                _ = conn_abort.notified() => {
                    tracing::info!("[TUN-UDP] Mux 会话 #{} 被主动切断", cid);
                    close_reason = "Aborted";
                    break;
                }
                pkt = recv_fut => {
                    let (_src, _dst, payload) = match pkt {
                        Some(v) => v,
                        None => break,
                    };

                    let frame = match &target_domain {
                        Some(d) => crate::proxy::udp_mux::frame_mux_domain(sid, d, key.dst_port, &payload),
                        None => match key.dst {
                            IpAddr::V4(v4) => crate::proxy::udp_mux::frame_mux_ipv4(sid, &v4, key.dst_port, &payload),
                            IpAddr::V6(v6) => crate::proxy::udp_mux::frame_mux_ipv6(sid, &v6, key.dst_port, &payload),
                        },
                    };
                    if let Some(f) = frame {
                        let plen = payload.len() as u64;
                        if shared_tx.send(f).await.is_err() {
                            close_reason = "Uplink Error";
                            break;
                        }
                        sent += plen;
                        up_atomic.fetch_add(plen, Ordering::Relaxed);
                    }
                }
            }
        }

        let recv_bytes = conn_down.load(Ordering::Relaxed);
        crate::monitor::record_conn_close(cid, sent, recv_bytes, close_reason);
        debug!(
            "[TUN-UDP] #{} Mux 会话关闭 (↑{} ↓{}, 原因: {})",
            flow_id,
            human_bytes(sent),
            human_bytes(recv_bytes),
            close_reason
        );
        return;
    }

    // ── 单流独占路径 (Legacy 0x00 模式) ──
    let mut tunnel = match pool.get().await {
        Ok(t) => t,
        Err(e) => {
            debug!("[TUN-UDP] 隧道不可用: {e}");
            crate::monitor::record_conn_close(cid, 0, 0, "Tunnel Pool Empty");
            return;
        }
    };
    let _active_guard = tunnel.get_raw_fd().map(|fd| pool.active_fd_guard(fd));
    if tunnel.writer.send_data(&[0x00]).await.is_err() {
        crate::monitor::record_conn_close(cid, 0, 0, "Handshake Failed");
        return;
    }
    let writer = Arc::new(Mutex::new(tunnel.writer));
    let mut reader = tunnel.reader;

    debug!(
        "[TUN-UDP] #{} 新单流会话 {} → {}",
        flow_id,
        fmt_flow(&key),
        target_domain.as_deref().unwrap_or("")
    );

    // 下行: rx → 封帧 → 隧道 (机会式合帧)
    let dn_writer = writer.clone();
    let up_atomic = conn_up.clone();
    let dn = async move {
        let mut sent: u64 = 0;
        loop {
            // 优先消费缓存包 (非 WG 首包 / WG 探测回落缓存), 再等 rx 新包。
            let (_src, _dst, payload) = match prefetched.pop_front() {
                Some(v) => v,
                None => match tokio::time::timeout(UDP_IDLE, rx.recv()).await {
                    Ok(Some(v)) => v,
                    _ => break,
                },
            };
            let mut batch = match build_frame(&target_domain, target_ip, key.dst_port, &payload) {
                Some(f) => f,
                None => continue,
            };
            // 合帧: 榨干此刻队列 (对齐上游 UPLINK_COALESCE_CAP 思路)
            while batch.len() < 16 * 1024 {
                match rx.try_recv() {
                    Ok((_, _, p2)) => {
                        if let Some(f2) = build_frame(&target_domain, target_ip, key.dst_port, &p2)
                        {
                            batch.extend_from_slice(&f2);
                        }
                    }
                    Err(_) => break,
                }
            }
            if dn_writer.lock().await.send_data(&batch).await.is_err() {
                break;
            }
            let plen = payload.len() as u64;
            sent += plen;
            up_atomic.fetch_add(plen, Ordering::Relaxed);
        }
        sent
    };

    // 上行: 隧道 → 解帧 → 构造回程 IP 包 → 写 TUN
    let down_atomic = conn_down.clone();
    let up = async move {
        let mut acc: Vec<u8> = Vec::new();
        let mut got_downlink = false;
        let mut recv: u64 = 0;
        loop {
            let to = if got_downlink {
                UDP_IDLE
            } else {
                FIRST_DOWNLINK_TIMEOUT
            };
            let chunk = match tokio::time::timeout(to, reader.recv_data()).await {
                Ok(Ok(c)) => c,
                _ => break,
            };
            got_downlink = true;
            acc.extend_from_slice(&chunk);
            // 累积缓冲区硬上限 ([TUN-16]): 畸形帧风暴导致始终解不出完整帧时封顶拆流, 防 OOM。
            if acc.len() > MAX_UDP_ACC_BYTES {
                warn!(
                    "[TUN-UDP] 回程累积缓冲超过 {} 字节 (疑似畸形帧风暴), 断开本流防 OOM",
                    MAX_UDP_ACC_BYTES
                );
                break;
            }
            while let Some((payload, consumed)) = parse_udp_frame_payload(&acc) {
                acc.drain(..consumed);
                if !payload.is_empty() {
                    // 回程: src = 原目标, dst = 原客户端 (关键: 必须让客户端以为
                    // 回包来自它连的那个地址)
                    let reply_src = SocketAddr::new(key.dst, key.dst_port);
                    let reply_dst = SocketAddr::new(key.src, key.src_port);
                    if let Some(pkt) = build_reply_ip(reply_src, reply_dst, &payload) {
                        stack.write_raw(&pkt);
                    }
                    let plen = payload.len() as u64;
                    recv += plen;
                    down_atomic.fetch_add(plen, Ordering::Relaxed);
                }
            }
        }
        recv
    };

    let (sent, recv, close_reason) = tokio::select! {
        _ = conn_abort.notified() => {
            tracing::info!("[TUN-UDP] 传统单流会话 #{} 被主动切断", cid);
            (conn_up.load(Ordering::Relaxed), conn_down.load(Ordering::Relaxed), "Aborted")
        }
        (s, r) = async { tokio::join!(dn, up) } => {
            (s, r, "Closed")
        }
    };
    crate::monitor::record_conn_close(cid, sent, recv, close_reason);
    debug!(
        "[TUN-UDP] {} 关闭 (↑{} ↓{}, 原因: {})",
        fmt_flow(&key),
        human_bytes(sent),
        human_bytes(recv),
        close_reason
    );
    // 流退出后从表移除 (幂等: 泵侧可能已重建同 key 流)
    // (表条目由 feed 在 try_send 失败/超时后仍存在 → 由这里清理)
}

fn fmt_flow(key: &FlowKey) -> String {
    format!("{}:{}→{}:{}", key.src, key.src_port, key.dst, key.dst_port)
}

fn build_frame(
    target_domain: &Option<String>,
    target_ip: Option<IpAddr>,
    dst_port: u16,
    payload: &[u8],
) -> Option<Vec<u8>> {
    if let Some(d) = target_domain {
        let dlen = d.len().min(255);
        let body_len = 1 + 1 + dlen + 2 + payload.len();
        if body_len > u16::MAX as usize {
            return None;
        }
        let mut f = Vec::with_capacity(2 + body_len);
        f.extend_from_slice(&(body_len as u16).to_be_bytes());
        f.push(0x03);
        f.push(dlen as u8);
        f.extend_from_slice(&d.as_bytes()[..dlen]);
        f.extend_from_slice(&dst_port.to_be_bytes());
        f.extend_from_slice(payload);
        Some(f)
    } else {
        match target_ip? {
            IpAddr::V4(v4) => {
                let body_len = 1 + 4 + 2 + payload.len();
                if body_len > u16::MAX as usize {
                    return None;
                }
                let mut f = Vec::with_capacity(2 + body_len);
                f.extend_from_slice(&(body_len as u16).to_be_bytes());
                f.push(0x01);
                f.extend_from_slice(&v4.octets());
                f.extend_from_slice(&dst_port.to_be_bytes());
                f.extend_from_slice(payload);
                Some(f)
            }
            IpAddr::V6(v6) => {
                let body_len = 1 + 16 + 2 + payload.len();
                if body_len > u16::MAX as usize {
                    return None;
                }
                let mut f = Vec::with_capacity(2 + body_len);
                f.extend_from_slice(&(body_len as u16).to_be_bytes());
                f.push(0x04);
                f.extend_from_slice(&v6.octets());
                f.extend_from_slice(&dst_port.to_be_bytes());
                f.extend_from_slice(payload);
                Some(f)
            }
        }
    }
}

/// 从累积 buffer 解一帧回程, 返回 (payload, 消费字节数)。与上游 parse_udp_frame_payload 对齐。
fn parse_udp_frame_payload(buf: &[u8]) -> Option<(Vec<u8>, usize)> {
    if buf.len() < 2 {
        return None;
    }
    let flen = u16::from_be_bytes([buf[0], buf[1]]) as usize;
    let total = 2 + flen;
    if buf.len() < total {
        return None;
    }
    let frame = &buf[2..total];
    let empty = (Vec::new(), total);
    if frame.is_empty() {
        return Some(empty);
    }
    let mut off = 1usize;
    match frame[0] {
        0x03 => {
            // 畸形帧防护 ([TUN-03]): 帧长恰为 1 (如字节序列 `00 01 03`) 时 dlen 字节缺失。
            // 原实现 `*frame.get(1)?` 会返回 None, 外层既不消费也不推进, 累积缓冲
            // 被该畸形帧永久堵死 (死锁 + OOM); 改为按空帧消费丢弃, 后续帧继续解析。
            let Some(&dlen_byte) = frame.get(1) else {
                return Some(empty);
            };
            let dlen = dlen_byte as usize;
            off += 1;
            if frame.len() < off + dlen + 2 {
                return Some(empty);
            }
            off += dlen + 2;
        }
        0x01 => {
            if frame.len() < off + 4 + 2 {
                return Some(empty);
            }
            off += 4 + 2;
        }
        0x04 => {
            if frame.len() < off + 16 + 2 {
                return Some(empty);
            }
            off += 16 + 2;
        }
        _ => return Some(empty),
    }
    if off > frame.len() {
        return Some(empty);
    }
    Some((frame[off..].to_vec(), total))
}

// ── 回程 IP 包构造 (v4/v6 + UDP 校验和) ────────────────────────────────────

fn build_reply_ip(src: SocketAddr, dst: SocketAddr, payload: &[u8]) -> Option<Vec<u8>> {
    match (src, dst) {
        (SocketAddr::V4(s), SocketAddr::V4(d)) => build_ipv4_udp(s, d, payload),
        (SocketAddr::V6(s), SocketAddr::V6(d)) => build_ipv6_udp(s, d, payload),
        _ => None, // v4↔v6 不混 (回程与请求同族)
    }
}

/// 公开包装 (DNS 应答 / ICMP 反射用)。
pub fn build_reply_ip_public(src: SocketAddr, dst: SocketAddr, payload: &[u8]) -> Option<Vec<u8>> {
    build_reply_ip(src, dst, payload)
}

pub fn checksum_public(data: &[u8]) -> u16 {
    checksum(data)
}

fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    // as_chunks 而非 chunks_exact(2): 块大小是常量, 直接拿到 &[[u8; 2]] 与余数,
    // 省掉迭代器的长度检查 (clippy::chunks_exact_to_as_chunks)
    let (pairs, rest) = data.as_chunks::<2>();
    for c in pairs {
        sum += u16::from_be_bytes(*c) as u32;
    }
    if let [b] = rest {
        sum += (*b as u32) << 8;
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// UDP 校验和零值映射 (RFC 768 / RFC 8200 §8.1): 校验和计算结果为 `0x0000` 时
/// 必须按 `0xFFFF` 发送 (0 表示"未计算校验和"); IPv6 下内核会静默丢弃零校验和
/// 的 UDP 包。此处统一映射。
#[inline]
fn udp_checksum_nonzero(data: &[u8]) -> u16 {
    match checksum(data) {
        0 => 0xFFFF,
        c => c,
    }
}

fn build_ipv4_udp(
    src: std::net::SocketAddrV4,
    dst: std::net::SocketAddrV4,
    payload: &[u8],
) -> Option<Vec<u8>> {
    // 长度边界 ([TUN-16]): IPv4 UDP 载荷上限 = 65535 - 20 (IP 头) - 8 (UDP 头)。
    // 超限直接拒绝, 消除 `as u16` 截断回绕生成 total_len 缩短的畸形包。
    if payload.len() > 65_507 {
        return None;
    }
    let udp_len = 8 + payload.len();
    let total_len = 20 + udp_len;
    let mut pkt = vec![0u8; total_len];

    // IP 头
    pkt[0] = 0x45;
    pkt[1] = 0x00; // DSCP/ECN
    pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    pkt[4..6].copy_from_slice(&0u16.to_be_bytes()); // ID
    pkt[6..8].copy_from_slice(&0u16.to_be_bytes()); // flags/frag
    pkt[8] = 64; // TTL
    pkt[9] = 17; // UDP
                 // ⚠️ IPv4 头布局: offset 12-15 = **源地址**, 16-19 = **目的地址**
                 // (早期写反导致应答包地址颠倒, 回程永远到不了客户端 —— 见 tcpdump 抓包)
    pkt[12..16].copy_from_slice(&src.ip().octets());
    pkt[16..20].copy_from_slice(&dst.ip().octets());
    let ip_csum = checksum(&pkt[0..20]);
    pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

    // UDP 头
    let u = &mut pkt[20..];
    u[0..2].copy_from_slice(&src.port().to_be_bytes());
    u[2..4].copy_from_slice(&dst.port().to_be_bytes());
    u[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    u[6..8].copy_from_slice(&[0, 0]); // checksum 占位
    u[8..].copy_from_slice(payload);

    // UDP 校验和 (伪头: src IP + dst IP + 0 + proto + udp len)
    let mut pseudo = Vec::with_capacity(12 + udp_len);
    pseudo.extend_from_slice(&src.ip().octets());
    pseudo.extend_from_slice(&dst.ip().octets());
    pseudo.push(0);
    pseudo.push(17);
    pseudo.extend_from_slice(&(udp_len as u16).to_be_bytes());
    pseudo.extend_from_slice(&u[..udp_len]);
    let csum = udp_checksum_nonzero(&pseudo);
    pkt[20 + 6..20 + 8].copy_from_slice(&csum.to_be_bytes());
    Some(pkt)
}

fn build_ipv6_udp(
    src: std::net::SocketAddrV6,
    dst: std::net::SocketAddrV6,
    payload: &[u8],
) -> Option<Vec<u8>> {
    // 长度边界 ([TUN-16]): IPv6 UDP 载荷上限 = 65535 - 8 (UDP 头)。
    if payload.len() > 65_527 {
        return None;
    }
    let udp_len = 8 + payload.len();
    let total_len = 40 + udp_len;
    let mut pkt = vec![0u8; total_len];

    // IPv6 头
    pkt[0] = 0x60;
    pkt[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    pkt[6] = 17; // next header UDP
    pkt[7] = 64; // hop limit
                 // IPv6 头布局: offset 8-23 = **源地址**, 24-39 = **目的地址**
    pkt[8..24].copy_from_slice(&src.ip().octets());
    pkt[24..40].copy_from_slice(&dst.ip().octets());

    // UDP 头
    let u = &mut pkt[40..];
    u[0..2].copy_from_slice(&src.port().to_be_bytes());
    u[2..4].copy_from_slice(&dst.port().to_be_bytes());
    u[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    u[6..8].copy_from_slice(&[0, 0]);
    u[8..].copy_from_slice(payload);

    // UDP 校验和 (IPv6 伪头: src + dst + udp len + 3×0 + next header)
    let mut pseudo = Vec::with_capacity(40 + udp_len);
    pseudo.extend_from_slice(&src.ip().octets());
    pseudo.extend_from_slice(&dst.ip().octets());
    pseudo.extend_from_slice(&(udp_len as u32).to_be_bytes());
    pseudo.extend_from_slice(&[0u8, 0, 0, 17]);
    pseudo.extend_from_slice(&u[..udp_len]);
    let csum = udp_checksum_nonzero(&pseudo);
    pkt[40 + 6..40 + 8].copy_from_slice(&csum.to_be_bytes());
    Some(pkt)
}

/// 构造 ICMP Port Unreachable (Type 3, Code 3) 数据报, 回送给发送者 (触发客户端 QUIC 瞬间降级到 TCP HTTP/2)
pub fn build_icmp_port_unreachable(orig_pkt: &[u8]) -> Option<Vec<u8>> {
    if orig_pkt.len() < 28 {
        return None;
    }
    match orig_pkt[0] >> 4 {
        4 => {
            // IPv4: IP header (20B) + ICMP header (8B) + original IP header (20B) + original 8 bytes payload (8B)
            let orig_ip_header_len = ((orig_pkt[0] & 0x0F) * 4) as usize;
            if orig_pkt.len() < orig_ip_header_len + 8 {
                return None;
            }
            let orig_src = [orig_pkt[12], orig_pkt[13], orig_pkt[14], orig_pkt[15]];
            let orig_dst = [orig_pkt[16], orig_pkt[17], orig_pkt[18], orig_pkt[19]];

            let icmp_payload_len = (orig_ip_header_len + 8).min(orig_pkt.len());
            let total_len = 20 + 8 + icmp_payload_len;
            let mut pkt = vec![0u8; total_len];

            // Outer IPv4 Header
            pkt[0] = 0x45;
            pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
            pkt[8] = 64; // TTL
            pkt[9] = 1; // Protocol: ICMP (1)
            pkt[12..16].copy_from_slice(&orig_dst); // Src = original Dst
            pkt[16..20].copy_from_slice(&orig_src); // Dst = original Src
            let ip_csum = checksum(&pkt[0..20]);
            pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

            // ICMP Header (Type 3: Destination Unreachable, Code 3: Port Unreachable)
            pkt[20] = 3;
            pkt[21] = 3;
            // 22..24 checksum (computed below)
            // 24..28 unused (0)

            // ICMP Payload: copy original IP header + first 8 bytes of original datagram
            pkt[28..28 + icmp_payload_len].copy_from_slice(&orig_pkt[..icmp_payload_len]);

            let icmp_csum = checksum(&pkt[20..]);
            pkt[22..24].copy_from_slice(&icmp_csum.to_be_bytes());

            Some(pkt)
        }
        6 => {
            // IPv6: IPv6 header (40B) + ICMPv6 header (8B) + original datagram (up to 1232B)
            if orig_pkt.len() < 40 + 8 {
                return None;
            }
            let orig_src = &orig_pkt[8..24];
            let orig_dst = &orig_pkt[24..40];

            let icmp_payload_len = orig_pkt.len().min(1232);
            let icmp_msg_len = 8 + icmp_payload_len;
            let total_len = 40 + icmp_msg_len;
            let mut pkt = vec![0u8; total_len];

            // Outer IPv6 Header
            pkt[0] = 0x60;
            pkt[4..6].copy_from_slice(&(icmp_msg_len as u16).to_be_bytes());
            pkt[6] = 58; // Next Header: ICMPv6 (58)
            pkt[7] = 64; // Hop Limit
            pkt[8..24].copy_from_slice(orig_dst); // Src = original Dst
            pkt[24..40].copy_from_slice(orig_src); // Dst = original Src

            // ICMPv6 Header (Type 1: Destination Unreachable, Code 4: Port Unreachable)
            pkt[40] = 1;
            pkt[41] = 4;
            // 42..44 checksum
            // 44..48 unused (0)

            // ICMPv6 Payload
            pkt[48..48 + icmp_payload_len].copy_from_slice(&orig_pkt[..icmp_payload_len]);

            // ICMPv6 Checksum (IPv6 Pseudo-header)
            let mut pseudo = Vec::with_capacity(40 + icmp_msg_len);
            pseudo.extend_from_slice(orig_dst);
            pseudo.extend_from_slice(orig_src);
            pseudo.extend_from_slice(&(icmp_msg_len as u32).to_be_bytes());
            pseudo.extend_from_slice(&[0u8, 0, 0, 58]);
            pseudo.extend_from_slice(&pkt[40..]);
            let icmp_csum = checksum(&pseudo);
            pkt[42..44].copy_from_slice(&icmp_csum.to_be_bytes());

            Some(pkt)
        }
        _ => None,
    }
}

// ── 入站 UDP 数据报解析 (泵线程调用) ────────────────────────────────────────

/// 解析一个 TUN 数据报的 (src, dst, payload); 非 UDP 返回 None。
pub fn parse_udp_datagram(pkt: &[u8]) -> Option<(SocketAddr, SocketAddr, &[u8])> {
    if pkt.is_empty() {
        return None;
    }
    match pkt[0] >> 4 {
        4 => {
            let ip = Ipv4Packet::new_checked(pkt).ok()?;
            if ip.next_header() != IpProtocol::Udp {
                return None;
            }
            let udp = UdpPacket::new_checked(ip.payload()).ok()?;
            let src = SocketAddr::new(IpAddr::V4(ip.src_addr()), udp.src_port());
            let dst = SocketAddr::new(IpAddr::V4(ip.dst_addr()), udp.dst_port());
            Some((src, dst, udp.payload()))
        }
        6 => {
            let ip = Ipv6Packet::new_checked(pkt).ok()?;
            if ip.next_header() != IpProtocol::Udp {
                return None;
            }
            let udp = UdpPacket::new_checked(ip.payload()).ok()?;
            let src = SocketAddr::new(IpAddr::V6(ip.src_addr()), udp.src_port());
            let dst = SocketAddr::new(IpAddr::V6(ip.dst_addr()), udp.dst_port());
            Some((src, dst, udp.payload()))
        }
        _ => None,
    }
}

/// 精确识别 QUIC Initial 首包 (零误伤 UDP 443 上的 WireGuard 等非 QUIC 协议):
/// RFC 9000 §14.1 要求客户端 Initial 数据报填充至 ≥ 1200B, 而 WireGuard 握手首包
/// 恒为 148B; Long Header (0x80) + Fixed Bit (0x40) 要求排除 WireGuard Type 1–4
/// (首字节 1..=4, 高两位恒为 0)。再按版本号 (v1/v2/draft/GREASE) 校验包类型与
/// DCID/SCID 长度合法性 (RFC 9000 §17.2: CID 最大 20B)。
pub(crate) fn is_quic_initial(payload: &[u8]) -> bool {
    // RFC 9000 §14.1: 客户端 QUIC Initial 数据报必须填充至 ≥ 1200B。
    if payload.len() < 1200 {
        return false;
    }
    let b0 = payload[0];
    // Long Header (0x80) 与 Fixed Bit (0x40) 必须同为 1。
    if (b0 & 0xC0) != 0xC0 {
        return false;
    }
    let ver = u32::from_be_bytes([payload[1], payload[2], payload[3], payload[4]]);
    let pkt_type = (b0 & 0x30) >> 4;
    match ver {
        // QUIC v1 (RFC 9000 §17.2): pkt_type 0 = Initial。
        0x0000_0001 => {
            if pkt_type != 0 {
                return false;
            }
        }
        // QUIC v2 (RFC 9369 §3.2): pkt_type 1 = Initial。
        0x6B33_43CF => {
            if pkt_type != 1 {
                return false;
            }
        }
        // IETF draft 版本 (如 draft-29): 按 v1 规则 pkt_type 0 = Initial。
        v if (v & 0xFFFF_FF00) == 0xFF00_0000 => {
            if pkt_type != 0 {
                return false;
            }
        }
        // GREASE 版本 (RFC 9000 §15): 放行。
        v if (v & 0x0F0F_0F0F) == 0x0A0A_0A0A => {}
        // 其他版本号一律拒绝。
        _ => return false,
    }
    // DCID/SCID 长度合法且不越界 (RFC 9000 §17.2: 最大 20B)。
    let dcid_len = payload[5] as usize;
    if dcid_len > 20 || 6 + dcid_len >= payload.len() {
        return false;
    }
    let scid_len = payload[6 + dcid_len] as usize;
    if scid_len > 20 || 7 + dcid_len + scid_len > payload.len() {
        return false;
    }
    true
}

/// WireGuard Handshake Initiation (Type 1) 精确识别: 消息类型 `0x01` + 3 保留字节恒零,
/// 总长恰为 148B (wireguard-go / wireproxy 发起连接时发送的标准 WG 握手首包)。
/// 用于精准识别裸 IP WG 流, 避免误判 QUIC/DTLS 等其他协议。
pub(crate) fn is_wireguard_handshake_initiation(payload: &[u8]) -> bool {
    payload.len() == 148 && payload[..4] == [0x01, 0x00, 0x00, 0x00]
}

/// WireGuard 握手回包识别: Type 2 (92B, `0x02`+3 保留字节零) 或
/// Type 3 Cookie Reply (64B, `0x03`+3 保留字节零)。仅这两类视为合法直连探测回包。
pub(crate) fn is_wireguard_handshake_reply(payload: &[u8]) -> bool {
    (payload.len() == 92 && payload[..4] == [0x02, 0x00, 0x00, 0x00])
        || (payload.len() == 64 && payload[..4] == [0x03, 0x00, 0x00, 0x00])
}

/// 是否尝试 WireGuard 直连探测: 仅当同时满足——
/// ① 默认规则决策走代理 (`DecisionSource::Default`, 非用户 Rule / GlobalMode);
/// ② 目标非 Fake-IP (裸 IP 端点, 避免对域名做直连探测造成 DNS 泄露);
/// ③ 首包为标准 WireGuard Handshake Initiation (Type 1)。
/// Block / 用户自定义规则 / Global Proxy 模式均严格尊重, 不探测。
pub(crate) fn should_try_wireguard_direct_probe(
    action: crate::direct::RuleAction,
    source: crate::direct::DecisionSource,
    is_fake_ip: bool,
    first_payload: &[u8],
) -> bool {
    action == crate::direct::RuleAction::Proxy
        && source == crate::direct::DecisionSource::Default
        && !is_fake_ip
        && is_wireguard_handshake_initiation(first_payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造 QUIC Initial 首包: b0 含 Long Header + Fixed Bit, 4B 大端版本号, DCID/SCID。
    fn quic_initial_pkt(b0: u8, ver: u32, dcid_len: usize, scid_len: usize) -> Vec<u8> {
        let mut p = vec![0u8; 1200];
        p[0] = b0;
        p[1..5].copy_from_slice(&ver.to_be_bytes());
        p[5] = dcid_len as u8;
        p[6 + dcid_len] = scid_len as u8;
        p
    }

    #[test]
    fn test_is_quic_initial_matches_quic_and_ignores_wireguard() {
        // QUIC v1 Initial → true
        assert!(is_quic_initial(&quic_initial_pkt(0xC0, 0x0000_0001, 8, 8)));
        // QUIC v2 Initial → true (RFC 9369 §3.2: pkt_type=1)
        assert!(is_quic_initial(&quic_initial_pkt(0xD0, 0x6B33_43CF, 8, 0)));
        // QUIC draft-29 (GREASE 前缀版本段) Initial → true
        assert!(is_quic_initial(&quic_initial_pkt(0xC0, 0xFF00_001D, 8, 0)));
        // QUIC GREASE 版本 (RFC 9000 §15) → 放行
        assert!(is_quic_initial(&quic_initial_pkt(0xC0, 0x1A2A_3A4A, 8, 0)));

        // WireGuard Handshake Initiation (148B, Type 1) → false
        let mut wg_hs = vec![0u8; 148];
        wg_hs[0] = 0x01;
        assert!(!is_quic_initial(&wg_hs));
        // WireGuard Transport Data (1280B, Type 4, 头部像 QUIC 也不放行) → false
        let mut wg_td = vec![0u8; 1280];
        wg_td[0] = 0x04;
        wg_td[1..5].copy_from_slice(&1u32.to_be_bytes());
        assert!(!is_quic_initial(&wg_td));
        // 短包 (< 1200B) 哪怕头部像 QUIC v1 Initial → false
        let mut short = quic_initial_pkt(0xC0, 0x0000_0001, 8, 8);
        short.truncate(1199);
        assert!(!is_quic_initial(&short));
        // DCID > 20 → false
        assert!(!is_quic_initial(&quic_initial_pkt(
            0xC0,
            0x0000_0001,
            21,
            0
        )));
    }

    /// 构造一个标准 DNS 查询 IP 包 (IPv4, 从 10.99.0.2:53421 到 198.18.0.1:53)
    fn dns_query_pkt() -> Vec<u8> {
        // DNS payload: ID=0x1234, flags=0x0100(RD), 1 question, qname www.google.com, type A, class IN
        let mut q = vec![0x12, 0x34, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
        for label in ["www", "google", "com"] {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.extend_from_slice(&[0, 0, 1, 0, 1]); // root + A + IN
                                               // IP 头 + UDP 头
        let udp_len = 8 + q.len();
        let total = 20 + udp_len;
        let mut p = vec![0u8; total];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        p[8] = 64;
        p[9] = 17;
        p[12..16].copy_from_slice(&[10, 99, 0, 2]);
        p[16..20].copy_from_slice(&[198, 18, 0, 1]);
        let u = &mut p[20..];
        u[0..2].copy_from_slice(&53421u16.to_be_bytes());
        u[2..4].copy_from_slice(&53u16.to_be_bytes());
        u[4..6].copy_from_slice(&(udp_len as u16).to_be_bytes());
        u[8..].copy_from_slice(&q);
        p
    }

    #[test]
    fn parses_udp_datagram() {
        let pkt = dns_query_pkt();
        let parsed = parse_udp_datagram(&pkt);
        assert!(parsed.is_some(), "应能解析出 UDP 数据报");
        let (src, dst, payload) = parsed.unwrap();
        assert_eq!(src, "10.99.0.2:53421".parse::<SocketAddr>().unwrap());
        assert_eq!(dst, "198.18.0.1:53".parse::<SocketAddr>().unwrap());
        assert!(payload.len() > 12);
    }

    #[test]
    fn reply_ip_checksums() {
        // 回程包校验和必须能通过 smoltcp 解析 (不报错)
        let pkt = dns_query_pkt();
        let (src, dst, payload) = parse_udp_datagram(&pkt).unwrap();
        // 回程: from dst to src
        let reply = build_reply_ip_public(dst, src, payload).unwrap();
        let ip = smoltcp::wire::Ipv4Packet::new_checked(&reply);
        assert!(ip.is_ok(), "回程 IP 包应合法: {ip:?}");
        // UDP 校验和由 smoltcp 的 UdpPacket::new_checked 校验 (需要 checksum feature)
        let udp = smoltcp::wire::UdpPacket::new_checked(ip.unwrap().payload());
        assert!(udp.is_ok(), "回程 UDP 校验和应合法: {udp:?}");
    }

    #[test]
    fn reply_ip_header_direction() {
        // 回归: IP 头 12-15 = 源, 16-19 = 目的 (早前写反导致回程包地址颠倒)
        let src: std::net::SocketAddrV4 = "198.19.0.53:53".parse().unwrap();
        let dst: std::net::SocketAddrV4 = "198.18.0.1:39261".parse().unwrap();
        let pkt = build_ipv4_udp(src, dst, b"x").expect("合法长度载荷应能构造回程 IPv4 包");
        assert_eq!(&pkt[12..16], &[198, 19, 0, 53], "12-15 应是源地址");
        assert_eq!(&pkt[16..20], &[198, 18, 0, 1], "16-19 应是目的地址");
        assert_eq!(&pkt[20..22], &[0, 53], "UDP 源端口");
        assert_eq!(&pkt[22..24], &[153, 93], "UDP 目的端口 (39261)");
    }

    /// 回归 [TUN-03]: 畸形完整帧 `00 01 03` (flen=1, 0x03 分支缺 dlen 字节)
    /// 必须按空帧消费丢弃, 后续合法帧仍能继续解析 (原实现 `?` 返回 None
    /// 导致外层永不 drain, 累积缓冲被永久堵死 → 死锁 + OOM)。
    #[test]
    fn parse_udp_frame_consumes_truncated_domain_frame() {
        let mut stream: Vec<u8> = vec![0x00, 0x01, 0x03];
        // 紧随其后的合法帧 (ATYP=0x01 IPv4 + 2B port + 2B payload):
        // flen = 1 (ATYP) + 4 (IPv4) + 2 (port) + 2 (payload) = 9
        stream.extend_from_slice(&[0x00, 0x09]);
        stream.push(0x01);
        stream.extend_from_slice(&[203, 0, 113, 1]); // 203.0.113.1 (RFC 5737 TEST-NET-3)
        stream.extend_from_slice(&53u16.to_be_bytes());
        stream.extend_from_slice(b"hi");

        let (payload, consumed) = parse_udp_frame_payload(&stream)
            .expect("畸形完整帧必须被消费丢弃, 不得返回 None (否则永久堵死 acc)");
        assert_eq!(consumed, 3);
        assert!(payload.is_empty());

        // 模拟外层 drain(..consumed) 后, 后续合法帧必须能继续解析。
        let rest = stream.split_off(consumed);
        let (payload, consumed2) =
            parse_udp_frame_payload(&rest).expect("消费畸形帧后应能继续解析后续合法帧");
        assert_eq!(payload, b"hi");
        assert_eq!(consumed2, 2 + 9);
    }

    /// 回归 [TUN-16]: 回程 payload 超出 IPv4/IPv6 UDP 上限必须返回 None,
    /// 消除 `as u16` 截断回绕生成 total_len 缩短的畸形包。
    #[test]
    fn build_reply_ip_rejects_oversized_payload() {
        let src: SocketAddr = "198.51.100.1:443".parse().unwrap();
        let dst: SocketAddr = "203.0.113.2:53421".parse().unwrap();
        // IPv4 载荷上限 = 65535 - 20 (IP 头) - 8 (UDP 头) = 65507
        assert!(
            build_reply_ip(src, dst, &vec![0u8; 65_507]).is_some(),
            "恰好到上限应能构造"
        );
        assert!(
            build_reply_ip(src, dst, &vec![0u8; 65_508]).is_none(),
            "超限 1 字节必须拒绝 (防 u16 截断回绕)"
        );
        // IPv6 载荷上限 = 65535 - 8 (UDP 头) = 65527
        let src6: SocketAddr = "[2001:db8::1]:443".parse().unwrap();
        let dst6: SocketAddr = "[2001:db8::2]:53421".parse().unwrap();
        assert!(build_reply_ip(src6, dst6, &vec![0u8; 65_527]).is_some());
        assert!(build_reply_ip(src6, dst6, &vec![0u8; 65_528]).is_none());
    }

    /// 回归 [TUN-01]: UdpEngine 与 TunStack 共享同一个 ArcSwap<Engine> 槽位,
    /// 热切换引擎后 load_full() 必须读到新引擎。
    #[tokio::test]
    async fn udp_engine_sees_engine_swapped_via_shared_arcswap() {
        // 仅使用 RFC 5737 保留地址, 不涉及任何真实端点。
        let node = |server: &str, tag: &str| crate::engine::NodeInfo {
            tag: tag.to_string(),
            server: server.to_string(),
            server_port: 8443,
            password: "test".to_string(),
            sni: "example.com".to_string(),
            pool_size: 4,
            pfs: false,
            udp_mux: None,
        };
        let e1 = Engine::new(&node("198.51.100.1", "proxy-test-a")).unwrap();
        let e2 = Engine::new(&node("203.0.113.1", "proxy-test-b")).unwrap();
        let slot = Arc::new(arc_swap::ArcSwap::from(Arc::clone(&e1)));
        let udp = UdpEngine::new(Arc::clone(&slot));
        assert!(
            Arc::ptr_eq(&udp.engine.load_full(), &e1),
            "初始状态应读到引擎 1"
        );
        // 模拟 TunStack::swap_engine 热切换
        slot.swap(Arc::clone(&e2));
        assert!(
            Arc::ptr_eq(&udp.engine.load_full(), &e2),
            "热切换后 UdpEngine 必须读到新引擎"
        );
    }

    #[test]
    fn test_max_flows_raised_and_icmp_unreachable_generated() {
        // 上限提升: 长时间使用后国内 QUIC 不再轻易占满槽位
        assert_eq!(MAX_FLOWS, 512, "并发 UDP 流上限应为 512");
        // 满流回送 ICMP Port Unreachable: 必须生成合法 IPv4 ICMP Type 3 Code 3
        let pkt = dns_query_pkt();
        let icmp = build_icmp_port_unreachable(&pkt).expect("应能生成 ICMP Port Unreachable");
        assert!(
            icmp.len() >= 56,
            "ICMP 包长度应 >= 56 (20 IP + 8 ICMP + 20 原 IP 头 + 8 原负载)"
        );
        assert_eq!(icmp[0] >> 4, 4, "外层应为 IPv4");
        assert_eq!(icmp[9], 1, "外层协议号应为 ICMP (1)");
        assert_eq!(icmp[20], 3, "ICMP Type 应为 3 (Destination Unreachable)");
        assert_eq!(icmp[21], 3, "ICMP Code 应为 3 (Port Unreachable)");
        // 地址反转: 外层源 = 原目的, 外层目的 = 原源
        assert_eq!(&icmp[12..16], &[198, 18, 0, 1]);
        assert_eq!(&icmp[16..20], &[10, 99, 0, 2]);
    }

    #[tokio::test]
    async fn test_udp_abort_cancels_relay() {
        let (cid, _up, _down, abort) =
            crate::monitor::record_conn_start("UDP", "1.1.1.1:53", "1.1.1.1", "Rule", "PROXY");

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let notified = abort.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let _ = ready_tx.send(());
            tokio::select! {
                _ = &mut notified => true,
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => false,
            }
        });

        // 确保后台任务的 notified 已完成注册并等待中
        ready_rx.await.unwrap();

        // 模拟 UI "断开连接" 操作
        assert!(crate::monitor::close_connection(cid));
        let aborted = handle.await.unwrap();
        assert!(
            aborted,
            "UDP 连接 abort 必须可被 close_connection 立即唤醒并终止"
        );
    }

    #[test]
    fn test_direct_udp_bind_addr_matches_ip_family() {
        // IPv4 目标绑 0.0.0.0:0；IPv6 目标必须绑 [::]:0，否则 IPv6 send_to 报 EINVAL/EAFNOSUPPORT
        assert_eq!(
            direct_udp_bind_addr("198.51.100.1".parse().unwrap()),
            "0.0.0.0:0"
        );
        assert_eq!(
            direct_udp_bind_addr("2001:db8::1".parse().unwrap()),
            "[::]:0"
        );
    }

    #[test]
    fn test_wireguard_handshake_detection() {
        // Type 1 Handshake Initiation: 148B + 首 4 字节 01 00 00 00
        let mut wg1 = vec![0u8; 148];
        wg1[0] = 0x01;
        assert!(is_wireguard_handshake_initiation(&wg1));
        // 长度错误 (147 / 149) → false
        let mut short = wg1.clone();
        short.truncate(147);
        assert!(!is_wireguard_handshake_initiation(&short));
        let mut long = wg1.clone();
        long.push(0);
        assert!(!is_wireguard_handshake_initiation(&long));
        // 保留字节非零 → false
        let mut bad_reserved = wg1.clone();
        bad_reserved[1] = 0xFF;
        assert!(!is_wireguard_handshake_initiation(&bad_reserved));
        // Type 4 Transport Data (1280B) → false
        let mut wg4 = vec![0u8; 1280];
        wg4[0] = 0x04;
        assert!(!is_wireguard_handshake_initiation(&wg4));

        // Type 2 Handshake Response: 92B + 首 4 字节 02 00 00 00
        let mut wg2 = vec![0u8; 92];
        wg2[0] = 0x02;
        assert!(is_wireguard_handshake_reply(&wg2));
        // Type 3 Cookie Reply: 64B + 首 4 字节 03 00 00 00
        let mut wg3 = vec![0u8; 64];
        wg3[0] = 0x03;
        assert!(is_wireguard_handshake_reply(&wg3));
        // 长度错误 → false
        let mut wg2_bad = wg2.clone();
        wg2_bad.truncate(91);
        assert!(!is_wireguard_handshake_reply(&wg2_bad));
        let mut wg3_bad = wg3.clone();
        wg3_bad.truncate(63);
        assert!(!is_wireguard_handshake_reply(&wg3_bad));
        // 保留字节非零 → false
        let mut wg2_bad_reserved = vec![0u8; 92];
        wg2_bad_reserved[0] = 0x02;
        wg2_bad_reserved[3] = 0x01;
        assert!(!is_wireguard_handshake_reply(&wg2_bad_reserved));
        // Type 1 / Type 4 不是回包 → false
        assert!(!is_wireguard_handshake_reply(&wg1));
        assert!(!is_wireguard_handshake_reply(&wg4));

        // QUIC Initial (≥1200B 长头) 不得误判为 WG 握手包
        let quic = quic_initial_pkt(0xC0, 0x0000_0001, 8, 8);
        assert!(!is_wireguard_handshake_initiation(&quic));
        assert!(!is_wireguard_handshake_reply(&quic));
    }

    #[test]
    fn test_should_try_wireguard_direct_probe_boundaries() {
        use crate::direct::{DecisionSource, RuleAction};

        let mut wg1 = vec![0u8; 148];
        wg1[0] = 0x01;

        // Default + Proxy + 裸 IP + WG Type 1 → 探测
        assert!(should_try_wireguard_direct_probe(
            RuleAction::Proxy,
            DecisionSource::Default,
            false,
            &wg1
        ));

        // Global Proxy / 用户规则 / 直连 / 阻断 → 一律不探测
        assert!(!should_try_wireguard_direct_probe(
            RuleAction::Proxy,
            DecisionSource::GlobalMode,
            false,
            &wg1
        ));
        assert!(!should_try_wireguard_direct_probe(
            RuleAction::Proxy,
            DecisionSource::Rule,
            false,
            &wg1
        ));
        assert!(!should_try_wireguard_direct_probe(
            RuleAction::Direct,
            DecisionSource::Default,
            false,
            &wg1
        ));
        assert!(!should_try_wireguard_direct_probe(
            RuleAction::Block,
            DecisionSource::Default,
            false,
            &wg1
        ));
        // Fake-IP 域名 → 一律不探测 (防 DNS 泄露)
        assert!(!should_try_wireguard_direct_probe(
            RuleAction::Proxy,
            DecisionSource::Default,
            true,
            &wg1
        ));
        // 非 WG 载荷 (长度同但头部不符) → 不探测
        let not_wg = vec![0xAAu8; 148];
        assert!(!should_try_wireguard_direct_probe(
            RuleAction::Proxy,
            DecisionSource::Default,
            false,
            &not_wg
        ));
    }

    #[test]
    fn test_udp_checksum_nonzero_maps_zero_to_ffff() {
        // 构造 ones-complement 和恰为 0xFFFF 的输入 → 原始校验和为 0x0000
        assert_eq!(
            checksum(&[0xFF, 0xFF]),
            0x0000,
            "前置: 该输入的原始校验和应为 0"
        );
        // RFC 768 / RFC 8200 §8.1: 0x0000 必须按 0xFFFF 发送
        assert_eq!(udp_checksum_nonzero(&[0xFF, 0xFF]), 0xFFFF);
        // 普通输入 (校验和非零) 保持原值
        assert_eq!(checksum(&[0x00, 0x01]), 0xFFFE);
        assert_eq!(udp_checksum_nonzero(&[0x00, 0x01]), 0xFFFE);
    }

    #[tokio::test]
    async fn test_wireguard_direct_probe_succeeds_and_falls_back() {
        // 全程仅用 127.0.0.1 回环, 不涉及任何真实公网地址。

        // ── 成功路径: 假 WG 服务端在回环上应答 Type 2 握手回包 → 探测返回 Success ──
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 1500];
            if let Ok((n, from)) = server.recv_from(&mut buf).await {
                assert!(
                    is_wireguard_handshake_initiation(&buf[..n]),
                    "假服务端应能识别 WG Type 1 握手首包"
                );
                let mut reply = vec![0u8; 92];
                reply[0] = 0x02; // Type 2 Handshake Response
                server.send_to(&reply, from).await.unwrap();
            }
        });

        let mut wg1 = vec![0u8; 148];
        wg1[0] = 0x01;
        let (_tx, mut rx) = tokio::sync::mpsc::channel::<(SocketAddr, SocketAddr, Vec<u8>)>(4);
        let outcome = wg_direct_probe(
            server_addr,
            direct_udp_bind_addr(server_addr.ip()),
            &wg1,
            &mut rx,
            WG_DIRECT_PROBE_TIMEOUT,
        )
        .await;
        match outcome {
            WgProbeOutcome::Success { reply, .. } => {
                assert_eq!(reply.len(), 92);
                assert!(is_wireguard_handshake_reply(&reply));
            }
            other => panic!("服务端应答 Type 2 时应命中 Success, 实际: {other:?}"),
        }
        server_task.await.unwrap();

        // ── 回落路径: 静默服务端 + 探测期 rx 到达一个新数据报 → 窗口到期返回 Fallback 且缓存该包 ──
        let blackhole = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let blackhole_addr = blackhole.local_addr().unwrap();
        let keep_blackhole_alive = blackhole; // 保持绑定但永不读写 → 模拟吞包不回应的链路
        let (tx, mut rx2) = tokio::sync::mpsc::channel::<(SocketAddr, SocketAddr, Vec<u8>)>(4);
        // 预注入一个数据报到 rx (模拟探测期客户端重传/后续包): rx.recv 在探测
        // 首轮即命中, 转发到直连 socket 后被缓存; 随后窗口到期无回包 → Fallback
        // (buffered 携该包, 供代理路径补发)。
        tx.send((
            "127.0.0.1:40000".parse().unwrap(),
            blackhole_addr,
            vec![0xAAu8; 32],
        ))
        .await
        .unwrap();
        let outcome = wg_direct_probe(
            blackhole_addr,
            direct_udp_bind_addr(blackhole_addr.ip()),
            &wg1,
            &mut rx2,
            // 测试用短窗口验证 deadline 分支; 生产使用 WG_DIRECT_PROBE_TIMEOUT。
            Duration::from_millis(400),
        )
        .await;
        match outcome {
            WgProbeOutcome::Fallback { buffered } => {
                assert_eq!(buffered.len(), 1, "探测期新到的数据报应被缓存以便代理补发");
                assert_eq!(buffered[0].2, vec![0xAAu8; 32]);
            }
            other => panic!("无回包时应命中 Fallback, 实际: {other:?}"),
        }
        drop(keep_blackhole_alive);
    }
}

/// 按目标 IP 地址族选择直连 UDP socket 绑定地址 (IPv6 目标必须绑 `[::]:0`,
/// 否则 Linux/Android 上 `0.0.0.0:0` 对 IPv6 `send_to` 必报 EINVAL/EAFNOSUPPORT)。
#[inline]
fn direct_udp_bind_addr(target_ip: IpAddr) -> &'static str {
    if target_ip.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    }
}

/// 直连 UDP 流: protect UDP socket 直接收发 (回程构 IP 包写 TUN)。
///
/// 返回 `Some(rx)` 表示本流不适合直连，接收端原样交还给调用方改走隧道代理;
/// 返回 `None` 表示本流已被直连路径处理完毕 (或已明确丢弃)。
async fn udp_flow_direct(
    stack: Arc<TunStack>,
    engine: Arc<Engine>,
    key: FlowKey,
    reverse_domain: Option<String>,
    rx: tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>,
    matched_rule: String,
    source: crate::direct::DecisionSource,
) -> Option<tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>> {
    let is_fake = engine.is_fake_ip(&key.dst);
    let (target_ip, target_kind) = if is_fake {
        if let Some(ref dom) = reverse_domain {
            let (target, kind) = crate::tun::tcp::resolve_direct_target_kind(dom, source).await;
            match target {
                crate::tun::tcp::DirectTarget::Ip(real_ip) => (real_ip, kind),
                crate::tun::tcp::DirectTarget::RouterIp(router_ip) => (router_ip, kind),
                crate::tun::tcp::DirectTarget::FallbackProxy => {
                    if source == crate::direct::DecisionSource::GlobalMode {
                        // 防御兜底: resolve_direct_target_kind 在全局直连模式下只会返回
                        // Ip 或 Drop, 绝不返回 FallbackProxy; 若意外到达也绝不回退代理。
                        warn!(
                            "[TUN-UDP/direct] 全局直连 UDP 域名 [{}] 意外命中 FallbackProxy, 丢弃 (禁止回退代理)",
                            dom
                        );
                        return None;
                    }
                    if source == crate::direct::DecisionSource::Default {
                        warn!(
                            "[TUN-UDP/direct] UDP 域名 [{}] 命中 Default Direct 规则，因属于未收录/非明确国内域名，触发防泄露降级策略转走隧道代理",
                            dom
                        );
                    } else {
                        debug!("[TUN-UDP/direct] 直连 UDP 域名 [{}] 解析失败或超时，自动平滑回退走隧道代理", dom);
                    }
                    // 与 TCP 路径对齐: 交还接收端改走代理，不再静默丢流
                    return Some(rx);
                }
                crate::tun::tcp::DirectTarget::Drop => {
                    if source == crate::direct::DecisionSource::GlobalMode {
                        warn!(
                            "[TUN-UDP/direct] 全局直连 UDP 域名 [{}] 真实解析失败或超时, 丢弃 (禁止回退代理)",
                            dom
                        );
                    } else {
                        warn!("[TUN-UDP/direct] 局域网 UDP 域名 [{}] 无法解析出私有地址，丢弃 (禁止外发内网主机名)", dom);
                    }
                    return None;
                }
            }
        } else {
            debug!(
                "[TUN-UDP/direct] 目标为 Fake-IP ({}) 但无对应域名，无法直连 UDP",
                key.dst
            );
            return None;
        }
    } else {
        (key.dst, crate::tun::tcp::DirectTargetKind::Public)
    };

    // 方案 D (双重置信校验 + Fake-IP SSRF 防线, 与 TCP 路径共用同一裁决):
    // Fake-IP 域名连接时, 仅显式局域网/路由器域名解析 (Lan 来源) 允许私有 IP 直连;
    // Public 来源在 Rule 模式下必须为可信国内公网 IP; 全局直连模式放行任意合法
    // 公网 IP, 但仍严禁私有/回环/Fake-IP。
    if !crate::tun::tcp::plan_d_allows_direct(is_fake, target_kind, target_ip, source) {
        if source == crate::direct::DecisionSource::GlobalMode {
            // 全局直连模式: 绝不回退代理 (否则违背「全局直连」语义), 直接丢弃本流。
            warn!(
                "[TUN-UDP/direct] 全局直连拦截非公网目标: UDP 域名 [{:?}] 解析 IP ({}) 为私有/回环/Fake-IP, 丢弃 (禁止回退代理)",
                reverse_domain, target_ip
            );
            return None;
        }
        debug!(
            "[TUN-UDP/direct] 方案D双重置信拦截: UDP 域名 [{:?}] 本地解析 IP ({}) 不属于可信直连目标，转走隧道代理",
            reverse_domain, target_ip
        );
        return Some(rx);
    }

    let target_display = if let Some(ref dom) = reverse_domain {
        format!("{}:{}", dom, key.dst_port)
    } else {
        format!("{}:{}", target_ip, key.dst_port)
    };

    let sock = match tokio::net::UdpSocket::bind(direct_udp_bind_addr(target_ip)).await {
        Ok(s) => s,
        Err(_) => return None,
    };
    // protect: 绕过 TUN (否则 UDP 又被卷回)
    crate::protect::protect(std::os::unix::io::AsRawFd::as_raw_fd(&sock));

    let dst = SocketAddr::new(target_ip, key.dst_port);
    debug!("[TUN-UDP/direct] 新流 {} → {}", fmt_flow(&key), dst);

    let (cid, conn_up, conn_down, conn_abort) = crate::monitor::record_conn_start_with_app(
        "UDP",
        &target_display,
        &target_ip.to_string(),
        &matched_rule,
        "DIRECT",
        None,
    );
    let s_ip = key.src;
    let s_port = key.src_port;
    let d_ip = key.dst;
    let d_port = key.dst_port;
    tokio::task::spawn_blocking(move || {
        if let Some(pkg) = crate::attribution::resolve_package(17, s_ip, s_port, d_ip, d_port) {
            crate::monitor::update_conn_app(cid, pkg);
        }
    });
    let (sent, recv, close_reason) = run_direct_udp_relay(
        stack,
        std::sync::Arc::new(sock),
        rx,
        key,
        dst,
        DirectFlowHandles {
            cid,
            up_bytes: conn_up,
            down_bytes: conn_down,
            abort: conn_abort,
        },
    )
    .await;
    debug!(
        "[TUN-UDP/direct] {} 关闭 (↑{} ↓{}, 原因: {})",
        fmt_flow(&key),
        human_bytes(sent),
        human_bytes(recv),
        close_reason
    );
    None
}

/// 直连 UDP 流监控句柄组 (由 `monitor::record_conn_start_with_app` 返回,
/// [`run_direct_udp_relay`] 两方向共享与最终记账)。
struct DirectFlowHandles {
    cid: u64,
    up_bytes: Arc<AtomicU64>,
    down_bytes: Arc<AtomicU64>,
    abort: Arc<tokio::sync::Notify>,
}

/// 通用双向直连 UDP 中继 (`udp_flow_direct` 与 WireGuard 直连探测成功路径共用):
/// - 下行: rx → `send_to(send_dst)`;
/// - 上行: `recv_from` → 构回程 IP 包 (src=`key.dst:port`, dst=`key.src:port`) → 写 TUN。
///
/// 两方向共享活跃时间戳与 [`UDP_IDLE`]: 只要任一方向仍有收发, 另一方向的空闲超时
/// 就不拆整条流; 任一方向结束即刻退出整个流 (触发 FlowGuard 清理流表槽位与 UDP fd);
/// 记账读共享原子计数。返回 (上行字节, 下行字节, 关闭原因)。
async fn run_direct_udp_relay(
    stack: Arc<TunStack>,
    sock: Arc<tokio::net::UdpSocket>,
    mut rx: tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>,
    key: FlowKey,
    send_dst: SocketAddr,
    handles: DirectFlowHandles,
) -> (u64, u64, &'static str) {
    let DirectFlowHandles {
        cid,
        up_bytes,
        down_bytes,
        abort,
    } = handles;

    // 双向共享活跃时间戳: 只要任一方向仍有收发, 另一方向的空闲超时就不拆整条流;
    // 两方向都静默满 UDP_IDLE 才判空闲超时 (修复 tokio::join! 下空闲方向最长挂
    // UDP_IDLE×2 才释放流表槽位与 UDP fd 的问题)。
    let started = std::time::Instant::now();
    let last_active_ms = Arc::new(AtomicU64::new(0));
    let last_active_ms_dn = Arc::clone(&last_active_ms);
    let last_active_ms_up = Arc::clone(&last_active_ms);

    // 下行: 客户端 → 目标
    let dn_sock = Arc::clone(&sock);
    let up_atomic = up_bytes.clone();
    let dn = async move {
        let mut n_sent: u64 = 0;
        loop {
            let (_, _dst, payload) = match tokio::time::timeout(UDP_IDLE, rx.recv()).await {
                Ok(Some(v)) => v,
                Ok(None) => break, // channel 关闭 (流已被回收)
                Err(_) => {
                    // 空闲超时: 另一方向仍活跃则继续等待, 共享空闲到期才拆流。
                    let idle_ms = (started.elapsed().as_millis() as u64)
                        .saturating_sub(last_active_ms_dn.load(Ordering::Relaxed));
                    if idle_ms < UDP_IDLE.as_millis() as u64 {
                        continue;
                    }
                    break;
                }
            };
            if dn_sock.send_to(&payload, send_dst).await.is_err() {
                break;
            }
            last_active_ms_dn.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
            let plen = payload.len() as u64;
            n_sent += plen;
            up_atomic.fetch_add(plen, Ordering::Relaxed);
            crate::monitor::add_up(plen);
        }
        n_sent
    };

    // 上行: 目标 → 客户端 (构回程 IP 包，源地址填回客户端期望的 key.dst 虚拟地址)
    let up_sock = Arc::clone(&sock);
    let up_client = SocketAddr::new(key.src, key.src_port);
    let up_dst = SocketAddr::new(key.dst, key.dst_port);
    let down_atomic = down_bytes.clone();
    let up = async move {
        let mut n_recv: u64 = 0;
        let mut buf = vec![0u8; 65536];
        loop {
            let (n, _from) = match tokio::time::timeout(UDP_IDLE, up_sock.recv_from(&mut buf)).await
            {
                Ok(Ok(v)) => v,
                Ok(Err(_)) => break, // socket 错误
                Err(_) => {
                    // 空闲超时: 另一方向仍活跃则继续等待, 共享空闲到期才拆流。
                    let idle_ms = (started.elapsed().as_millis() as u64)
                        .saturating_sub(last_active_ms_up.load(Ordering::Relaxed));
                    if idle_ms < UDP_IDLE.as_millis() as u64 {
                        continue;
                    }
                    break;
                }
            };
            last_active_ms_up.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
            // 回程: src = 原目标, dst = 客户端
            if let Some(pkt) = build_reply_ip_public(up_dst, up_client, &buf[..n]) {
                stack.write_raw(&pkt);
            }
            let n_u64 = n as u64;
            n_recv += n_u64;
            down_atomic.fetch_add(n_u64, Ordering::Relaxed);
            crate::monitor::add_down(n_u64);
        }
        n_recv
    };

    // 任一方向结束 (共享空闲超时 / channel 关闭 / socket 错误) 即刻退出整个流并触发
    // FlowGuard::drop 释放流表槽位与 UDP fd, 不再等另一方向再挂一个 UDP_IDLE;
    // 统计值直接读共享原子计数, 不依赖已析构的方向局部计数。
    let (sent, recv, close_reason) = tokio::select! {
        _ = abort.notified() => {
            tracing::info!("[TUN-UDP/direct] 直连流 #{} 被主动切断", cid);
            (up_bytes.load(Ordering::Relaxed), down_bytes.load(Ordering::Relaxed), "Aborted")
        }
        _ = dn => (up_bytes.load(Ordering::Relaxed), down_bytes.load(Ordering::Relaxed), "Closed"),
        _ = up => (up_bytes.load(Ordering::Relaxed), down_bytes.load(Ordering::Relaxed), "Closed"),
    };
    crate::monitor::record_conn_close(cid, sent, recv, close_reason);
    (sent, recv, close_reason)
}

/// WireGuard 直连探测结果 (socket 阶段, 不依赖 TunStack, 便于单测)。
#[derive(Debug)]
enum WgProbeOutcome {
    /// 探测成功: 直连 socket + 握手回包载荷 (调用方写回 TUN、登记监控并继续中继)。
    Success {
        sock: Arc<tokio::net::UdpSocket>,
        reply: Vec<u8>,
    },
    /// 探测失败 (bind/发送失败 / 窗口到期无回包): 探测期缓存的数据报
    /// (≤ [`WG_PROBE_BUFFER_CAP`] 个), 调用方需经代理路径补发。
    Fallback {
        buffered: Vec<(SocketAddr, SocketAddr, Vec<u8>)>,
    },
    /// rx 通道已关闭 (流被回收), 直接丢弃。
    Closed,
}

/// WireGuard 直连探测 socket 阶段: 绑定地址族匹配的直连 UDP socket + protect →
/// 将首包握手 Initiation 直发 `dst` → 在 `probe_timeout` 窗口内等待 `dst` 的合法
/// WG 握手回包 (Type 2/3):
/// - 收到合法回包 → [`WgProbeOutcome::Success`];
/// - rx 有新包到达 → 先转发到直连 socket, 再缓存入 `buffered` 以便回落补发;
///   rx 关闭 → [`WgProbeOutcome::Closed`];
/// - 窗口到期无回包 / bind 或发送失败 → [`WgProbeOutcome::Fallback`] (调用方平滑回落代理路径)。
async fn wg_direct_probe(
    dst: SocketAddr,
    bind_addr: &'static str,
    first_payload: &[u8],
    rx: &mut tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>,
    probe_timeout: Duration,
) -> WgProbeOutcome {
    // 1) 绑定地址族匹配的直连 UDP socket (IPv6 目标必须绑 [::]:0) + protect 绕过 TUN
    // (否则 UDP 又被卷回 TUN 造成环路)。
    let sock = match tokio::net::UdpSocket::bind(bind_addr).await {
        Ok(s) => s,
        Err(e) => {
            debug!("[TUN-UDP/wg-probe] 直连绑定失败 ({e}), 回落代理路径");
            return WgProbeOutcome::Fallback {
                buffered: Vec::new(),
            };
        }
    };
    crate::protect::protect(std::os::unix::io::AsRawFd::as_raw_fd(&sock));
    let sock = Arc::new(sock);

    // 2) 首包握手 Initiation 直发。
    if sock.send_to(first_payload, dst).await.is_err() {
        debug!("[TUN-UDP/wg-probe] 直连发送失败, 回落代理路径");
        return WgProbeOutcome::Fallback {
            buffered: Vec::new(),
        };
    }

    // 3) 探测窗口内等待合法握手回包。rx 新包先转发到直连 socket, 再缓存以便
    //    回落补发 (防止回落代理时丢包)。
    let mut buffered: Vec<(SocketAddr, SocketAddr, Vec<u8>)> = Vec::new();
    let mut probe_buf = vec![0u8; 1500];
    let deadline = tokio::time::sleep_until(tokio::time::Instant::now() + probe_timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            res = sock.recv_from(&mut probe_buf) => match res {
                Ok((n, from)) if from == dst && is_wireguard_handshake_reply(&probe_buf[..n]) => {
                    return WgProbeOutcome::Success {
                        sock,
                        reply: probe_buf[..n].to_vec(),
                    };
                }
                Ok(_) => {
                    // 非目标源或非 WG 包: 忽略, 继续窗口内等待。
                }
                Err(e) => {
                    debug!("[TUN-UDP/wg-probe] recv_from 出错 ({e}), 回落代理路径");
                    return WgProbeOutcome::Fallback { buffered };
                }
            },
            res = rx.recv() => match res {
                Some((src, dst_addr, payload)) => {
                    // 探测期新包到达: 先转发到直连 socket; 发送失败立即回落 (缓存此包补发)。
                    if sock.send_to(&payload, dst).await.is_err() {
                        buffered.push((src, dst_addr, payload));
                        return WgProbeOutcome::Fallback { buffered };
                    }
                    if buffered.len() < WG_PROBE_BUFFER_CAP {
                        buffered.push((src, dst_addr, payload));
                    }
                }
                None => return WgProbeOutcome::Closed,
            },
            _ = &mut deadline => {
                debug!(
                    "[TUN-UDP/wg-probe] {}ms 内未收到合法 WG 握手回包, 回落代理路径",
                    probe_timeout.as_millis()
                );
                return WgProbeOutcome::Fallback { buffered };
            }
        }
    }
}

/// WireGuard 直连探测入口 (由 [`udp_flow_relay`] 代理路径调用)。
/// - 返回 `None`: 直连已接管整个流 (探测成功并完成双向中继, 或 rx 已关闭);
/// - 返回 `Some((buffered, rx))`: 探测失败, 调用方需将 `buffered` 经 Mirage 代理路径补发。
async fn try_wireguard_direct_flow(
    stack: Arc<TunStack>,
    key: FlowKey,
    first_pkt: (SocketAddr, SocketAddr, Vec<u8>),
    mut rx: tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>,
) -> Option<(
    Vec<(SocketAddr, SocketAddr, Vec<u8>)>,
    tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>,
)> {
    let dst = SocketAddr::new(key.dst, key.dst_port);
    let client = SocketAddr::new(key.src, key.src_port);
    let first_len = first_pkt.2.len() as u64;

    let outcome = wg_direct_probe(
        dst,
        direct_udp_bind_addr(key.dst),
        &first_pkt.2,
        &mut rx,
        WG_DIRECT_PROBE_TIMEOUT,
    )
    .await;

    match outcome {
        WgProbeOutcome::Closed => None,
        WgProbeOutcome::Fallback { buffered } => {
            debug!(
                "[TUN-UDP/wg-probe] {} 直连探测未成功, 回落代理路径 (补发首包 + {} 缓存包)",
                fmt_flow(&key),
                buffered.len()
            );
            let mut replay = Vec::with_capacity(1 + buffered.len());
            replay.push(first_pkt);
            replay.extend(buffered);
            Some((replay, rx))
        }
        WgProbeOutcome::Success { sock, reply } => {
            // 握手回包写回 TUN (src = 原目标, dst = 客户端)。
            if let Some(pkt) = build_reply_ip_public(dst, client, &reply) {
                stack.write_raw(&pkt);
            }
            // 登记直连监控, 补记首包上下行字节, 异步包名归属。
            let target_display = format!("{}:{}", key.dst, key.dst_port);
            let (cid, conn_up, conn_down, conn_abort) = crate::monitor::record_conn_start_with_app(
                "UDP",
                &target_display,
                &key.dst.to_string(),
                "WireGuard Direct",
                "DIRECT",
                None,
            );
            let reply_len = reply.len() as u64;
            conn_up.fetch_add(first_len, Ordering::Relaxed);
            conn_down.fetch_add(reply_len, Ordering::Relaxed);
            crate::monitor::add_up(first_len);
            crate::monitor::add_down(reply_len);
            let s_ip = key.src;
            let s_port = key.src_port;
            let d_ip = key.dst;
            let d_port = key.dst_port;
            tokio::task::spawn_blocking(move || {
                if let Some(pkg) =
                    crate::attribution::resolve_package(17, s_ip, s_port, d_ip, d_port)
                {
                    crate::monitor::update_conn_app(cid, pkg);
                }
            });
            debug!(
                "[TUN-UDP/wg-probe] {} 直连探测成功 (↑{} ↓{}), 接管后续双向中继",
                fmt_flow(&key),
                human_bytes(first_len),
                human_bytes(reply_len)
            );
            // 复用通用双向直连中继 (共享 last_active_ms / UDP_IDLE / conn_abort) 直至流结束。
            let (sent, recv, close_reason) = run_direct_udp_relay(
                stack,
                sock,
                rx,
                key,
                dst,
                DirectFlowHandles {
                    cid,
                    up_bytes: conn_up,
                    down_bytes: conn_down,
                    abort: conn_abort,
                },
            )
            .await;
            debug!(
                "[TUN-UDP/wg-probe] {} 关闭 (↑{} ↓{}, 原因: {})",
                fmt_flow(&key),
                human_bytes(sent),
                human_bytes(recv),
                close_reason
            );
            None
        }
    }
}
