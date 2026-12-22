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

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use smoltcp::wire::{IpProtocol, Ipv4Packet, Ipv6Packet, UdpPacket};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::engine::Engine;
use crate::proxy::outbound::OutboundNode;
use crate::tun::TunStack;

const UDP_IDLE: Duration = Duration::from_secs(60);
/// 首下行超时 (对齐上游 FIRST_DOWNLINK_TIMEOUT)。
const FIRST_DOWNLINK_TIMEOUT: Duration = Duration::from_secs(8);
/// 并发 UDP 流上限 (每流一条隧道, 别抽干 WarmPool; 超限回送 ICMP Port Unreachable
/// → 客户端 QUIC 快速回落 TCP, 不再静默丢包黑洞)。
const MAX_FLOWS: usize = 512;
static NEXT_FLOW_ID: AtomicU64 = AtomicU64::new(1);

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
    engine: Arc<Engine>,
}

struct UdpFlow {
    /// 上行 channel: 泵线程 try_send 数据报; relay 任务负责封帧进隧道。
    tx: tokio::sync::mpsc::Sender<(SocketAddr, SocketAddr, Vec<u8>)>,
}

impl UdpEngine {
    pub fn new(engine: Arc<Engine>) -> Self {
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

        // 新流首包: 锁外执行规则判定。
        let fake_domain = self.engine.fake_ip_reverse(&dst.ip());

        // 规则拦截 (Block / Reject): 立即回送 ICMP Port Unreachable 并丢弃
        if crate::direct::should_block(fake_domain.as_deref(), Some(dst.ip())) {
            if let Some(icmp) = build_icmp_port_unreachable(raw_pkt) {
                stack.write_raw(&icmp);
            }
            debug!("[TUN-UDP] 规则拦截: 阻断 UDP {} → {}", src, dst);
            return;
        }

        // 屏蔽海外 QUIC (UDP 443): 仅对海外/代理连接回送 ICMP Port Unreachable, 促使客户端 Cronet/OkHttp 瞬间降级到 HTTP/2 TCP 隧道;
        // 国内直连 (如国内视频、腾讯、阿里等 QUIC) 正常放行直连传输
        if dst.port() == 443 && crate::direct::is_block_quic() {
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
                let eng = Arc::clone(&self.engine);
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

    // 复合分流规则决策
    let reverse_domain = engine.fake_ip_reverse(&key.dst);
    let (action, source, matched_rule) = crate::direct::route_decision_sourced(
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

    // 取出站节点
    let node = match engine.outbounds.get(engine.default_tag()) {
        Some(n) => n,
        None => return,
    };
    let leaf = node.resolve_leaf();
    let OutboundNode::Mirage { pool, .. } = &*leaf else {
        return;
    };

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
    let (cid, conn_up, conn_down, conn_abort) = crate::monitor::record_conn_start_with_app(
        "UDP",
        &target_display,
        &resolved_str,
        &matched_rule,
        "PROXY",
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

            tokio::select! {
                _ = conn_abort.notified() => {
                    tracing::info!("[TUN-UDP] Mux 会话 #{} 被主动切断", cid);
                    close_reason = "Aborted";
                    break;
                }
                res = tokio::time::timeout(to, rx.recv()) => {
                    let (_src, _dst, payload) = match res {
                        Ok(Some(v)) => v,
                        _ => break,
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
            let (_src, _dst, payload) = match tokio::time::timeout(UDP_IDLE, rx.recv()).await {
                Ok(Some(v)) => v,
                _ => break,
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
            let dlen = *frame.get(1)? as usize;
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
        (SocketAddr::V4(s), SocketAddr::V4(d)) => Some(build_ipv4_udp(s, d, payload)),
        (SocketAddr::V6(s), SocketAddr::V6(d)) => Some(build_ipv6_udp(s, d, payload)),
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

fn build_ipv4_udp(
    src: std::net::SocketAddrV4,
    dst: std::net::SocketAddrV4,
    payload: &[u8],
) -> Vec<u8> {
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
    let csum = checksum(&pseudo);
    pkt[20 + 6..20 + 8].copy_from_slice(&csum.to_be_bytes());
    pkt
}

fn build_ipv6_udp(
    src: std::net::SocketAddrV6,
    dst: std::net::SocketAddrV6,
    payload: &[u8],
) -> Vec<u8> {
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
    let csum = checksum(&pseudo);
    pkt[40 + 6..40 + 8].copy_from_slice(&csum.to_be_bytes());
    pkt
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let pkt = build_ipv4_udp(src, dst, b"x");
        assert_eq!(&pkt[12..16], &[198, 19, 0, 53], "12-15 应是源地址");
        assert_eq!(&pkt[16..20], &[198, 18, 0, 1], "16-19 应是目的地址");
        assert_eq!(&pkt[20..22], &[0, 53], "UDP 源端口");
        assert_eq!(&pkt[22..24], &[153, 93], "UDP 目的端口 (39261)");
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
    mut rx: tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>,
    matched_rule: String,
    source: crate::direct::DecisionSource,
) -> Option<tokio::sync::mpsc::Receiver<(SocketAddr, SocketAddr, Vec<u8>)>> {
    let is_fake = engine.is_fake_ip(&key.dst);
    let target_ip = if is_fake {
        if let Some(ref dom) = reverse_domain {
            match crate::tun::tcp::resolve_direct_target(dom, source).await {
                crate::tun::tcp::DirectTarget::Ip(real_ip) => real_ip,
                crate::tun::tcp::DirectTarget::RouterIp(router_ip) => router_ip,
                crate::tun::tcp::DirectTarget::FallbackProxy => {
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
                    warn!("[TUN-UDP/direct] 局域网 UDP 域名 [{}] 无法解析出私有地址，丢弃 (禁止外发内网主机名)", dom);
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
        key.dst
    };

    // 方案 D (双重置信校验):
    if crate::direct::is_private_ip(target_ip) || crate::direct::is_cn_ip(target_ip) {
        // 私有局域网 IP / 国内 IP 直连
    } else if is_fake {
        debug!("[TUN-UDP/direct] 方案D双重置信拦截: UDP 域名 [{:?}] 本地解析 IP ({}) 属于非国内 IP，转走隧道代理", reverse_domain, target_ip);
        return Some(rx);
    }

    let target_display = if let Some(ref dom) = reverse_domain {
        format!("{}:{}", dom, key.dst_port)
    } else {
        format!("{}:{}", target_ip, key.dst_port)
    };

    let sock = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(_) => return None,
    };
    // protect: 绕过 TUN (否则 UDP 又被卷回)
    crate::protect::protect(std::os::unix::io::AsRawFd::as_raw_fd(&sock));

    let dst = SocketAddr::new(target_ip, key.dst_port);
    let client = SocketAddr::new(key.src, key.src_port);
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
    let sock_rc = std::sync::Arc::new(sock);

    // 双向共享活跃时间戳: 只要任一方向仍有收发, 另一方向的空闲超时就不拆整条流;
    // 两方向都静默满 UDP_IDLE 才判空闲超时 (修复 tokio::join! 下空闲方向最长挂
    // UDP_IDLE×2 才释放流表槽位与 UDP fd 的问题)。
    let started = std::time::Instant::now();
    let last_active_ms = Arc::new(AtomicU64::new(0));
    let last_active_ms_dn = Arc::clone(&last_active_ms);
    let last_active_ms_up = Arc::clone(&last_active_ms);

    // 下行: 客户端 → 目标
    let dn_sock = sock_rc.clone();
    let dn_dst = dst;
    let up_atomic = conn_up.clone();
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
            if dn_sock.send_to(&payload, dn_dst).await.is_err() {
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

    // 上行: 目标 → 客户端 (构回程 IP 包，源地址填回客户端期望的 key.dst 虚拟地址或真实地址)
    let up_sock = sock_rc.clone();
    let up_client = client;
    let up_dst = SocketAddr::new(key.dst, key.dst_port);
    let down_atomic = conn_down.clone();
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
            // 回程: src = 原目标 (key.dst), dst = 客户端 (key.src)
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
        _ = conn_abort.notified() => {
            tracing::info!("[TUN-UDP/direct] 直连流 #{} 被主动切断", cid);
            (conn_up.load(Ordering::Relaxed), conn_down.load(Ordering::Relaxed), "Aborted")
        }
        _ = dn => (conn_up.load(Ordering::Relaxed), conn_down.load(Ordering::Relaxed), "Closed"),
        _ = up => (conn_up.load(Ordering::Relaxed), conn_down.load(Ordering::Relaxed), "Closed"),
    };
    crate::monitor::record_conn_close(cid, sent, recv, close_reason);
    debug!(
        "[TUN-UDP/direct] {} 关闭 (↑{} ↓{}, 原因: {})",
        fmt_flow(&key),
        human_bytes(sent),
        human_bytes(recv),
        close_reason
    );
    None
}
