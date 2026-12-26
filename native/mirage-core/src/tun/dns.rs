//! DNS 应答器 + 国内外分流。
//!
//! TUN 内的 `dns_addr:53` 查询 (UDP/TCP) 处理:
//! - **国内域名** (见 `crate::direct::is_cn_domain`) → 异步向上游 DNS (223.5.5.5, protect
//!   UDP socket 走真实网络) 查询**真实 IP** → 应答 A 记录 → 客户端连真实 IP → 命中 CN 段 → 直连
//! - **国外域名** → 分配 fake-IP (198.18.0.0/16) → 客户端连 fake-IP → 隧道 (服务端远程解析)
//! - **AAAA** → 空 answer (NOERROR), 强制回落 IPv4
//!
//! 上游查询结果缓存 300s, `direct::resolve_direct_domain` 可同步读取兜底。

use smoltcp::iface::SocketHandle;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::debug;

use crate::engine::Engine;
use crate::tun::tcp::TunTcpStream;
use crate::tun::TunStack;

type DirectCacheMap = HashMap<String, (std::net::Ipv4Addr, bool, Instant)>;

/// 国内域名 → 真实 IP & 决策结果共享缓存 (分流写入, direct::route_decision 读)。
fn direct_cache() -> &'static StdMutex<DirectCacheMap> {
    static C: OnceLock<StdMutex<DirectCacheMap>> = OnceLock::new();
    C.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// [TUN-10] 直连缓存代次: `clear_direct_cache()` (清缓存/切网/VPN 重连) 时递增。
/// 在途解析于入口记录当时代次, 写缓存前校验代次未变, 杜绝旧网络的解析结果
/// 在清缓存之后被回写进新缓存。
static DNS_CACHE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 国内直连 DNS 服务器地址 (默认 223.5.5.5)
fn direct_dns_server() -> &'static StdMutex<std::net::Ipv4Addr> {
    static S: OnceLock<StdMutex<std::net::Ipv4Addr>> = OnceLock::new();
    S.get_or_init(|| StdMutex::new(std::net::Ipv4Addr::new(223, 5, 5, 5)))
}

/// 国外/远程 DNS 服务器地址 (默认 1.1.1.1)
fn remote_dns_server() -> &'static StdMutex<std::net::IpAddr> {
    static S: OnceLock<StdMutex<std::net::IpAddr>> = OnceLock::new();
    S.get_or_init(|| StdMutex::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(1, 1, 1, 1))))
}

/// 遵循 Surge / Clash 标准: Fake-IP 响应采用 1s 极短 TTL
/// 确保用户断开 VPN 后，系统及各 App 进程内 DNS 缓存在 1 秒内瞬间失效并回落到真实物理网络 DNS，彻底杜绝 Fake-IP 污染
pub const DNS_RESPONSE_TTL: u32 = 1;
const CACHE_TTL: Duration = Duration::from_secs(1800);

/// 设置国内直连 DNS (幂等: IP 未变化时直接返回, 不清缓存、不打日志)
pub fn set_direct_dns(ip: std::net::Ipv4Addr) {
    let mut s = direct_dns_server()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if *s == ip {
        return;
    }
    *s = ip;
    drop(s);
    clear_direct_cache();
    tracing::info!("[TUN-DNS] 国内直连 DNS 设置为: {}", ip);
}

pub fn get_direct_dns() -> std::net::Ipv4Addr {
    *direct_dns_server()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 设置国外远程 DNS (幂等: IP 未变化时直接返回, 不打日志)
pub fn set_remote_dns(ip: std::net::IpAddr) {
    let mut s = remote_dns_server()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if *s == ip {
        return;
    }
    *s = ip;
    tracing::info!("[TUN-DNS] 国外远程 DNS 设置为: {}", ip);
}

pub fn get_remote_dns() -> std::net::IpAddr {
    *remote_dns_server()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 清空直连 DNS 缓存、负缓存与 FlightMap (VPN 重连/断开时调用)
pub fn clear_direct_cache() {
    // [TUN-10] 先递增代次再清空缓存: 已读取旧代次的在途解析在锁内写回校验时
    // 必然失败 (insert_direct_cache_inner / insert_negative_cache_inner),
    // 杜绝「校验通过 → 缓存被清 → 旧条目仍被写入」的竞态窗口。
    DNS_CACHE_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    let mut map = direct_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.clear();
    let mut neg = negative_cache().lock().unwrap_or_else(|e| e.into_inner());
    neg.clear();
    let mut flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
    flights.clear();
    tracing::info!("[TUN-DNS] 直连 DNS 缓存与 FlightMap 已清空");
}

/// 短时负缓存 TTL / 容量上限 (NXDOMAIN/NODATA 确认后立即短路, 防每秒重打 4 路 UDP)
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(30);
const NEGATIVE_CACHE_MAX: usize = 1024;

/// NXDOMAIN / NODATA 短时负缓存 (归一化域名 → 确认时刻)
fn negative_cache() -> &'static StdMutex<HashMap<String, Instant>> {
    static N: OnceLock<StdMutex<HashMap<String, Instant>>> = OnceLock::new();
    N.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// 写入负缓存 (带容量上限与过期淘汰, 防 OOM)。
/// 仅供测试使用: 生产写入路径必须走带代次校验的 [`insert_negative_cache_with_gen`]。
#[cfg(test)]
fn insert_negative_cache(domain: &str) {
    insert_negative_cache_inner(domain, None);
}

/// [TUN-10] 带代次校验写负缓存: 若解析期间发生过 `clear_direct_cache()`
/// (切网/重连, 代次已递增) 则放弃写入, 防止旧网络结果回写。
fn insert_negative_cache_with_gen(domain: &str, req_gen: u64) {
    insert_negative_cache_inner(domain, Some(req_gen));
}

fn insert_negative_cache_inner(domain: &str, req_gen: Option<u64>) {
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    let mut map = negative_cache().lock().unwrap_or_else(|e| e.into_inner());
    // [TUN-10] 锁内校验代次: 与 clear_direct_cache 的「先递增代次、再持锁清空」
    // 互斥, 杜绝清缓存后旧条目被回写的竞态窗口。
    if let Some(g) = req_gen {
        if DNS_CACHE_GEN.load(std::sync::atomic::Ordering::Acquire) != g {
            return;
        }
    }
    if map.len() >= NEGATIVE_CACHE_MAX {
        let now = Instant::now();
        map.retain(|_, at| now.duration_since(*at) < NEGATIVE_CACHE_TTL);
        if map.len() >= NEGATIVE_CACHE_MAX {
            if let Some(k) = map.keys().next().cloned() {
                map.remove(&k);
            }
        }
    }
    map.insert(domain_clean, Instant::now());
}

/// 负缓存命中判定 (命中且未过期返回 true)
fn is_in_negative_cache(domain: &str) -> bool {
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    let map = negative_cache().lock().unwrap_or_else(|e| e.into_inner());
    map.get(&domain_clean)
        .map(|at| at.elapsed() < NEGATIVE_CACHE_TTL)
        .unwrap_or(false)
}

const DIRECT_CACHE_MAX: usize = 4096;

/// 安全写入直连 DNS 缓存 (带容量上限与过期淘汰, 防 OOM)。
/// 仅供测试使用: 生产写入路径必须走带代次校验的 [`insert_direct_cache_with_gen`]。
#[cfg(test)]
pub(crate) fn insert_direct_cache(domain: String, ip: std::net::Ipv4Addr, is_direct: bool) {
    insert_direct_cache_inner(domain, ip, is_direct, None);
}

/// [TUN-10] 带代次校验写直连 DNS 缓存: 若解析期间发生过 `clear_direct_cache()`
/// (切网/重连, 代次已递增) 则放弃写入, 防止旧网络结果回写。
pub(crate) fn insert_direct_cache_with_gen(
    domain: String,
    ip: std::net::Ipv4Addr,
    is_direct: bool,
    req_gen: u64,
) {
    insert_direct_cache_inner(domain, ip, is_direct, Some(req_gen));
}

fn insert_direct_cache_inner(
    domain: String,
    ip: std::net::Ipv4Addr,
    is_direct: bool,
    req_gen: Option<u64>,
) {
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    let mut map = direct_cache().lock().unwrap_or_else(|e| e.into_inner());
    // [TUN-10] 锁内校验代次: 与 clear_direct_cache 的「先递增代次、再持锁清空」
    // 互斥, 杜绝清缓存后旧条目被回写的竞态窗口。
    if let Some(g) = req_gen {
        if DNS_CACHE_GEN.load(std::sync::atomic::Ordering::Acquire) != g {
            return;
        }
    }
    // 正缓存优先: 拿到真实 IP 后同步移除该域名的负缓存条目
    negative_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&domain_clean);
    if map.len() >= DIRECT_CACHE_MAX {
        let now = Instant::now();
        map.retain(|_, (_, _, at)| now.duration_since(*at) < CACHE_TTL);
        if map.len() >= DIRECT_CACHE_MAX {
            if let Some(k) = map.keys().next().cloned() {
                map.remove(&k);
            }
        }
    }
    map.insert(domain_clean, (ip, is_direct, Instant::now()));
}

/// 读直连 DNS 缓存 (同步, 兜底用)。
///
/// ⚠️ 仅返回明确标记为直连 (is_direct == true) 的条目: 非直连条目 (境外公网 IP /
/// 不可信地址) 绝不可被 `resolve_direct_target` 当作直连目标返回 (SSRF 防线)。
pub fn direct_dns_lookup(domain: &str) -> Option<std::net::IpAddr> {
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    let map = direct_cache().lock().unwrap_or_else(|e| e.into_inner());
    let (ip, is_direct, at) = map.get(&domain_clean)?;
    if *is_direct && at.elapsed() < CACHE_TTL {
        Some(std::net::IpAddr::V4(*ip))
    } else {
        None
    }
}

/// 查询域名动态自学习判定 (若在 direct_cache 中且未过期，返回是否为 Direct 直连)
pub fn is_dynamic_direct_domain(domain: &str) -> Option<bool> {
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    let map = direct_cache().lock().unwrap_or_else(|e| e.into_inner());
    let (_, is_direct, at) = map.get(&domain_clean)?;
    if at.elapsed() < CACHE_TTL {
        Some(*is_direct)
    } else {
        None
    }
}

/// 构造标准 A 查询 (无 EDNS)。
fn build_a_query(domain: &str, id: u16) -> Vec<u8> {
    let mut q = Vec::with_capacity(40);
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]); // RD, 1 question
    for label in domain.trim_end_matches('.').split('.') {
        if label.is_empty() {
            continue;
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&[0, 1, 0, 1]); // A, IN
    q
}

/// 遵循 RFC 1035 跳过 DNS 名字 (支持完整指针 0xC0、标签、及混合压缩格式)。
fn skip_dns_name(buf: &[u8], mut offset: usize) -> Option<usize> {
    let mut steps = 0;
    while offset < buf.len() {
        if steps > 128 {
            return None; // 环路防御
        }
        steps += 1;
        let len = buf[offset] as usize;
        if len == 0 {
            return Some(offset + 1);
        }
        if len & 0xC0 == 0xC0 {
            if offset + 2 > buf.len() {
                return None;
            }
            return Some(offset + 2);
        }
        if offset + 1 + len > buf.len() {
            return None;
        }
        offset += 1 + len;
    }
    None
}

/// 判定应答是否为负应答: RCODE=3 (NXDOMAIN) 或 NOERROR 且 ancount==0 (NODATA)。
/// SERVFAIL (2) / REFUSED (5) 或含回答记录的应答一律不视为负应答。
fn is_negative_dns_reply(buf: &[u8]) -> bool {
    if buf.len() < 12 {
        return false;
    }
    let rcode = buf[3] & 0x0F;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]);
    rcode == 3 || (rcode == 0 && ancount == 0)
}

/// [TUN-02] 上游 A 记录应答 IP 的核心裁决 (纯函数, 便于单测覆盖):
/// - [`AnswerVerdict::Bogon`]: 私有/保留/Bogon 投毒应答 → 整包丢弃, 绝不缓存、绝不返回;
/// - [`AnswerVerdict::Cn`]: 可信中国大陆公网 IP → 可作直连目标 (缓存 is_direct=true);
/// - [`AnswerVerdict::NonCn`]: 境外公网 IP → 仅缓存为非直连 (is_direct=false), 绝不返回为直连 IP。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerVerdict {
    Bogon,
    Cn,
    NonCn,
}

fn classify_upstream_answer(ip_addr: std::net::IpAddr) -> AnswerVerdict {
    // 防投毒与防重绑定守卫: 公网递归 DNS 应答若为私有/保留/Bogon 地址
    // (127.0.0.1, 10.x, 0.0.0.0, 240.x 等), 必定为 GFW 注入或广告拦截劫持,
    // 绝不可作为直连证据。
    if crate::direct::is_private_ip(ip_addr) {
        return AnswerVerdict::Bogon;
    }
    // Fake-IP 虚拟网段 (198.18.0.0/15) 是本模块的虚拟地址池: 上游应答命中该网段
    // 说明查询被环回至本模块 Fake-IP 应答或遭投毒注入, 与 Bogon 同等丢弃
    // (is_private_ip 对 Fake-IP 返回 false, 必须在此显式拦截)。
    if crate::direct::is_fake_ip(ip_addr) {
        return AnswerVerdict::Bogon;
    }
    if crate::direct::is_trustworthy_cn_answer(ip_addr) {
        AnswerVerdict::Cn
    } else {
        AnswerVerdict::NonCn
    }
}

/// [NEW-03] 校验上游应答的 Question 段是否与查询匹配: QNAME 等于被查询域名
/// (忽略大小写与末尾 `.`) 且 QTYPE 等于期望值 (A=1)。复用 [`parse_query`]
/// 的 question 段解析; 解析失败或不匹配一律返回 false (丢弃应答包),
/// 防止同 txid 错名投毒包被当作有效应答。
fn response_matches_question(buf: &[u8], domain: &str, expected_qtype: u16) -> bool {
    let Some((qname, qtype, _question_len)) = parse_query(buf) else {
        return false;
    };
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    qname == domain_clean && qtype == expected_qtype
}

/// 解析上游应答, 遍历并提取首个有效 A 记录 (完美支持 CNAME 链与压缩指针)。
fn parse_a_answer(buf: &[u8], qname_len: usize) -> Option<[u8; 4]> {
    if buf.len() < 12 {
        return None;
    }
    let ancount = u16::from_be_bytes([buf[6], buf[7]]);
    if ancount == 0 {
        return None;
    }
    let mut off = 12 + qname_len + 4;
    for _ in 0..ancount.min(16) {
        let r = skip_dns_name(buf, off)?;
        if r + 10 > buf.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([buf[r], buf[r + 1]]);
        let rdlen = u16::from_be_bytes([buf[r + 8], buf[r + 9]]) as usize;
        let rd = r + 10;
        if rd + rdlen > buf.len() {
            return None;
        }
        if rtype == 1 && rdlen == 4 {
            return Some([buf[rd], buf[rd + 1], buf[rd + 2], buf[rd + 3]]);
        }
        off = rd + rdlen;
    }
    None
}

use tokio::sync::watch;

/// Single-Flight 共享解析结果: (真实公网 IP, 是否可信中国大陆公网 IP)。
/// - `None`: 解析失败 / 超时 / 负应答 / Bogon 丢弃;
/// - `Some((ip, true))`: 可信国内公网 IP (任何模式均可作直连目标);
/// - `Some((ip, false))`: 境外公网 IP (仅全局直连模式可作直连目标;
///   Rule 模式过滤为 None, 切回 Rule 后绝不会把境外域名误学成国内直连)。
type FlightValue = Option<(std::net::Ipv4Addr, bool)>;

type FlightMap = StdMutex<HashMap<String, watch::Receiver<FlightValue>>>;
fn flight_map() -> &'static FlightMap {
    static F: OnceLock<FlightMap> = OnceLock::new();
    F.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// RAII Guard: 无论发起者由于何种原因退出 (成功、失败、timeout、任务 cancel/drop、panic)，
/// 均在 Drop 时自动从 flight_map 中清理该域名条目，杜绝泄漏与跨请求死锁。
/// 仅当 flight_map 中的当前条目与自己持有的 receiver 属于同一个 channel 时才清理，
/// 避免 clear_direct_cache 后新发起方插入的同名条目被旧 guard 误删。
struct FlightGuard {
    domain: String,
    rx: watch::Receiver<FlightValue>,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        let mut flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current_rx) = flights.get(&self.domain) {
            if current_rx.same_channel(&self.rx) {
                flights.remove(&self.domain);
            }
        }
    }
}

/// 按调用方语义过滤 Single-Flight 解析结果:
/// - Bogon (私有/保留/Bogon 投毒) 任何模式一律丢弃 (严守 SSRF 防线);
/// - `any_public == false` (Rule 模式) 仅放行可信国内公网 IP (is_cn == true),
///   境外公网 IP 过滤为 None;
/// - `any_public == true` (全局直连模式) 额外放行境外公网 IP。
fn filter_flight_value(value: &FlightValue, any_public: bool) -> Option<std::net::Ipv4Addr> {
    let (ip, is_cn) = value.as_ref()?;
    if classify_upstream_answer(std::net::IpAddr::V4(*ip)) == AnswerVerdict::Bogon {
        return None;
    }
    if *is_cn || any_public {
        Some(*ip)
    } else {
        None
    }
}

/// 异步向上游查询真实 IP (带 Single-Flight 防击穿并发聚合、双上游竞速与内存高速缓存)。
/// 仅返回可信中国大陆公网 IP ([`AnswerVerdict::Cn`]); 境外公网 IP 仍以
/// is_direct=false 写入 direct_cache 并在此返回 None。
pub async fn resolve_upstream(domain: &str) -> Option<std::net::Ipv4Addr> {
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    resolve_upstream_shared(&domain_clean, false, || {
        resolve_upstream_internal(&domain_clean)
    })
    .await
}

/// [全局直连模式专用] 异步向上游查询真实 IP: 与 [`resolve_upstream`] 不同,
/// 境外公网 IP (NonCn 应答 / is_direct=false 缓存条目) 同样作为合法公网直连
/// 目标返回; Bogon (私有/保留/投毒) 应答仍任何模式一律丢弃 (SSRF 防线)。
/// ⚠️ 仅供 `DecisionSource::GlobalMode` (全局直连 mode 2) 数据面调用;
/// Rule 模式调用此函数会破坏「境外域名绝不直连」的防泄露防线。
pub async fn resolve_upstream_any_public(domain: &str) -> Option<std::net::Ipv4Addr> {
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    resolve_upstream_shared(&domain_clean, true, || {
        resolve_upstream_internal(&domain_clean)
    })
    .await
}

async fn resolve_upstream_shared<F, Fut>(
    domain: &str,
    any_public: bool,
    resolver: F,
) -> Option<std::net::Ipv4Addr>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = FlightValue>,
{
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    // 1. 优先查高速缓存
    {
        let map = direct_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ip, is_direct, at)) = map.get(&domain_clean) {
            if at.elapsed() < CACHE_TTL {
                // Bogon 防线: 复检条目, 若为私有/保留/Bogon 地址一律丢弃
                // (正常写入路径已先分类, 此处为防御性兜底)。
                if classify_upstream_answer(std::net::IpAddr::V4(*ip)) == AnswerVerdict::Bogon {
                    tracing::debug!(
                        "[TUN-DNS] 直连 DNS 缓存条目复检为 Bogon, 丢弃: {} → {}",
                        domain_clean,
                        ip
                    );
                    return None;
                }
                if *is_direct {
                    tracing::debug!("[TUN-DNS] 命中直连 DNS 缓存: {} → {}", domain_clean, ip);
                    return Some(*ip);
                }
                if any_public {
                    // 全局直连模式: 非直连条目 (境外公网 IP) 也是合法公网直连目标
                    tracing::debug!(
                        "[TUN-DNS] 命中非直连公网缓存 (全局直连): {} → {}",
                        domain_clean,
                        ip
                    );
                    return Some(*ip);
                }
                // 非直连条目 (境外公网 IP, 已确认非可信直连目标): 直接返回 None,
                // 既绝不可当作直连 IP 返回, 也不再重打上游 UDP (防重询风暴)。
                return None;
            }
        }
    }

    // 2. 短时负缓存: 多数上游已确认 NXDOMAIN/NODATA, 直接 0ms 返回, 避免反复重打 4 路 UDP
    if is_in_negative_cache(&domain_clean) {
        tracing::debug!("[TUN-DNS] 命中负缓存 (NXDOMAIN/NODATA): {}", domain_clean);
        return None;
    }

    // 3. Single-Flight 并发防击穿: 若同一域名已有解析任务在进行，挂载监听其结果，避免重复发包。
    //    通道传递 (IP, is_cn) 元组, 使 resolve_upstream 与 resolve_upstream_any_public
    //    共享同一防击穿通道且按各自语义过滤互不污染。
    let (mut rx, guard, tx) = {
        let mut flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing_rx) = flights.get(&domain_clean) {
            (existing_rx.clone(), None, None)
        } else {
            let (tx, rx) = watch::channel::<FlightValue>(None);
            flights.insert(domain_clean.clone(), rx.clone());
            let guard = FlightGuard {
                domain: domain_clean.clone(),
                rx: rx.clone(),
            };
            (rx, Some(guard), Some(tx))
        }
    };

    if guard.is_none() {
        // 等待发起者解析完成
        if rx.borrow().is_none() {
            let _ = tokio::time::timeout(Duration::from_millis(1500), rx.changed()).await;
        }
        // 等待方按自身语义过滤: Bogon 任何模式丢弃; Rule 模式过滤境外公网 IP
        return filter_flight_value(&rx.borrow(), any_public);
    }

    // 发起者持有 guard: 若在此被 cancel / drop / panic，FlightGuard 会在 Drop 时自动将 domain 从 flight_map 中清理，杜绝泄漏
    let result = resolver().await;

    // 广播结果并显式 drop guard (Drop 内会从 flight_map 移除)
    if let Some(tx) = tx {
        let _ = tx.send(result);
    }
    drop(guard);

    // 发起者同样按自身语义过滤
    filter_flight_value(&result, any_public)
}

/// 测试钩子 (Rule 模式语义): 允许注入自定义 resolver。
/// resolver 返回的 IP 被视为已确认的可信直连目标透传 (与历史行为一致)。
#[cfg(test)]
pub(crate) async fn resolve_upstream_with<F, Fut>(
    domain: &str,
    resolver: F,
) -> Option<std::net::Ipv4Addr>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<std::net::Ipv4Addr>>,
{
    resolve_upstream_shared(domain, false, || async move {
        resolver().await.map(|ip| (ip, true))
    })
    .await
}

/// 测试钩子 (全局直连模式语义): 允许注入自定义 resolver 覆盖
/// NonCn / Bogon 场景 (resolver 返回 (IP, is_cn) 元组)。
#[cfg(test)]
pub(crate) async fn resolve_upstream_any_public_with<F, Fut>(
    domain: &str,
    resolver: F,
) -> Option<std::net::Ipv4Addr>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = FlightValue>,
{
    let domain_clean = domain.trim_end_matches('.').to_ascii_lowercase();
    resolve_upstream_shared(&domain_clean, true, resolver).await
}

async fn resolve_upstream_internal(domain: &str) -> FlightValue {
    // [TUN-10] 入口记录缓存代次: 解析期间若发生 clear_direct_cache()
    // (切网/VPN 重连), 代次递增, 写缓存前校验不通过将放弃回写,
    // 防止旧网络的解析结果被写回新缓存。
    let req_gen = DNS_CACHE_GEN.load(std::sync::atomic::Ordering::Acquire);

    // 限制同时进行的上游 DNS UDP Socket 并发总数不超过 256 个
    static DNS_UPSTREAM_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(256);
    let _permit =
        match tokio::time::timeout(Duration::from_millis(1500), DNS_UPSTREAM_SEM.acquire()).await {
            Ok(Ok(p)) => p,
            _ => {
                tracing::warn!("[TUN-DNS] 上游直连解析并发达到上限 (256 并发)，触发快速降级");
                return None;
            }
        };

    let sock = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("[TUN-DNS] 上游 UDP socket 创建失败: {e}");
            return None;
        }
    };
    // protect: 走真实网络 (否则被 TUN 卷回)
    crate::protect::protect(std::os::unix::io::AsRawFd::as_raw_fd(&sock));
    let id = fastrand::u16(..);
    let query = build_a_query(domain, id);
    let primary_dns = get_direct_dns();

    // 4路极速竞速上游 (覆盖阿里、腾讯、火山引擎/字节、114，消除单节点抖动与网络丢包)
    let up1 = std::net::SocketAddr::from((primary_dns, 53));
    let up2 = std::net::SocketAddr::from((std::net::Ipv4Addr::new(119, 29, 29, 29), 53));
    let up3 = std::net::SocketAddr::from((std::net::Ipv4Addr::new(180, 184, 1, 1), 53));
    let up4 = std::net::SocketAddr::from((std::net::Ipv4Addr::new(114, 114, 114, 114), 53));

    // 唯一上游集合 (primary_dns 与后 3 路之一相同时避免重复发包/重复计票)
    let unique_upstreams: Vec<std::net::SocketAddr> = {
        let mut seen: Vec<std::net::SocketAddr> = Vec::with_capacity(4);
        for up in [up1, up2, up3, up4] {
            if !seen.contains(&up) {
                seen.push(up);
            }
        }
        seen
    };
    // 负应答法定票数: 至少 2 个不同上游达成一致才确认, 防止单一上游异常误杀
    let neg_quorum = unique_upstreams.len().min(2);
    let mut neg_voters: Vec<std::net::SocketAddr> = Vec::new();

    // 第一轮极速并发广播
    for up in &unique_upstreams {
        let _ = sock.send_to(&query, *up).await;
    }

    let mut buf = [0u8; 1024];
    let start_time = std::time::Instant::now();

    // 采用带快速重传的抢答循环 (350ms 内未收到应答立即重传广播，总超时 1200ms)
    for attempt in 0..2 {
        let wait_dur = if attempt == 0 {
            Duration::from_millis(350)
        } else {
            Duration::from_millis(850)
        };
        let deadline = tokio::time::Instant::now() + wait_dur;

        while tokio::time::Instant::now() < deadline {
            let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remain.is_zero() {
                break;
            }
            match tokio::time::timeout(remain, sock.recv_from(&mut buf)).await {
                Ok(Ok((v, from))) => {
                    if unique_upstreams.contains(&from)
                        && v >= 2
                        && u16::from_be_bytes([buf[0], buf[1]]) == id
                    {
                        // [NEW-03] Question 名校验: 应答的 QNAME 必须与查询一致
                        // (忽略大小写与末尾 `.`) 且 QTYPE 为 A (1),
                        // 不匹配即视为同 txid 错名投毒包, 直接丢弃。
                        if !response_matches_question(&buf[..v], domain, 1) {
                            tracing::warn!(
                                "[TUN-DNS] 上游应答 Question 名/类型与查询不符 (疑似同 txid 投毒), 已丢弃"
                            );
                            tracing::debug!(
                                "[TUN-DNS] Question 不符详情: domain={}, from={}",
                                domain,
                                from
                            );
                            continue;
                        }
                        let qname_end = skip_dns_name(&buf[..v], 12).map(|end| end - 12);
                        if let Some(qlen) = qname_end {
                            if let Some(ip) = parse_a_answer(&buf[..v], qlen) {
                                let direct_v4 = std::net::Ipv4Addr::from(ip);
                                let ip_addr = std::net::IpAddr::V4(direct_v4);
                                // 防投毒与防重绑定守卫: 私有/保留/Bogon 应答仅记日志并
                                // 丢弃本包 (继续等待其他合法上游应答), 绝不写入直连缓存、
                                // 绝不作为直连 IP 返回 (SSRF 防线)。
                                match classify_upstream_answer(ip_addr) {
                                    AnswerVerdict::Bogon => {
                                        tracing::warn!(
                                            "[TUN-DNS] 上游解析出私有/保留/Bogon IP (疑似污染劫持), 已丢弃该应答"
                                        );
                                        tracing::debug!(
                                            "[TUN-DNS] Bogon 详情: ip={}, domain={}",
                                            direct_v4,
                                            domain
                                        );
                                        continue;
                                    }
                                    AnswerVerdict::Cn => {
                                        // [TUN-10] 代次校验: 解析期间若已清缓存则放弃写入
                                        insert_direct_cache_with_gen(
                                            domain.to_string(),
                                            direct_v4,
                                            true,
                                            req_gen,
                                        );
                                        tracing::debug!(
                                            "[TUN-DNS] 上游直连解析成功 (4路竞速抢答): {} → {} (耗时: {}ms, 胜出上游: {})",
                                            domain,
                                            direct_v4,
                                            start_time.elapsed().as_millis(),
                                            from
                                        );
                                        return Some((direct_v4, true));
                                    }
                                    AnswerVerdict::NonCn => {
                                        // 境外公网 IP: 仅缓存为非直连 (is_direct=false, 供
                                        // is_dynamic_direct_domain 识别, 切回 Rule 模式后绝不会
                                        // 把境外域名误学成国内直连); 全局直连模式可经
                                        // resolve_upstream_any_public 作直连目标, Rule 模式的
                                        // resolve_upstream 则过滤为 None (上层平滑回退代理)。
                                        insert_direct_cache_with_gen(
                                            domain.to_string(),
                                            direct_v4,
                                            false,
                                            req_gen,
                                        );
                                        tracing::debug!(
                                            "[TUN-DNS] 上游解析出非国内公网 IP ({})，标记为非直连: {}",
                                            direct_v4,
                                            domain
                                        );
                                        return Some((direct_v4, false));
                                    }
                                }
                            }
                        }
                        // NXDOMAIN / NODATA 多数确认: 不再干等 350ms 重传与 1200ms 超时
                        if is_negative_dns_reply(&buf[..v]) && !neg_voters.contains(&from) {
                            neg_voters.push(from);
                            if neg_voters.len() >= neg_quorum {
                                // [TUN-10] 代次校验: 解析期间若已清缓存则放弃写入
                                insert_negative_cache_with_gen(domain, req_gen);
                                tracing::debug!(
                                    "[TUN-DNS] 上游多数确认无 A 记录/NXDOMAIN ({}ms, {}/{}): {}",
                                    start_time.elapsed().as_millis(),
                                    neg_voters.len(),
                                    unique_upstreams.len(),
                                    domain
                                );
                                return None;
                            }
                        }
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => break, // timeout for this slice
            }
        }

        // 若首轮 350ms 未收到任何有效回包，触发快速重传
        if attempt == 0 {
            for up in &unique_upstreams {
                let _ = sock.send_to(&query, *up).await;
            }
        }
    }

    tracing::warn!(
        "[TUN-DNS] 4路竞速直连解析超时 ({}ms): {}",
        start_time.elapsed().as_millis(),
        domain
    );
    None
}

/// 构造应答: A → 给定 IP; AAAA/其他 → 空 answer (NOERROR); rcode=3 → SERVFAIL
/// (隧道也不可用时的快速失败, 避免客户端连必死的 fake-IP 白等)。
fn build_response(
    query: &[u8],
    domain: &str,
    qtype: u16,
    a_record: Option<[u8; 4]>,
    question_len: usize,
    rcode: u8,
) -> Option<Vec<u8>> {
    if query.len() < 12 || question_len < 13 || question_len > query.len() {
        return None;
    }
    let id = &query[0..2];
    let question = &query[12..question_len];

    let mut resp = Vec::with_capacity(12 + question.len() + 16);
    resp.extend_from_slice(id);
    resp.extend_from_slice(&[0x81, 0x80 | (rcode & 0x0F)]);
    resp.extend_from_slice(&[0, 1]);
    if a_record.is_some() {
        resp.extend_from_slice(&[0, 1]);
    } else {
        resp.extend_from_slice(&[0, 0]);
    }
    resp.extend_from_slice(&[0, 0, 0, 0]);
    resp.extend_from_slice(question);

    if let Some(ip) = a_record {
        resp.extend_from_slice(&[0xC0, 0x0C]);
        resp.extend_from_slice(&qtype.to_be_bytes());
        resp.extend_from_slice(&[0, 1]); // IN
                                         // Fake-IP 应答采用 DNS_RESPONSE_TTL (1s) 极短 TTL: 用户断开 VPN 后系统及各 App
                                         // 的 DNS 缓存 1 秒内失效并回落真实网络 DNS, 彻底杜绝 Fake-IP 污染 (Surge/Clash 标准)
        resp.extend_from_slice(&DNS_RESPONSE_TTL.to_be_bytes()); // TTL = 1s (DNS_RESPONSE_TTL)
        resp.extend_from_slice(&[0, 4]);
        resp.extend_from_slice(&ip);
    }
    let _ = domain;
    Some(resp)
}

/// 解析 DNS 查询, 返回 (QNAME, QTYPE, question 段长度)。
fn parse_query(buf: &[u8]) -> Option<(String, u16, usize)> {
    if buf.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]);
    if qdcount < 1 {
        return None;
    }
    let mut off = 12usize;
    let mut labels = Vec::new();
    loop {
        let len = *buf.get(off)? as usize;
        off += 1;
        if len == 0 {
            break;
        }
        if len > 63 || off + len > buf.len() {
            return None;
        }
        labels.push(&buf[off..off + len]);
        off += len;
    }
    if off + 4 > buf.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([buf[off], buf[off + 1]]);
    let mut name = String::new();
    for (i, l) in labels.iter().enumerate() {
        if i > 0 {
            name.push('.');
        }
        for &b in l.iter() {
            name.push(b as char);
        }
    }
    Some((name.to_ascii_lowercase(), qtype, off + 4))
}

/// 把应答写回 TUN 的公共封装。
#[allow(clippy::too_many_arguments)]
fn send_dns_reply(
    stack: &TunStack,
    client: std::net::SocketAddr,
    server: std::net::SocketAddr,
    query: &[u8],
    domain: &str,
    qtype: u16,
    a: Option<[u8; 4]>,
    question_len: usize,
) {
    send_dns_reply_rcode(
        stack,
        client,
        server,
        query,
        domain,
        qtype,
        a,
        question_len,
        0,
    );
}

/// 带 RCODE 的应答封装 (rcode=3 用于 SERVFAIL)。
#[allow(clippy::too_many_arguments)]
fn send_dns_reply_rcode(
    stack: &TunStack,
    client: std::net::SocketAddr,
    server: std::net::SocketAddr,
    query: &[u8],
    domain: &str,
    qtype: u16,
    a: Option<[u8; 4]>,
    question_len: usize,
    rcode: u8,
) {
    if let Some(resp) = build_response(query, domain, qtype, a, question_len, rcode) {
        if let Some(pkt) = crate::tun::udp::build_reply_ip_public(server, client, &resp) {
            stack.write_raw(&pkt);
        }
    }
}

/// DNS 查询计数 (流量监测用)。
pub static DNS_QUERIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// DNS 查询入口 (mod.rs 调用): 全量 Fake-IP 极速架构 (0ms 秒回，彻底免疫 GFW 污染与排队)。
pub fn handle_dns_query(
    stack: Arc<TunStack>,
    client: std::net::SocketAddr,
    server: std::net::SocketAddr,
    query: &[u8],
) {
    use crate::direct;
    let Some((domain, qtype, question_len)) = parse_query(query) else {
        return;
    };
    DNS_QUERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let (decision, _, matched_rule) =
        direct::route_decision_sourced(Some(&domain), None, Some(53), Some("udp"));

    if decision == direct::RuleAction::Block {
        let (cid, _conn_up, _conn_down, _) = crate::monitor::record_conn_start(
            "DNS",
            &format!("{domain}:53"),
            &client.ip().to_string(),
            &matched_rule,
            "BLOCK",
        );
        tracing::info!(
            "[TUN-DNS] 规则拦截 (Block): {} (qtype={}) from {}",
            domain,
            qtype,
            client
        );
        let a = if qtype == 1 { Some([0, 0, 0, 0]) } else { None };
        send_dns_reply(
            &stack,
            client,
            server,
            query,
            &domain,
            qtype,
            a,
            question_len,
        );
        crate::monitor::record_conn_close(cid, query.len() as u64, 64, "Blocked");
        return;
    }

    if qtype == 1 {
        // A 记录: 全量统一分配 Fake-IP (0ms 秒回，避免上游 DNS 排队与 GFW 污染注入系统 DNS 缓存)
        let a = stack
            .engine()
            .fake_ip_allocate(&domain)
            .map(|ip| ip.octets());
        let fake_ip_str = if let Some(ref oct) = a {
            tracing::debug!(
                "[TUN-DNS] Fake-IP 分配: {} → 198.18.{}.{} (qtype=1) from {}",
                domain,
                oct[2],
                oct[3],
                client
            );
            format!("198.18.{}.{}", oct[2], oct[3])
        } else {
            "198.18.0.2".to_string()
        };
        let (cid, _conn_up, _conn_down, _) = crate::monitor::record_conn_start(
            "DNS",
            &format!("{domain}:53"),
            &fake_ip_str,
            &matched_rule,
            "Fake-IP",
        );
        send_dns_reply(
            &stack,
            client,
            server,
            query,
            &domain,
            qtype,
            a,
            question_len,
        );
        crate::monitor::record_conn_close(cid, query.len() as u64, 64, "Resolved (Fake-IP)");

        // 异步预解析门控 (严防 DNS 泄露与 GFW 投毒):
        // 统一使用 direct::should_resolve_upstream 判定，严禁对未明确直连的境外长尾域名广播国内 UDP 53
        if crate::direct::should_resolve_upstream(&domain) {
            let d = domain.clone();
            tokio::spawn(async move {
                let _ = resolve_upstream(&d).await;
            });
        }
    } else {
        // 非 A 记录 (AAAA/HTTPS/TXT): 返回空应答 (NOERROR)，引导客户端立即回退 IPv4
        tracing::debug!(
            "[TUN-DNS] 非 A 记录查询: {} (type={}) from {} → 空应答",
            domain,
            qtype,
            client
        );
        send_dns_reply(
            &stack,
            client,
            server,
            query,
            &domain,
            qtype,
            None,
            question_len,
        );
    }
}

/// UDP DNS 应答 (兼容旧接口, TCP DNS relay 用; fake-IP 路径)。
pub fn answer_dns_udp(engine: &Engine, payload: &[u8]) -> Option<Vec<u8>> {
    let (domain, qtype, question_len) = parse_query(payload)?;
    debug!("[TUN-DNS] 查询 {} (type {})", domain, qtype);
    let a = if qtype == 1 {
        engine.fake_ip_allocate(&domain).map(|ip| ip.octets())
    } else {
        None
    };
    build_response(payload, &domain, qtype, a, question_len, 0)
}

/// [TUN-05] TCP DNS relay 并发连接上限: 防本地空闲 TCP:53 连接洪水耗尽内存与任务。
const TCP_DNS_MAX_CONCURRENT: usize = 32;
static TCP_DNS_SEM: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(TCP_DNS_MAX_CONCURRENT);

/// [TUN-11] TCP DNS 连接空闲/读取超时: 本地 TCP:53 连接长时间无读取进展即关闭,
/// 避免空闲连接永久占用 smoltcp socket 与 relay 任务。
const TCP_DNS_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// 发送一帧 DNS 应答 (2B 长度前缀 + payload); 写失败返回 false。
async fn write_framed_dns_response(stream: &mut TunTcpStream, resp: Vec<u8>) -> bool {
    use tokio::io::AsyncWriteExt;
    let mut framed = Vec::with_capacity(2 + resp.len());
    framed.extend_from_slice(&(resp.len() as u16).to_be_bytes());
    framed.extend_from_slice(&resp);
    stream.write_all(&framed).await.is_ok()
}

/// TCP DNS relay: 读 [2B len][query] → 回 [2B len][response] → 关闭。
pub async fn relay_tcp_dns(stack: Arc<TunStack>, handle: SocketHandle) {
    // [TUN-05] 并发门控: 超限时立即销毁 catcher socket 并移除管理表条目, 防泄漏顶满 MAX_TCP_SOCKETS
    let _permit = match TCP_DNS_SEM.try_acquire() {
        Ok(p) => p,
        Err(_) => {
            stack.abort_and_remove_handle(handle);
            debug!(
                "[TUN-DNS/TCP] 并发 relay 连接达到上限 ({}), 销毁 socket 并关闭本连接",
                TCP_DNS_MAX_CONCURRENT
            );
            return;
        }
    };
    let stream = match TunTcpStream::from_catcher(stack.clone(), handle).await {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut stream = stream;
    use tokio::io::AsyncReadExt;

    loop {
        let mut len_buf = [0u8; 2];
        // [TUN-11] 读取超时: 空闲超时即退出循环, 避免本地空闲 TCP:53 连接永久占内存和任务
        let len_ok = tokio::time::timeout(TCP_DNS_IDLE_TIMEOUT, stream.read_exact(&mut len_buf))
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false);
        if !len_ok {
            break;
        }
        let qlen = u16::from_be_bytes(len_buf) as usize;
        if qlen == 0 || qlen > 4096 {
            break;
        }
        let mut query = vec![0u8; qlen];
        let query_ok = tokio::time::timeout(TCP_DNS_IDLE_TIMEOUT, stream.read_exact(&mut query))
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false);
        if !query_ok {
            break;
        }
        // TCP DNS 也走分流: Block 裁决 → 上游真实解析 (仅可信 CN IP) → Fake-IP 兜底
        if let Some((domain, qtype, question_len)) = parse_query(&query) {
            let (decision, source, _matched_rule) =
                crate::direct::route_decision_sourced(Some(&domain), None, Some(53), Some("tcp"));
            if decision == crate::direct::RuleAction::Block {
                // 与 UDP handle_dns_query 拦截策略一致: A 回 0.0.0.0, 非 A 回空应答
                let a = if qtype == 1 { Some([0, 0, 0, 0]) } else { None };
                let resp =
                    build_response(&query, &domain, qtype, a, question_len, 0).unwrap_or_default();
                if !write_framed_dns_response(&mut stream, resp).await {
                    break;
                }
                continue;
            }
            if qtype == 1
                && decision == crate::direct::RuleAction::Direct
                && crate::tun::tcp::may_query_upstream(&domain, source)
            {
                if let Some(ip) = resolve_upstream(&domain).await {
                    // 仅当解析结果为可信中国大陆公网 IP 时才把真实 IP 返回给客户端
                    // (防投毒与境外泄露); 否则落入下方 Fake-IP 兜底。
                    if crate::direct::is_trustworthy_cn_answer(std::net::IpAddr::V4(ip)) {
                        let resp = build_response(
                            &query,
                            &domain,
                            qtype,
                            Some(ip.octets()),
                            question_len,
                            0,
                        )
                        .unwrap_or_default();
                        if !write_framed_dns_response(&mut stream, resp).await {
                            break;
                        }
                        continue;
                    }
                }
            }
        }
        let resp = answer_dns_udp(&stack.engine(), &query).unwrap_or_default();
        if !write_framed_dns_response(&mut stream, resp).await {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn dns_response_ttl_is_1s() {
        let query = build_a_query("example.com", 0x1234);
        let qname_end = {
            let mut p = 12usize;
            while p < query.len() && query[p] != 0 {
                p += 1 + query[p] as usize;
            }
            p - 12 + 1
        };
        let resp = build_response(
            &query,
            "example.com",
            1,
            Some([198, 18, 0, 2]),
            12 + qname_end + 4,
            0,
        )
        .unwrap();
        // A 记录部分: [C0 0C][00 01][00 01][TTL 4B][00 04][IP 4B]
        let a_offset = resp.len() - 16;
        let ttl_bytes = &resp[a_offset + 6..a_offset + 10];
        let ttl = u32::from_be_bytes([ttl_bytes[0], ttl_bytes[1], ttl_bytes[2], ttl_bytes[3]]);
        assert_eq!(ttl, 1, "Fake-IP 应答 TTL 必须为 1s");
    }

    #[test]
    fn servfail_rcode_is_3() {
        let query = build_a_query("example.com", 0x5678);
        let qname_end = {
            let mut p = 12usize;
            while p < query.len() && query[p] != 0 {
                p += 1 + query[p] as usize;
            }
            p - 12 + 1
        };
        // rcode=3 → flags 低字节 0x80|0x03 = 0x83 (0x8183 = SERVFAIL, RA 置位)
        let resp = build_response(&query, "example.com", 1, None, 12 + qname_end + 4, 3).unwrap();
        assert_eq!(resp[2], 0x81, "QR+RD");
        assert_eq!(resp[3], 0x83, "RA + RCODE=3 (SERVFAIL)");
        assert_eq!(resp[6], 0, "ANSWER 数必须为 0 (SERVFAIL 无答案)");
        // rcode=0 时 flags 应为 0x8180 (NOERROR)
        let ok = build_response(&query, "example.com", 1, None, 12 + qname_end + 4, 0).unwrap();
        assert_eq!(ok[3], 0x80, "NOERROR");
    }

    #[test]
    fn test_set_dns_idempotent() {
        let _guard = crate::direct::acquire_test_guard();

        // 记录原值, 测试结束后恢复, 避免污染依赖默认 DNS 的其他测试
        let orig_direct = get_direct_dns();
        let orig_remote = get_remote_dns();

        // RFC 5737 TEST-NET-2 保留地址 (198.51.100.0/24)
        let ip_a = std::net::Ipv4Addr::new(198, 51, 100, 1);
        let ip_b = std::net::Ipv4Addr::new(198, 51, 100, 2);

        // 1. 同 IP 重复 set_direct_dns: 幂等, 绝不清空既有 direct_cache
        set_direct_dns(ip_a);
        insert_direct_cache("idempotent.example.com".to_string(), ip_a, true);
        set_direct_dns(ip_a);
        assert!(
            direct_dns_lookup("idempotent.example.com").is_some(),
            "同 IP 调用 set_direct_dns 不得清空 direct_cache"
        );

        // 2. 换 IP 调用 set_direct_dns: 清空缓存并更新
        set_direct_dns(ip_b);
        assert!(
            direct_dns_lookup("idempotent.example.com").is_none(),
            "更换直连 DNS IP 必须清空 direct_cache"
        );
        assert_eq!(get_direct_dns(), ip_b);

        // 3. 同 IP 调用 set_remote_dns 幂等, 换 IP 正常更新
        let remote_a = std::net::IpAddr::V4(ip_a);
        let remote_b = std::net::IpAddr::V4(ip_b);
        set_remote_dns(remote_a);
        set_remote_dns(remote_a);
        assert_eq!(get_remote_dns(), remote_a);
        set_remote_dns(remote_b);
        assert_eq!(get_remote_dns(), remote_b);

        // 恢复原 DNS 设置并清空缓存
        set_direct_dns(orig_direct);
        set_remote_dns(orig_remote);
        clear_direct_cache();
    }

    #[test]
    fn direct_cache_clear_works() {
        let _guard = crate::direct::acquire_test_guard();
        clear_direct_cache();
        {
            let mut map = direct_cache().lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                "baidu.com".to_string(),
                (
                    std::net::Ipv4Addr::new(220, 181, 38, 148),
                    true,
                    Instant::now(),
                ),
            );
        }
        assert!(direct_dns_lookup("baidu.com").is_some());
        assert_eq!(is_dynamic_direct_domain("baidu.com"), Some(true));
        clear_direct_cache();
        assert!(direct_dns_lookup("baidu.com").is_none());
        assert_eq!(is_dynamic_direct_domain("baidu.com"), None);
    }

    #[test]
    fn test_direct_cache_positive_and_negative_and_normalization() {
        let _guard = crate::direct::acquire_test_guard();
        clear_direct_cache();

        // 1. 正向直连缓存 (国内 IP)
        let cn_ip = std::net::Ipv4Addr::new(220, 181, 38, 148);
        insert_direct_cache("Api.Bilibili.Com.".to_string(), cn_ip, true);

        // 验证大小写与尾点完全归一化
        assert_eq!(
            direct_dns_lookup("api.bilibili.com"),
            Some(std::net::IpAddr::V4(cn_ip))
        );
        assert_eq!(
            direct_dns_lookup("API.BILIBILI.COM."),
            Some(std::net::IpAddr::V4(cn_ip))
        );
        assert_eq!(is_dynamic_direct_domain("api.bilibili.com"), Some(true));
        assert_eq!(is_dynamic_direct_domain("API.BILIBILI.COM."), Some(true));

        // 2. 负向缓存 (非国内 IP 或 GFW 投毒 IP)
        let foreign_ip = std::net::Ipv4Addr::new(8, 8, 8, 8);
        insert_direct_cache("Foreign.Example.Org".to_string(), foreign_ip, false);

        // [TUN-02] 非直连条目 (is_direct==false) 绝不会被 direct_dns_lookup 当作直连目标返回
        assert_eq!(direct_dns_lookup("foreign.example.org"), None);
        assert_eq!(is_dynamic_direct_domain("foreign.example.org"), Some(false));

        // 3. 验证路由决策：正向命中 Direct，负向不短路回退至 Default Proxy
        let (act_cn, _, _) = crate::direct::route_decision_sourced(
            Some("api.bilibili.com"),
            None,
            Some(443),
            Some("tcp"),
        );
        assert_eq!(act_cn, crate::direct::RuleAction::Direct);

        let (act_neg, _, rule_neg) = crate::direct::route_decision_sourced(
            Some("foreign.example.org"),
            None,
            Some(443),
            Some("tcp"),
        );
        assert_eq!(act_neg, crate::direct::RuleAction::Proxy);
        assert_eq!(rule_neg, "Default Proxy");

        // 验证强证据优先: 若域名负向缓存，但实际目标 IP 为国内合法 IP (is_cn_ip)，强证据推翻负缓存，放行直连
        let real_cn_target = std::net::IpAddr::V4(std::net::Ipv4Addr::new(223, 5, 5, 5));
        let (act_override, _, rule_override) = crate::direct::route_decision_sourced(
            Some("foreign.example.org"),
            Some(real_cn_target),
            Some(443),
            Some("tcp"),
        );
        assert_eq!(act_override, crate::direct::RuleAction::Direct);
        assert_eq!(rule_override, "CN IP (Direct)");

        // 4. 防投毒验证: GFW 注入 bogon IP (243.185.187.39) 必须被 is_trustworthy_cn_answer 严格拒绝
        let bogon_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(243, 185, 187, 39));
        assert!(
            !crate::direct::is_trustworthy_cn_answer(bogon_ip),
            "GFW 注入 Bogon IP 绝不可作为国内直连证据！"
        );

        clear_direct_cache();
    }

    #[test]
    fn test_dns_learning_gate_excludes_default_direct() {
        let _guard = crate::direct::acquire_test_guard();
        let _ = crate::direct::set_custom_rules(r#"{"rules": [], "default_action": "direct"}"#);

        // 1. 未命中规则的未知境外域名 (如 obscure.example.org)
        let domain = "obscure.example.org";
        let (decision, _, matched_rule) =
            crate::direct::route_decision_sourced(Some(domain), None, Some(53), Some("udp"));
        assert_eq!(decision, crate::direct::RuleAction::Direct);
        assert_eq!(matched_rule, "Default Direct");

        // 验证生产门控函数: 即使 default_action 为 direct，未显式匹配直连的境外域名绝不向国内 UDP 53 解析！
        assert!(
            !crate::direct::should_resolve_upstream(domain),
            "default_action 为 direct 时的兜底域名绝不能向国内 UDP 53 广播泄漏！"
        );

        // 2. 验证显式国内域名与国别 TLD 能够正确放行预解析
        assert!(crate::direct::should_resolve_upstream("bilibili.com"));
        assert!(crate::direct::should_resolve_upstream("test.cn"));
        assert!(crate::direct::should_resolve_upstream("TEST.CN."));

        // 3. 验证已知境外主流域名绝不触发解析
        assert!(!crate::direct::should_resolve_upstream("google.com"));
        assert!(!crate::direct::should_resolve_upstream("twitter.com"));
    }

    #[tokio::test]
    async fn test_flight_map_raii_cleanup_on_cancel() {
        let _guard = crate::direct::acquire_test_guard();
        clear_direct_cache();
        let domain = "cancel-test.example.com";
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();

        // 验证取消执行时，FlightGuard 自动将 domain 从 flight_map 中清理
        let handle = tokio::spawn(async move {
            let _ = resolve_upstream_with(domain, || async move {
                let _ = started_tx.send(());
                std::future::pending::<Option<std::net::Ipv4Addr>>().await
            })
            .await;
        });

        // 确保上游解析已调度且条目已确实插入 flight_map
        started_rx.await.expect("任务必须成功启动并挂起");
        {
            let flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                flights.contains_key(domain),
                "挂起期间 flight_map 必须包含该域名条目"
            );
        }

        // 中止任务 (模拟 VPN 重连、任务被 drop、超时中止等场景)
        handle.abort();
        let _ = handle.await;

        // 验证 flight_map 中该域名条目已被自动清理，不留残余
        let flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !flights.contains_key(domain),
            "FlightGuard 必须在任务 abort/cancel 时自动将 domain 从 flight_map 中清除！"
        );
    }

    #[test]
    fn test_flight_guard_does_not_remove_other_entry() {
        let _guard = crate::direct::acquire_test_guard();
        clear_direct_cache();
        let domain = "stale-guard.example.com".to_string();

        // 模拟第 1 个发起方插入 channel A 并创建 guard A
        let (tx_a, rx_a) = watch::channel(None);
        let guard_a = FlightGuard {
            domain: domain.clone(),
            rx: rx_a.clone(),
        };
        {
            let mut flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
            flights.insert(domain.clone(), rx_a);
        }

        // 模拟 VPN 重连/断开清空缓存与 flight_map
        clear_direct_cache();

        // 模拟第 2 个新发起方为同一域名插入 channel B 并创建 guard B
        let (tx_b, rx_b) = watch::channel(None);
        let guard_b = FlightGuard {
            domain: domain.clone(),
            rx: rx_b.clone(),
        };
        {
            let mut flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
            flights.insert(domain.clone(), rx_b.clone());
        }

        // 旧 guard A 此时发生 drop (如旧任务超时退出或取消)
        drop(guard_a);

        // 验证: 旧 guard A 绝不能删掉新发起方 B 的条目！
        {
            let flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                flights.contains_key(&domain),
                "旧 guard drop 不得删除新发起方插入的同名条目"
            );
            assert!(
                flights.get(&domain).unwrap().same_channel(&rx_b),
                "flight_map 中保留的必须是新发起方 B 的 receiver"
            );
        }

        // 当新 guard B drop 时，条目才被正常清理
        drop(guard_b);
        {
            let flights = flight_map().lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                !flights.contains_key(&domain),
                "自己的 guard B drop 时应当清理条目"
            );
        }
        drop(tx_a);
        drop(tx_b);
    }

    #[test]
    fn test_is_negative_dns_reply() {
        // 最小 12B DNS 响应头: ID(2) + flags(2) + QD(2) + AN(2) + NS(2) + AR(2)
        let mut buf = [0u8; 12];
        // QR + RD
        buf[2] = 0x81;
        // RCODE=3 (NXDOMAIN) → true
        buf[3] = 0x83;
        assert!(is_negative_dns_reply(&buf));
        // RCODE=0 & ancount=0 (NOERROR + NODATA) → true
        buf[3] = 0x80;
        buf[6..8].copy_from_slice(&0u16.to_be_bytes());
        assert!(is_negative_dns_reply(&buf));
        // RCODE=0 & ancount=1 (含回答记录) → false
        buf[6..8].copy_from_slice(&1u16.to_be_bytes());
        assert!(!is_negative_dns_reply(&buf));
        // RCODE=2 (SERVFAIL) → false
        buf[3] = 0x82;
        buf[6..8].copy_from_slice(&0u16.to_be_bytes());
        assert!(!is_negative_dns_reply(&buf));
        // 不足 12B → false
        assert!(!is_negative_dns_reply(&buf[..11]));
    }

    #[tokio::test]
    async fn test_negative_cache_short_circuits_and_clears() {
        let _guard = crate::direct::acquire_test_guard();
        clear_direct_cache();

        let domain = "nx.example.test";
        insert_negative_cache(domain);

        // 负缓存命中: 直接返回 None 且不调用 resolver 闭包
        let mut called = false;
        let result = resolve_upstream_with(domain, || {
            called = true;
            std::future::ready(Some(std::net::Ipv4Addr::new(192, 0, 2, 1)))
        })
        .await;
        assert!(result.is_none());
        assert!(!called, "负缓存命中时绝不能触发上游解析");

        // clear_direct_cache 同步清空负缓存后, resolver 闭包应正常被调用
        clear_direct_cache();
        let mut called2 = false;
        let result2 = resolve_upstream_with(domain, || {
            called2 = true;
            std::future::ready(Some(std::net::Ipv4Addr::new(192, 0, 2, 1)))
        })
        .await;
        assert_eq!(result2, Some(std::net::Ipv4Addr::new(192, 0, 2, 1)));
        assert!(called2, "负缓存清空后必须正常调用 resolver 闭包");

        clear_direct_cache();
    }

    /// [TUN-02] direct_dns_lookup 仅对 is_direct==true 条目返回 Some(ip);
    /// 非直连条目绝不会被当作直连目标返回 (SSRF 防线)。
    #[test]
    fn direct_dns_lookup_requires_is_direct() {
        let _guard = crate::direct::acquire_test_guard();
        clear_direct_cache();

        insert_direct_cache(
            "direct-ok.example.com".to_string(),
            Ipv4Addr::new(203, 0, 113, 10),
            true,
        );
        insert_direct_cache(
            "non-direct.example.com".to_string(),
            Ipv4Addr::new(203, 0, 113, 11),
            false,
        );

        assert_eq!(
            direct_dns_lookup("direct-ok.example.com"),
            Some(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)))
        );
        // 非直连条目: 绝不可被 resolve_direct_target 当作直连目标返回
        assert_eq!(direct_dns_lookup("non-direct.example.com"), None);
        // 但仍可供 is_dynamic_direct_domain 识别为非直连
        assert_eq!(
            is_dynamic_direct_domain("non-direct.example.com"),
            Some(false)
        );

        clear_direct_cache();
    }

    /// [全局直连模式] resolve_upstream_any_public: NonCn (境外公网) IP 同样作为
    /// 合法直连目标返回, 但缓存写入仍为 is_direct=false (切回 Rule 模式后境外
    /// 域名绝不会误学成国内直连, direct_dns_lookup 与 resolve_upstream 仍拒绝);
    /// Bogon (私有/回环/Fake-IP) 任何模式一律拒绝 (SSRF 防线)。
    #[tokio::test]
    async fn test_resolve_upstream_any_public_non_cn_and_bogon() {
        let _guard = crate::direct::acquire_test_guard();
        clear_direct_cache();

        // 1. NonCn 境外公网 IP (RFC 5737 TEST-NET-3): any_public 正常返回
        let non_cn = Ipv4Addr::new(203, 0, 113, 10);
        let result = resolve_upstream_any_public_with("noncn.example.test", || {
            std::future::ready(Some((non_cn, false)))
        })
        .await;
        assert_eq!(result, Some(non_cn), "全局直连模式必须能解析出境外公网 IP");

        // 2. 缓存写入语义: NonCn 分支以 is_direct=false 写入 (与生产路径一致)
        insert_direct_cache("noncn-cached.example.test".to_string(), non_cn, false);
        // Rule 模式 direct_dns_lookup 仍拒绝 (SSRF 防线)
        assert_eq!(
            direct_dns_lookup("noncn-cached.example.test"),
            None,
            "境外公网 IP 条目绝不可在 Rule 模式被当作直连目标返回"
        );
        // Rule 模式 resolve_upstream 仍拒绝 (且不重打上游)
        let mut called = false;
        let result_rule = resolve_upstream_with("noncn-cached.example.test", || {
            called = true;
            std::future::ready(None)
        })
        .await;
        assert_eq!(result_rule, None);
        assert!(
            !called,
            "非直连缓存条目命中后绝不可再触发上游重询 (防重询风暴)"
        );

        // 3. any_public 缓存快路径: 命中 is_direct=false 条目直接返回 (不重打上游)
        let mut called2 = false;
        let result_any = resolve_upstream_any_public_with("noncn-cached.example.test", || {
            called2 = true;
            std::future::ready(None)
        })
        .await;
        assert_eq!(result_any, Some(non_cn));
        assert!(
            !called2,
            "any_public 必须直接命中 is_direct=false 缓存条目, 不重打上游"
        );

        // 4. Bogon 拒绝: 私有/回环/Fake-IP 任何模式一律丢弃 (SSRF 防线)
        for bogon in [
            Ipv4Addr::new(127, 0, 0, 1),   // Loopback
            Ipv4Addr::new(192, 168, 1, 1), // 私有局域网
            Ipv4Addr::new(198, 18, 0, 1),  // Fake-IP 虚拟网段 (自环/投毒)
        ] {
            let result = resolve_upstream_any_public_with("bogon.example.test", || {
                std::future::ready(Some((bogon, true)))
            })
            .await;
            assert_eq!(
                result, None,
                "Bogon IP {bogon} 在全局直连模式下也必须被拒绝"
            );
        }

        clear_direct_cache();
    }

    /// [TUN-02] 上游 A 记录应答核心裁决 (纯函数): 私有/Bogon 投毒丢弃、
    /// 国内公网 IP 标直连、境外公网 IP 标非直连。
    #[test]
    fn test_classify_upstream_answer_verdicts() {
        // 私有/保留/Bogon 投毒应答: 整包丢弃 (绝不缓存、绝不返回)
        for octets in [
            [127, 0, 0, 1],    // Loopback
            [10, 0, 0, 1],     // RFC 1918
            [0, 0, 0, 0],      // "This network"
            [240, 0, 0, 1],    // Reserved/Bogon
            [192, 168, 1, 1],  // 私有局域网
            [169, 254, 10, 1], // Link-local
            [198, 18, 0, 1],   // Fake-IP 虚拟网段 (自环/投毒注入)
        ] {
            let ip = IpAddr::V4(Ipv4Addr::from(octets));
            assert_eq!(
                classify_upstream_answer(ip),
                AnswerVerdict::Bogon,
                "{ip} 必须被判定为 Bogon 投毒并丢弃"
            );
        }
        // 国内公网 IP: 可直连
        assert_eq!(
            classify_upstream_answer(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5))),
            AnswerVerdict::Cn
        );
        // 境外公网 IP / 文档保留地址: 非直连 (仅缓存 is_direct=false)
        // RFC 5737 TEST-NET-1
        assert_eq!(
            classify_upstream_answer(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
            AnswerVerdict::NonCn
        );
        assert_eq!(
            classify_upstream_answer(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
            AnswerVerdict::NonCn
        );
    }

    /// [NEW-03] 上游应答 Question 名校验: QNAME 必须与查询一致 (忽略大小写与
    /// 末尾点), QTYPE 必须为 A; 错名/错类型/畸形包一律丢弃。
    #[test]
    fn test_response_matches_question() {
        let query = build_a_query("example.com", 0x1234);
        let qname_len = {
            let mut p = 12usize;
            while p < query.len() && query[p] != 0 {
                p += 1 + query[p] as usize;
            }
            p + 1 - 12
        };
        // 正常 A 应答: QNAME 匹配 (含大小写/尾点变体) → 通过校验
        let resp = build_response(&query, "example.com", 1, None, 12 + qname_len + 4, 0).unwrap();
        assert!(response_matches_question(&resp, "example.com", 1));
        assert!(response_matches_question(&resp, "EXAMPLE.COM.", 1));
        // QNAME 不匹配: 同 txid 错名 → 投毒, 丢弃
        assert!(!response_matches_question(&resp, "evil.example.org", 1));
        // QTYPE 不匹配 (应答 question 段为 AAAA): 丢弃
        let mut query_aaaa = query.clone();
        let qtype_off = 12 + qname_len; // QTYPE 位置 (名字终结符之后)
        query_aaaa[qtype_off..qtype_off + 2].copy_from_slice(&28u16.to_be_bytes());
        let resp_aaaa =
            build_response(&query_aaaa, "example.com", 1, None, 12 + qname_len + 4, 0).unwrap();
        assert!(!response_matches_question(&resp_aaaa, "example.com", 1));
        assert!(response_matches_question(&resp_aaaa, "example.com", 28));
        // 畸形包 (长度不足): 丢弃
        assert!(!response_matches_question(&resp[..11], "example.com", 1));
    }

    /// [TUN-10] 缓存代次: clear_direct_cache() 递增代次后, 旧代次的缓存写入
    /// (正向/负向) 均被拒绝, 防止清缓存后在途解析回写旧网结果。
    #[test]
    fn test_cache_generation_rejects_stale_writes() {
        use std::sync::atomic::Ordering;
        let _guard = crate::direct::acquire_test_guard();
        clear_direct_cache();

        let stale_gen = DNS_CACHE_GEN.load(Ordering::Acquire);
        clear_direct_cache(); // 递增代次 (模拟切网 / VPN 重连)
        assert_ne!(DNS_CACHE_GEN.load(Ordering::Acquire), stale_gen);

        // 旧代次正向写入: 拒绝
        insert_direct_cache_with_gen(
            "stale-positive.example.com".to_string(),
            Ipv4Addr::new(203, 0, 113, 20),
            true,
            stale_gen,
        );
        assert!(direct_dns_lookup("stale-positive.example.com").is_none());

        // 旧代次负向写入: 拒绝
        insert_negative_cache_with_gen("stale-negative.example.com", stale_gen);
        assert!(!is_in_negative_cache("stale-negative.example.com"));

        // 当时代次写入: 正常生效
        let cur_gen = DNS_CACHE_GEN.load(Ordering::Acquire);
        insert_direct_cache_with_gen(
            "fresh.example.com".to_string(),
            Ipv4Addr::new(203, 0, 113, 21),
            true,
            cur_gen,
        );
        insert_negative_cache_with_gen("fresh-negative.example.com", cur_gen);
        assert!(direct_dns_lookup("fresh.example.com").is_some());
        assert!(is_in_negative_cache("fresh-negative.example.com"));

        clear_direct_cache();
    }
}
