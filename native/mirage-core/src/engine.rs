//! 移动端引擎: 持有出站管理 + fake-IP 映射, 提供 TUN 数据面需要的连接 API。
//!
//! 对应上游 lite.rs 的 `build_core_state` (单 Mirage 出站 + 全转发), 但更薄:
//! 没有 config_watcher / 热重载 / 看板, 配置由 App 通过 JNI 一次性注入。

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use crate::config::{self, Config};
use crate::dns::fake_ip::FakeIpMapper;
use crate::failover::NodeEntry;
use crate::proxy::outbound::{Address, OutStream, OutboundManager, OutboundNode};
use crate::proxy::pool::{BrutalState, PoolConfig, WarmPool};

/// fake-IP 网段。与上游透明网关默认一致 (RFC 1918 之外的保留段, Android 路由表会把它
/// 指进 TUN)。**/16** 而非上游的 /15: 把 198.19.0.0/16 留给 TUN DNS 地址, 避免 DNS
/// 地址与 fake-IP 分配碰撞 (映射器从 198.18.0.2 顺序分配, /16 提供 6.5 万域名, 手机
/// 单机绰绰有余)。
pub const FAKE_IP_CIDR: &str = "198.18.0.0/16";
/// TUN 接口地址 (点对点, /32)。**不能**同时也是 DNS 地址: 分配到接口的地址会被内核
/// 当本地地址直接投递 (回 ICMP 端口不可达), 包根本进不了 TUN。
pub const TUN_ADDR_V4: &str = "198.18.0.1";
/// TUN DNS 服务器地址 (App 端 VpnService.Builder.addDnsServer 用同一地址)。
/// 取 fake-IP /16 之外的 198.19.0.53 —— 该地址经默认路由进 TUN, 由引擎的 DNS 应答器
/// 处理 (见 tun::dns)。
pub const TUN_DNS_V4: &str = "198.19.0.53";
/// TUN 对端地址 (点对点网关, smoltcp 默认路由下一跳)。
pub const TUN_PEER_V4: &str = "198.18.0.2";
/// TUN 接口 IPv6 地址 (点对点, /128)。**必须**与 Android `CoreService.kt` 中
/// `builder.addAddress("fdfe:dcba:9876::1", 128)` (ipv6Enabled 时) 添加的地址一致,
/// 否则 smoltcp 的 IPv6 应答会被内核以非本地地址拒收 (IPv6 TCP 黑洞)。
pub const TUN_ADDR_V6: &str = "fdfe:dcba:9876::1";
/// TUN 对端 IPv6 地址 (点对点网关, smoltcp 默认 IPv6 路由下一跳)。
pub const TUN_PEER_V6: &str = "fdfe:dcba:9876::2";

/// 单节点连接信息 (App 从 mirage:// URI 或手工表单解析而来)。
#[derive(Debug, Clone)]
pub struct NodeInfo {
    pub tag: String,
    pub server: String,
    pub server_port: u16,
    pub password: String,
    pub sni: String,
    pub pool_size: usize,
    pub pfs: bool,
    /// UDP Mux 开关: `Some(v)` = URI 显式指定 (`udp_mux=1/0`), 需覆写运行时全局开关;
    /// `None` = URI 未指定, `Engine::new` 必须保留 `MirageNative.setUdpMux` 在启动前
    /// 设定的全局值, 严禁以节点默认值静默重置。
    pub udp_mux: Option<bool>,
}

impl NodeInfo {
    pub fn from_node_uri(uri: &crate::node_uri::NodeUri) -> Self {
        Self {
            tag: format!("proxy-{}", uri.port),
            server: uri.host.clone(),
            server_port: uri.port,
            password: uri.password.clone(),
            sni: uri.sni.clone(),
            pool_size: uri.pool_size.unwrap_or(16),
            pfs: uri.pfs.unwrap_or(false),
            udp_mux: uri.udp_mux,
        }
    }
}

/// 解析生效的 UDP Mux 开关 (纯函数, 便于单测): URI 显式指定 (`Some(v)`) → 返回 `v`;
/// 未指定 (`None`) → 保留 `current_global` (`MirageNative.setUdpMux` 设定的全局开关)。
pub(crate) fn resolve_effective_udp_mux(uri_override: Option<bool>, current_global: bool) -> bool {
    uri_override.unwrap_or(current_global)
}

/// 主节点规范化签名 `(server, server_port, password, sni, pfs)`:
/// 策略指定出口与主节点为同一节点时直接复用主池, 避免重复建第二份池。
/// 仅内存持有, 绝不写入日志。
fn node_signature(server: &str, port: u16, password: &str, sni: &str, pfs: bool) -> String {
    format!(
        "{server}:{port}|{password}|{sni}|{}",
        if pfs { "1" } else { "0" }
    )
}

/// 剥离 "group:" 前缀 (前缀忽略大小写); 非分组目标或名称为空时返回 `None`。
fn strip_group_prefix(target: &str) -> Option<&str> {
    if target.len() >= 6 && target[..6].eq_ignore_ascii_case("group:") {
        let name = target[6..].trim();
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

/// 地区优选组后台探测 TTL: 距上次探测超过该时长时, 下次流量触发重新优选。
pub const GROUP_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(180);

/// 按需懒建的轻量副池条目 (按节点 `uri` 索引)。
pub struct SecondaryPoolEntry {
    pub pool: Arc<WarmPool>,
    pub node_name: String,
}

/// 地区优选组运行时可变状态 (受内部 Mutex 保护，无外层写锁升级)。
#[derive(Debug, Default)]
pub struct GroupRuntimeData {
    /// 当前胜出节点 uri。
    pub winner_uri: Option<String>,
    /// 当前胜出节点展示名。
    pub winner_name: Option<String>,
    /// 当前胜出节点最近一次测速 RTT (毫秒)。
    pub winner_rtt_ms: Option<u64>,
    /// 各成员最近测速 RTT (键 = 节点 uri; `None` = 探测失败/不可达)。
    pub member_rtts: HashMap<String, Option<u64>>,
    /// 上次后台探测时刻 (None = 从未探测)。
    pub last_probed: Option<Instant>,
}

/// 地区优选组运行时状态 (Urltest 防抖 / Fallback 选路)。
#[derive(Debug, Default)]
pub struct GroupRuntimeState {
    pub inner: std::sync::Mutex<GroupRuntimeData>,
    /// 后台探测进行中标志 (CAS 抢位, 同组同时至多一个探测任务)。
    pub probing: AtomicBool,
}

/// Urltest 胜者选择 (纯函数, 便于单测)。
///
/// - `candidates`: 候选成员顺序;
/// - `rtts`: 各候选最新探测延迟 (键 = 节点 uri; `None` = 探测失败/不可达);
/// - `current_uri` / `current_healthy`: 当前胜出者及其是否健康;
/// - `tolerance_ms`: 防抖容差 (毫秒)。
///
/// 规则:
/// 1. 找出所有探测成功 (`Some(rtt)`) 成员中的最低延迟者 `best`;
/// 2. 当前胜出者仍在候选列表、本次探测成功且健康、且在容差内
///    (`best.rtt + tolerance_ms >= current.rtt`) → 保持当前胜出者 (防抖动);
/// 3. 否则切换到 `best`; 若全部探测失败则回落到首个候选
///    (调用方可在候选列表层面预先过滤不健康成员)。
pub(crate) fn select_urltest_winner<'a>(
    candidates: &[&'a NodeEntry],
    rtts: &HashMap<String, Option<u64>>,
    current_uri: Option<&str>,
    current_healthy: bool,
    tolerance_ms: u64,
) -> Option<&'a NodeEntry> {
    let first = candidates.first().copied()?;

    // 1. 探测成功成员中的最低延迟者
    let mut best: Option<(&'a NodeEntry, u64)> = None;
    for c in candidates {
        if let Some(Some(rtt)) = rtts.get(c.uri.as_str()) {
            if best.as_ref().is_none_or(|(_, b)| *rtt < *b) {
                best = Some((*c, *rtt));
            }
        }
    }

    // 2. 防抖动: 当前胜出者仍在候选、本次探测成功、健康且在容差内 → 保持
    if current_healthy {
        if let Some(cur) = current_uri {
            if let Some(c) = candidates.iter().find(|c| c.uri == cur) {
                if let (Some(Some(cur_rtt)), Some((_, best_rtt))) = (rtts.get(cur), best) {
                    if best_rtt.saturating_add(tolerance_ms) >= *cur_rtt {
                        return Some(c);
                    }
                }
            }
        }
    }

    // 3. 切换到 best; 全部探测失败回落首个候选
    best.map(|(c, _)| c).or(Some(first))
}

/// 探测单个候选节点的实际 Mirage 握手 RTT (3 秒超时; `None` = 失败/不可达)。
/// 复用 `new_for_probe` 探测路径: 不重置运行中会话的 monitor/DNS 缓存,
/// 不覆写全局 udp_mux, 探测池为探针模式 (不写全局 TIME_OFFSET)。
async fn probe_node_rtt(uri: &str) -> Option<u64> {
    let node_uri = crate::node_uri::NodeUri::parse(uri).ok()?;
    let node = NodeInfo::from_node_uri(&node_uri);
    let engine = Engine::new_for_probe(&node).ok()?;
    let rtt = async {
        let outbound = engine.outbounds.get(engine.default_tag())?.clone();
        let leaf = outbound.resolve_leaf();
        let OutboundNode::Mirage { pool, .. } = &*leaf else {
            return None;
        };
        let t0 = Instant::now();
        match tokio::time::timeout(std::time::Duration::from_secs(3), pool.get()).await {
            Ok(Ok(_)) => Some(t0.elapsed().as_millis() as u64),
            _ => None,
        }
    }
    .await;
    engine.shutdown();
    rtt
}

/// 移动端引擎。全部字段 Arc, 可跨线程共享。
pub struct Engine {
    pub outbounds: Arc<OutboundManager>,
    pub fake_ip: Arc<FakeIpMapper>,
    /// 默认出站 tag (单节点 = 那个 Mirage 出站的 tag)。
    default_tag: String,
    /// 主节点规范化签名 `(server, server_port, password, sni, pfs)`:
    /// 策略指定出口与主节点相同时直接复用主池, 避免重复建第二份池。
    primary_node_uri: Option<String>,
    /// 主池容量 (派生副池上限: `clamp(2, 6)`)。
    primary_pool_size: usize,
    /// 按需懒建的轻量副池 (按节点 `uri` 索引)。
    /// 移动端防耗电铁律: 绝不在启动时为全部节点预建池;
    /// 仅当规则实际命中某非默认节点或地区组时才懒建, 未命中节点 0 Socket、0 内存、0 心跳。
    secondary_pools: RwLock<HashMap<String, SecondaryPoolEntry>>,
    /// 地区优选组运行时状态 (按分组名小写索引)。
    group_states: RwLock<HashMap<String, Arc<GroupRuntimeState>>>,
    /// 停机守卫: 后台分组探测协程检测到 `true` 立即退出,
    /// 绝不向已停机引擎写回状态或残留任务。
    shutdown_flag: Arc<AtomicBool>,
}

impl Engine {
    /// 无全局副作用的引擎构建逻辑 (正式启动与探测路径共用)。
    /// `pool_size` 由调用方给定 (探测路径会压缩容量, 见 [`Engine::new_for_probe`])。
    /// udp_mux 仅**读**当前全局开关参与配置派生, 绝不在此写全局 (写全局的副作用在 `Engine::new`)。
    fn build(node: &NodeInfo, pool_size: usize) -> Result<Arc<Self>> {
        Self::build_with_fake_ip(node, pool_size, None)
    }

    /// 无全局副作用的引擎构建 (可继承既有 [`FakeIpMapper`])。
    /// `fake_ip = Some(inherited)` 时直接复用旧引擎的发号器与域名映射 ([A2] 热切换/
    /// 保 TUN 重启不得丢失 Fake-IP, 否则在连映射反查失败、流量黑洞);
    /// `None` 时新建 (冷启动/探测路径)。
    fn build_with_fake_ip(
        node: &NodeInfo,
        pool_size: usize,
        fake_ip: Option<Arc<FakeIpMapper>>,
    ) -> Result<Arc<Self>> {
        let effective_udp_mux =
            resolve_effective_udp_mux(node.udp_mux, crate::proxy::udp_mux::udp_mux_enabled());
        let cfg = config::single_mirage_config(
            &node.tag,
            &node.server,
            node.server_port,
            &node.password,
            &node.sni,
            pool_size,
            node.pfs,
            effective_udp_mux,
        );
        let mgr = OutboundManager::new(&cfg).context("构建出站失败")?;
        let fake_ip = match fake_ip {
            Some(inherited) => inherited,
            None => Arc::new(FakeIpMapper::new(FAKE_IP_CIDR).context("初始化 fake-IP 失败")?),
        };
        Ok(Arc::new(Self {
            outbounds: Arc::new(mgr),
            fake_ip,
            default_tag: node.tag.clone(),
            primary_node_uri: Some(node_signature(
                &node.server,
                node.server_port,
                &node.password,
                &node.sni,
                node.pfs,
            )),
            primary_pool_size: pool_size,
            secondary_pools: RwLock::new(HashMap::new()),
            group_states: RwLock::new(HashMap::new()),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
        }))
    }

    /// 应用激活新会话的全局副作用 (仅确认切换生效时调用, 避免旧会话并发污染新会话)。
    pub fn apply_session_activation(node: &NodeInfo) {
        crate::monitor::reset_session();
        crate::tun::dns::clear_direct_cache();
        // URI 显式指定 udp_mux → 覆写全局开关; 未指定 → 保留运行时值 (仅 Some 时写全局,
        // 避免覆写 App 启动前经 MirageNative.setUdpMux 设定的值)。
        if let Some(v) = node.udp_mux {
            crate::proxy::udp_mux::set_udp_mux(v, 4);
        }
    }

    /// 构造热切换候选引擎 (不触发全局会话副作用; 确认会话有效并准备 swap 时再调 `apply_session_activation`)。
    pub fn build_for_swap(node: &NodeInfo) -> Result<Arc<Self>> {
        Self::build(node, node.pool_size)
    }

    /// 构造热切换候选引擎并继承旧引擎的 [`FakeIpMapper`] ([A2]): 热切换时既有
    /// 域名 → Fake-IP 映射必须原样保留, 否则在连连接的反查会失败导致流量黑洞。
    pub fn build_for_swap_with_fake_ip(
        node: &NodeInfo,
        fake_ip: Arc<FakeIpMapper>,
    ) -> Result<Arc<Self>> {
        Self::build_with_fake_ip(node, node.pool_size, Some(fake_ip))
    }

    pub fn new(node: &NodeInfo) -> Result<Arc<Self>> {
        Self::apply_session_activation(node);
        Self::build(node, node.pool_size)
    }

    /// 构建新引擎并继承旧会话的 [`FakeIpMapper`] ([A2]): 用于外壳保 TUN 原地重启
    /// (未先调 `stop()` 再次 `start()`) 路径 —— 旧 RunState 的 fake-IP 映射由新引擎
    /// 接管; 直连 DNS 缓存与会话度量仍经 [`Self::apply_session_activation`] 重置。
    pub fn new_with_fake_ip(node: &NodeInfo, fake_ip: Arc<FakeIpMapper>) -> Result<Arc<Self>> {
        Self::apply_session_activation(node);
        Self::build_with_fake_ip(node, node.pool_size, Some(fake_ip))
    }

    /// 构造用于测速/探活的独立 `Engine` ([CORE-04]): **无任何全局副作用**。
    ///
    /// 探测引擎由 `pick_best_node` / `testNode` 在运行中会话期间创建, 因此:
    /// - **不得调用** `monitor::reset_session()` / `tun::dns::clear_direct_cache()`:
    ///   那会清空运行中会话的连接监控与直连 DNS 缓存, 导致看门狗误判/缓存失效;
    /// - **不得写**全局 `udp_mux::set_udp_mux(...)` 与全局 `TIME_OFFSET`;
    /// - 探测池容量 clamp 到 1..=2: 测速只需要 1 条握手, 不浪费预热连接。
    pub fn new_for_probe(node: &NodeInfo) -> Result<Arc<Self>> {
        let engine = Self::build(node, node.pool_size.clamp(1, 2))?;
        if let Some(outbound) = engine.outbounds.get(engine.default_tag()) {
            let leaf = outbound.resolve_leaf();
            if let crate::proxy::outbound::OutboundNode::Mirage { pool, .. } = &*leaf {
                pool.set_probe_mode(true);
            }
        }
        Ok(engine)
    }

    /// 用一组配置 (多节点/组) 构建引擎; default_tag 是默认出站。
    pub fn from_config(cfg: Config, default_tag: &str) -> Result<Arc<Self>> {
        crate::monitor::reset_session();
        crate::tun::dns::clear_direct_cache();
        let mgr = OutboundManager::new(&cfg).context("构建出站失败")?;
        let fake_ip = FakeIpMapper::new(FAKE_IP_CIDR).context("初始化 fake-IP 失败")?;
        // 多节点/组配置无法反推单一主节点签名; 主池容量从默认出站的实际池读取。
        let primary_pool_size = mgr
            .get(default_tag)
            .and_then(|n| {
                let leaf = n.resolve_leaf();
                if let OutboundNode::Mirage { pool, .. } = &*leaf {
                    Some(pool.get_pool_size())
                } else {
                    None
                }
            })
            .unwrap_or(16);
        Ok(Arc::new(Self {
            outbounds: Arc::new(mgr),
            fake_ip: Arc::new(fake_ip),
            default_tag: default_tag.to_string(),
            primary_node_uri: None,
            primary_pool_size,
            secondary_pools: RwLock::new(HashMap::new()),
            group_states: RwLock::new(HashMap::new()),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
        }))
    }

    /// 默认出站 tag。
    pub fn default_tag(&self) -> &str {
        &self.default_tag
    }

    /// 经默认出站连接目标 (域名交服务端解析, 抗污染)。
    pub async fn connect(&self, target: &Address) -> Result<OutStream> {
        let node = self
            .outbounds
            .get(&self.default_tag)
            .ok_or_else(|| anyhow::anyhow!("默认出站 `{}` 不存在", self.default_tag))?;
        node.connect(target).await
    }

    /// fake-IP 反查域名 (TUN 收到去 fake-IP 的 TCP/UDP 时还原真实目标)。
    pub fn fake_ip_reverse(&self, ip: &IpAddr) -> Option<String> {
        if let IpAddr::V4(v4) = ip {
            self.fake_ip.lookup_domain(v4)
        } else {
            None
        }
    }

    /// 检查 IP 是否落在 Fake-IP 网段中。
    pub fn is_fake_ip(&self, ip: &IpAddr) -> bool {
        if let IpAddr::V4(v4) = ip {
            self.fake_ip.is_fake_ip(v4)
        } else {
            false
        }
    }

    /// 分配 fake-IP (DNS 应答用)。返回 None 表示网段耗尽。
    pub fn fake_ip_allocate(&self, domain: &str) -> Option<std::net::Ipv4Addr> {
        Some(self.fake_ip.lookup_or_assign(domain))
    }

    /// 连接池健康度 (App 状态栏显示)。
    ///
    /// 两层判据:
    /// 1. 建连健康: PoolStats.consecutive_failures < 3 (建连失败累计);
    /// 2. 卡死检测 (M2/[A1]): 存在**活跃**隧道连接 (近 [`ACTIVE_TUNNEL_CONN_WINDOW_SEC`]
    ///    秒内有 TUN 层实际收发) 却连续 [`TUNNEL_STALL_SEC`] 秒无隧道 AEAD 流量 →
    ///    服务器"半死"(连接在但吞包)。纯直连会话 (无隧道连接) 不受影响;
    ///    后台空闲超窗的 IM 长连接不计入活跃数, 不再误触发看门狗重启;
    ///    近期有上行发包但下行 AEAD 连续静默超阈值时仍准确判为半死。
    pub fn is_healthy(&self) -> bool {
        let node = match self.outbounds.get(&self.default_tag) {
            Some(n) => n,
            None => return false,
        };
        if !node.is_healthy() {
            return false;
        }
        if tunnel_stalled(
            crate::monitor::active_tunnel_conn_count(ACTIVE_TUNNEL_CONN_WINDOW_SEC),
            crate::monitor::tunnel_stall_secs(),
            TUNNEL_STALL_SEC,
        ) {
            tracing::warn!(
                "[Engine] 隧道疑似卡死: 有活跃连接但 {}s 无隧道流量",
                TUNNEL_STALL_SEC
            );
            return false;
        }
        true
    }

    /// RTT 毫秒 (App 状态栏显示)。
    /// 默认出站的隧道延迟 (毫秒)。
    ///
    /// 优先走 `latency_rtt_ms()`: 基于内核 `getsockopt(TCP_INFO)` 实时采样当前活跃或池内空闲
    /// 隧道的微秒级平滑 RTT (`tcpi_rtt`)，无需 root 权限或 eBPF；无可用套接字时自动回退到
    /// `latency_http_ms()` (连接池建连握手耗时中位数)。
    pub fn latency_ms(&self) -> Option<u64> {
        self.outbounds
            .get(&self.default_tag)
            .and_then(|n| n.latency_ms("rtt"))
    }

    /// 动态热更新连接池容量 (直接修改 WarmPool 运行时参数，无锁秒级生效)
    pub fn set_pool_size(&self, new_size: usize) {
        self.outbounds.set_pool_size(new_size);
    }

    /// 重置 Fake-IP 映射、直连 DNS 缓存与会话度量状态 (VPN 停止/重连时清理历史残留)。
    /// 仅限 VPN 停止路径 (`MirageNative.stop`) 使用; 运行中切网清缓存请用
    /// [`Self::clear_direct_dns_cache`]。
    pub fn reset_dns_and_fake_ip(&self) {
        self.fake_ip.clear();
        crate::tun::dns::clear_direct_cache();
        crate::monitor::reset_session();
        tracing::info!("[Engine] Fake-IP 映射、直连 DNS 缓存与会话度量已重置");
    }

    /// 仅清空直连 DNS 缓存 (Wi-Fi 切网/网络变更场景), **不得**清空运行期
    /// Fake-IP 映射表与发号器, 也不重置会话度量:
    /// - 清空 fake-IP 会使既有隧道连接的 fake-IP 反查失败, 流量被黑洞;
    /// - 重置发号器会使新发 fake-IP 与在连映射冲突。
    ///
    /// 完整重置 (含 fake-IP 与会话度量) 仅限 VPN 停止路径
    /// (`MirageNative.stop` → [`Self::reset_dns_and_fake_ip`])。
    pub fn clear_direct_dns_cache(&self) {
        crate::tun::dns::clear_direct_cache();
        tracing::info!("[Engine] 直连 DNS 缓存已清空 (Fake-IP 映射与会话度量保持不动)");
    }

    /// 移动端网络环境改变或唤醒时，主动冲刷所有出站节点中的空闲预热连接，
    /// 迫使下一次请求使用最新绑定的网卡与网络路由。
    pub fn flush_pool(&self) {
        self.outbounds.purge_idle();
        // 副池同步冲刷空闲预热连接 (防切网后向坏死 Socket 发包)
        {
            let pools = self
                .secondary_pools
                .read()
                .unwrap_or_else(|e| e.into_inner());
            for entry in pools.values() {
                entry.pool.purge_idle();
            }
        }
        // 切网后清空探测时刻: 下次流量触发重新优选
        let states = self.group_states.read().unwrap_or_else(|e| e.into_inner());
        for st in states.values() {
            st.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_probed = None;
        }
    }

    /// 安全终止引擎所有出站连接池与后台协程
    pub fn shutdown(&self) {
        // 停机守卫: 后台分组探测任务检测后立即退出, 绝不向已停机引擎写回状态
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.outbounds.shutdown();
        // 关停并清空所有轻量副池 (WarmPool::shutdown 内部自动触发 udp_mux::unregister_pool)
        let removed: Vec<SecondaryPoolEntry> = {
            let mut pools = self
                .secondary_pools
                .write()
                .unwrap_or_else(|e| e.into_inner());
            pools.drain().map(|(_, entry)| entry).collect()
        };
        for entry in removed {
            entry.pool.shutdown();
        }
    }

    /// 路由缓存失效 (setNodeList / setRules 更新后调用):
    /// - 关停并清理已不在最新节点清单中的副池;
    /// - 清空分组运行时状态, 使新节点/新分组立即生效。
    pub fn invalidate_routing_cache(&self) {
        let latest: std::collections::HashSet<String> = crate::failover::node_list()
            .into_iter()
            .map(|n| n.uri)
            .collect();
        let removed: Vec<SecondaryPoolEntry> = {
            let mut pools = self
                .secondary_pools
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let stale: Vec<String> = pools
                .keys()
                .filter(|uri| !latest.contains(*uri))
                .cloned()
                .collect();
            stale.iter().filter_map(|uri| pools.remove(uri)).collect()
        };
        let removed_count = removed.len();
        for entry in removed {
            entry.pool.shutdown();
        }
        if removed_count > 0 {
            tracing::info!(
                "[Engine] 路由缓存失效: 已清理 {} 个不再存在的副池",
                removed_count
            );
        }
        let mut states = self.group_states.write().unwrap_or_else(|e| e.into_inner());
        states.clear();
    }

    /// 主池 (默认出站的 Mirage WarmPool)。
    fn primary_pool(&self) -> Option<Arc<WarmPool>> {
        let node = self.outbounds.get(&self.default_tag)?;
        let leaf = node.resolve_leaf();
        if let OutboundNode::Mirage { pool, .. } = &*leaf {
            Some(Arc::clone(pool))
        } else {
            None
        }
    }

    /// 候选成员当前是否可用: 尚未建副池 (待建, 视为可用) 或副池健康。
    fn member_available(&self, uri: &str) -> bool {
        let pools = self
            .secondary_pools
            .read()
            .unwrap_or_else(|e| e.into_inner());
        match pools.get(uri) {
            None => true,
            Some(entry) => entry
                .pool
                .stats
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .is_healthy(),
        }
    }

    /// 解析本次流量实际使用的出站池: 策略指定出口节点 / 地区优选组 → 按需懒建
    /// 轻量副池; 未指定或平滑回落 → 主池。返回 `(pool, exit_label)`,
    /// `exit_label` 仅在命中策略指定节点/组时为 `Some` (监控展示 `PROXY (标签)`)。
    pub fn resolve_outbound_pool(
        &self,
        target_node: Option<&str>,
    ) -> Option<(Arc<WarmPool>, Option<String>)> {
        let primary = self.primary_pool()?;
        let target = target_node.map(str::trim).filter(|s| !s.is_empty());
        let Some(target) = target else {
            return Some((primary, None));
        };

        // ── 地区优选组: "group:<名称>" (前缀忽略大小写) ──
        if let Some(group_name) = strip_group_prefix(target) {
            return self.resolve_group_pool(&primary, group_name);
        }

        // ── 单个策略指定出口节点 ──
        let all_nodes = crate::failover::node_list();
        match crate::direct::match_node_by_name(&all_nodes, target) {
            Some(entry) => {
                let pool = self.get_or_create_node_pool(entry, &primary);
                Some((pool, Some(crate::direct::node_display_name(entry))))
            }
            None => {
                // 注意: 目标可能是用户自定义名称或 host:port, 后者可能含真实端点,
                // 日志只记录"未找到"事实不打印原文 (脱敏)。
                tracing::debug!("[Engine] 策略指定出口节点未找到, 回落主池");
                Some((primary, None))
            }
        }
    }

    /// 地区优选组解析: 成员候选 → Fallback / Urltest 选路 → 懒建/复用副池。
    fn resolve_group_pool(
        &self,
        primary: &Arc<WarmPool>,
        group_name: &str,
    ) -> Option<(Arc<WarmPool>, Option<String>)> {
        let Some(group) = crate::direct::get_node_group(group_name) else {
            tracing::debug!("[Engine] 地区优选组未找到, 回落主池: {group_name}");
            return Some((Arc::clone(primary), None));
        };
        let all_nodes = crate::failover::node_list();
        let candidates = crate::direct::resolve_group_members(&group, &all_nodes);
        if candidates.is_empty() {
            tracing::warn!("[Engine] 地区优选组无可用成员, 回落主池: {}", group.name);
            return Some((Arc::clone(primary), None));
        }
        let cand_refs: Vec<&NodeEntry> = candidates.iter().collect();
        let selected = match group.mode {
            crate::direct::GroupMode::Fallback => self.select_fallback_member(&cand_refs),
            crate::direct::GroupMode::Urltest => self.select_urltest_member(&cand_refs, &group),
        };
        let entry = selected?; // 候选非空, 选路必返回 Some
        let pool = self.get_or_create_node_pool(entry, primary);
        Some((
            pool,
            Some(format!(
                "{}→{}",
                group.name,
                crate::direct::node_display_name(entry)
            )),
        ))
    }

    /// Fallback: 按候选顺序选首个健康成员 (尚未建副池视为待建可用;
    /// 已有副池且不健康则跳过试下一个); 全不健康回落首个候选。
    fn select_fallback_member<'a>(&self, candidates: &[&'a NodeEntry]) -> Option<&'a NodeEntry> {
        for c in candidates {
            if self.member_available(&c.uri) {
                return Some(c);
            }
        }
        candidates.first().copied()
    }

    /// Urltest: 0ms 非阻塞快路径 (缓存胜出者 → 已知最低延迟健康成员 → 首候选,
    /// 绝不阻塞首包); 需要时触发后台探测任务更新胜出者。
    fn select_urltest_member<'a>(
        &self,
        candidates: &[&'a NodeEntry],
        group: &crate::direct::NodeGroupConfig,
    ) -> Option<&'a NodeEntry> {
        let group_key = group.name.trim().to_ascii_lowercase();
        let state = {
            let states = self.group_states.read().unwrap_or_else(|e| e.into_inner());
            states.get(group_key.as_str()).cloned()
        };

        // ── 0ms 非阻塞快路径 ──
        let (selected, need_probe) = {
            let data_guard = state
                .as_ref()
                .map(|st| st.inner.lock().unwrap_or_else(|e| e.into_inner()));
            // 1. 缓存胜出者仍在候选且健康 → 沿用
            let mut picked: Option<&'a NodeEntry> = None;
            if let Some(w) = data_guard.as_ref().and_then(|d| d.winner_uri.as_deref()) {
                if let Some(c) = candidates.iter().copied().find(|c| c.uri == w) {
                    if self.member_available(&c.uri) {
                        picked = Some(c);
                    }
                }
            }
            // 2. 否则取 member_rtts 中已知最低延迟的健康成员
            if picked.is_none() {
                if let Some(d) = data_guard.as_ref() {
                    picked = candidates
                        .iter()
                        .copied()
                        .filter(|c| self.member_available(&c.uri))
                        .filter_map(|c| {
                            d.member_rtts
                                .get(c.uri.as_str())
                                .and_then(|rtt| *rtt)
                                .map(|rtt| (rtt, c))
                        })
                        .min_by_key(|(rtt, _)| *rtt)
                        .map(|(_, c)| c);
                }
            }
            // 3. 否则首候选 (绝不阻塞首包, 后台探测为下次更新)
            let picked = picked.or_else(|| candidates.first().copied());

            // ── 探测触发: 从未探测 / 超过 TTL / 当前胜出者已不健康或脱离候选 ──
            let need_probe = match data_guard.as_ref() {
                None => true,
                Some(d) => {
                    let expired = d
                        .last_probed
                        .map(|t| t.elapsed() > GROUP_PROBE_TTL)
                        .unwrap_or(true);
                    let winner_bad = d
                        .winner_uri
                        .as_deref()
                        .map(|w| {
                            !candidates.iter().any(|c| c.uri == w) || !self.member_available(w)
                        })
                        .unwrap_or(false);
                    expired || winner_bad
                }
            };
            (picked, need_probe)
        };
        if need_probe {
            let owned_candidates: Vec<NodeEntry> =
                candidates.iter().map(|c| (*c).clone()).collect();
            self.spawn_group_probe(&group_key, owned_candidates, group.tolerance_ms);
        }
        selected
    }

    /// 触发后台分组探测 (同组至多一个, CAS 抢 `probing` 位):
    /// 并发上限 4 个候选各测实际 Mirage 握手 RTT (3s 超时), 完成后用
    /// [`select_urltest_winner`] 防抖更新胜出者。停机后 `shutdown_flag` 置位,
    /// 任务立即退出, 绝不向已停机引擎写回状态。
    fn spawn_group_probe(&self, group_key: &str, candidates: Vec<NodeEntry>, tolerance_ms: u64) {
        // 取/建分组状态并 CAS 抢占探测位 (已有探测在跑则不重入)
        let state = {
            let mut states = self.group_states.write().unwrap_or_else(|e| e.into_inner());
            let st = states.entry(group_key.to_string()).or_default();
            if st.probing.swap(true, Ordering::SeqCst) {
                return;
            }
            Arc::clone(st)
        };

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // 无 tokio runtime 上下文 (理论上不会发生在数据面): 释放探测位
            state.probing.store(false, Ordering::SeqCst);
            return;
        };

        // 触发探测时刻的可用性快照 (探测完成写回时判定当前胜出者健康)
        let availability: HashMap<String, bool> = candidates
            .iter()
            .map(|c| (c.uri.clone(), self.member_available(&c.uri)))
            .collect();
        let shutdown_flag = Arc::clone(&self.shutdown_flag);
        handle.spawn(async move {
            // 无论成功/取消/panic 都复原 probing 标志
            struct ProbeGuard<'a>(&'a AtomicBool);
            impl Drop for ProbeGuard<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _guard = ProbeGuard(&state.probing);

            if shutdown_flag.load(Ordering::SeqCst) {
                return;
            }
            // 并发上限 4 (对齐 pick_best_node, 防大候选列表打爆 FD 或触发服务端限流)
            let sem = Arc::new(tokio::sync::Semaphore::new(4));
            let mut tasks = Vec::new();
            for node in candidates.iter() {
                let node = node.clone();
                let sem2 = Arc::clone(&sem);
                let flag = Arc::clone(&shutdown_flag);
                tasks.push(tokio::spawn(async move {
                    if flag.load(Ordering::SeqCst) {
                        return (node.uri, None);
                    }
                    let _permit = sem2.acquire().await;
                    let rtt = probe_node_rtt(&node.uri).await;
                    (node.uri, rtt)
                }));
            }
            let mut rtts: HashMap<String, Option<u64>> = HashMap::new();
            for t in tasks {
                if let Ok((uri, rtt)) = t.await {
                    rtts.insert(uri, rtt);
                }
            }
            // 停机守卫: 绝不向已停机引擎写回状态
            if shutdown_flag.load(Ordering::SeqCst) {
                return;
            }

            // 防抖选择胜出者并写回分组状态
            let cand_refs: Vec<&NodeEntry> = candidates.iter().collect();
            let mut data = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            let current_uri = data.winner_uri.clone();
            let current_healthy = current_uri
                .as_deref()
                .map(|w| availability.get(w).copied().unwrap_or(true))
                .unwrap_or(true);
            let winner = select_urltest_winner(
                &cand_refs,
                &rtts,
                current_uri.as_deref(),
                current_healthy,
                tolerance_ms,
            );
            data.winner_uri = winner.map(|w| w.uri.clone());
            data.winner_name = winner.map(crate::direct::node_display_name);
            data.winner_rtt_ms = winner.and_then(|w| rtts.get(w.uri.as_str()).and_then(|r| *r));
            data.member_rtts = rtts;
            data.last_probed = Some(Instant::now());
        });
    }

    /// 获取或懒建目标节点的副池:
    /// - 与主节点同 `(host, port, password, sni, pfs)` → 直接复用主池 (不建第二份);
    /// - 已建 → 复用;
    /// - 否则懒建容量 `primary_pool_size.clamp(2, 6)` 的轻量副池。
    ///
    /// URI 不可解析或无 tokio runtime 上下文时平滑回落主池。
    fn get_or_create_node_pool(&self, entry: &NodeEntry, primary: &Arc<WarmPool>) -> Arc<WarmPool> {
        let Ok(uri_parsed) = crate::node_uri::NodeUri::parse(&entry.uri) else {
            tracing::debug!("[Engine] 目标节点 URI 不可解析, 回落主池");
            return Arc::clone(primary);
        };
        let sig = node_signature(
            &uri_parsed.host,
            uri_parsed.port,
            &uri_parsed.password,
            &uri_parsed.sni,
            uri_parsed.pfs.unwrap_or(false),
        );
        if self.primary_node_uri.as_deref() == Some(sig.as_str()) {
            // 与主节点完全相同 → 复用主池, 绝不重复建第二份池
            return Arc::clone(primary);
        }
        // WarmPool::new 内部 tokio::spawn 启动后台协程, 需要 runtime 上下文
        if tokio::runtime::Handle::try_current().is_err() {
            tracing::debug!("[Engine] 无 tokio runtime 上下文, 无法懒建副池, 回落主池");
            return Arc::clone(primary);
        }
        let cap = self.primary_pool_size.clamp(2, 6);
        let mut pools = self
            .secondary_pools
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = pools.get(&entry.uri) {
            return Arc::clone(&existing.pool);
        }
        let cfg = Arc::new(PoolConfig {
            server_host: uri_parsed.host.clone(),
            server_port: uri_parsed.port,
            password: uri_parsed.password.clone(),
            camouflage_host: uri_parsed.sni.clone(),
            pool_size: cap,
            underlying: None,
            pfs: uri_parsed.pfs.unwrap_or(false),
        });
        let brutal_state = Arc::new(BrutalState {
            configured_rate: None,
            current_rate: Arc::new(std::sync::atomic::AtomicU64::new(8_000_000)),
            base_rtt: None,
            active_fds: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        });
        let pool = Arc::new(WarmPool::new(cfg, brutal_state));
        tracing::info!(
            "[Engine] 已按需懒建轻量副池 (容量 {}): {}",
            cap,
            crate::direct::node_display_name(entry)
        );
        pools.insert(
            entry.uri.clone(),
            SecondaryPoolEntry {
                pool: Arc::clone(&pool),
                node_name: crate::direct::node_display_name(entry),
            },
        );
        pool
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 隧道卡死判定阈值: 活跃隧道连接存在但超过该秒数无隧道流量 → 不健康。
pub const TUNNEL_STALL_SEC: u64 = 30;

/// [A1] 活跃隧道连接统计窗口 (秒): 超过该秒数无 TUN 层实际收发 (后台空闲的
/// IM 长连接) 的连接不计入卡死判定的「活跃连接数」, 防止看门狗误杀健康空闲连接。
pub const ACTIVE_TUNNEL_CONN_WINDOW_SEC: u64 = 90;

/// 卡死判据 (纯函数, 便于单测): 有活跃隧道连接 && 距上次隧道流量 ≥ threshold。
pub fn tunnel_stalled(conns: usize, stall: Option<u64>, threshold: u64) -> bool {
    conns > 0 && stall.is_some_and(|s| s >= threshold)
}

#[cfg(test)]
mod stall_tests {
    use super::*;

    #[test]
    fn no_conns_never_stalled() {
        assert!(
            !tunnel_stalled(0, Some(999), 30),
            "无活跃连接 → 空闲, 不判卡死"
        );
        assert!(!tunnel_stalled(0, None, 30));
    }

    #[test]
    fn fresh_session_not_stalled() {
        assert!(
            !tunnel_stalled(3, None, 30),
            "从未有隧道流量 (刚启动) → 不判卡死"
        );
    }

    #[test]
    fn stalled_when_silent_past_threshold() {
        assert!(tunnel_stalled(2, Some(30), 30));
        assert!(tunnel_stalled(1, Some(61), 30));
    }

    #[test]
    fn below_threshold_fine() {
        assert!(!tunnel_stalled(5, Some(29), 30));
        assert!(!tunnel_stalled(5, Some(0), 30));
    }
}

/// 出站列表快照 (App 展示用)。
pub fn list_outbounds(eng: &Engine) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (tag, node) in eng.outbounds.outbounds.iter() {
        let kind = match &**node {
            OutboundNode::Mirage { .. } => "mirage",
            OutboundNode::Direct { .. } => "direct",
            OutboundNode::Block { .. } => "block",
            OutboundNode::Urltest { .. } => "urltest",
            OutboundNode::Fallback { .. } => "fallback",
            OutboundNode::Selector { .. } => "selector",
            OutboundNode::LoadBalance { .. } => "load_balance",
        };
        out.push((tag.clone(), kind.to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_info_from_uri_honors_pfs() {
        // pfs=1 → NodeInfo.pfs 为 true
        let uri =
            crate::node_uri::NodeUri::parse("mirage://p@203.0.113.1:443?sni=example.com&pfs=1")
                .unwrap();
        let info = NodeInfo::from_node_uri(&uri);
        assert!(info.pfs, "pfs=1 时 NodeInfo.pfs 应为 true");

        // 缺省 pfs → false
        let uri =
            crate::node_uri::NodeUri::parse("mirage://p@203.0.113.1:443?sni=example.com").unwrap();
        let info = NodeInfo::from_node_uri(&uri);
        assert!(!info.pfs, "缺省 pfs 时 NodeInfo.pfs 应为 false");

        // pfs=0 → false
        let uri =
            crate::node_uri::NodeUri::parse("mirage://p@203.0.113.1:443?sni=example.com&pfs=0")
                .unwrap();
        let info = NodeInfo::from_node_uri(&uri);
        assert!(!info.pfs, "pfs=0 时 NodeInfo.pfs 应为 false");
    }

    #[test]
    fn resolve_effective_udp_mux_none_keeps_global() {
        // URI 未指定 udp_mux → 保留全局开关 (true/false 两种), 不被默认值重置
        assert!(
            resolve_effective_udp_mux(None, true),
            "全局开 + URI 未指定 → 应保持开"
        );
        assert!(
            !resolve_effective_udp_mux(None, false),
            "全局关 + URI 未指定 → 应保持关 (setUdpMux(false) 不得被覆写)"
        );
    }

    #[test]
    fn resolve_effective_udp_mux_some_overrides_global() {
        // URI 显式指定 → 无条件覆写全局开关
        assert!(
            resolve_effective_udp_mux(Some(true), false),
            "URI 显式开 mux → 应覆写全局 false"
        );
        assert!(
            !resolve_effective_udp_mux(Some(false), true),
            "URI 显式关 mux → 应覆写全局 true"
        );
    }

    #[test]
    fn node_info_udp_mux_from_uri() {
        // 缺省 (无 udp_mux 参数) → None (保留运行时全局开关)
        let uri =
            crate::node_uri::NodeUri::parse("mirage://p@203.0.113.1:443?sni=example.com").unwrap();
        let info = NodeInfo::from_node_uri(&uri);
        assert_eq!(info.udp_mux, None, "URI 未指定 udp_mux 时应为 None");

        // udp_mux=1 → Some(true)
        let uri =
            crate::node_uri::NodeUri::parse("mirage://p@203.0.113.1:443?sni=example.com&udp_mux=1")
                .unwrap();
        let info = NodeInfo::from_node_uri(&uri);
        assert_eq!(info.udp_mux, Some(true));

        // udp_mux=0 → Some(false)
        let uri =
            crate::node_uri::NodeUri::parse("mirage://p@203.0.113.1:443?sni=example.com&udp_mux=0")
                .unwrap();
        let info = NodeInfo::from_node_uri(&uri);
        assert_eq!(info.udp_mux, Some(false));
    }
}

/// [CORE-04] 探测引擎纯净性: `Engine::new_for_probe` 不得重置 monitor 会话,
/// 也不得改写全局 udp_mux 状态。
#[cfg(test)]
mod probe_tests {
    use super::*;

    /// 仅使用 RFC 5737 保留地址 (TEST-NET-3), 不涉及任何真实端点。
    fn probe_node() -> NodeInfo {
        NodeInfo {
            tag: "probe-test".to_string(),
            server: "203.0.113.1".to_string(),
            server_port: 443,
            password: "test".to_string(),
            sni: "example.com".to_string(),
            pool_size: 16,
            pfs: false,
            // 若走正式 Engine::new 路径会覆写全局开关为 false;
            // new_for_probe 必须只读不写。
            udp_mux: Some(false),
        }
    }

    #[tokio::test]
    async fn new_for_probe_does_not_rewrite_global_udp_mux() {
        // 全局开关置 true; 探测节点显式要求 false (正式路径会覆写全局)。
        crate::proxy::udp_mux::set_udp_mux(true, 4);
        let engine = Engine::new_for_probe(&probe_node()).expect("探测引擎构建应成功");
        assert!(
            crate::proxy::udp_mux::udp_mux_enabled(),
            "new_for_probe 不得改写全局 udp_mux (节点请求 false, 全局应仍为 true)"
        );
        engine.shutdown();
    }

    #[tokio::test]
    async fn new_for_probe_does_not_reset_monitor_session() {
        // mark_tunnel_active 后构造探测引擎: 若 new_for_probe 误调 reset_session,
        // 隧道活跃时间戳会被清零 (tunnel_stall_secs 变回 None), 运行中会话被误判卡死。
        //
        // 注: 同进程其他测试 (如 udp 热切换测试经 Engine::new → reset_session)
        // 可能并发清零该标记, 故采用"消失即重试": 只有连续多次尝试都被清零
        // (即 new_for_probe 自身在重置) 才判失败, 排除并发误伤。
        let mut survived = false;
        for _ in 0..5 {
            crate::monitor::mark_tunnel_active();
            let engine = Engine::new_for_probe(&probe_node()).expect("探测引擎构建应成功");
            if crate::monitor::tunnel_stall_secs().is_some() {
                survived = true;
                engine.shutdown();
                break;
            }
            engine.shutdown();
        }
        assert!(
            survived,
            "new_for_probe 不得重置 monitor 会话 (连续 5 次尝试隧道活跃时间戳均被清零)"
        );
    }
}

/// [A2] 回归: 热切换/保 TUN 重启继承既有 [`FakeIpMapper`] 时, 域名 → Fake-IP
/// 映射与发号器进度必须原样保留 (丢失映射会让在连连接反查失败、流量黑洞)。
#[cfg(test)]
mod fake_ip_inherit_tests {
    use super::*;

    fn inherit_test_node(tag: &str) -> NodeInfo {
        // 仅使用 RFC 5737 保留地址 (TEST-NET-3), 不涉及任何真实端点。
        NodeInfo {
            tag: tag.to_string(),
            server: "203.0.113.1".to_string(),
            server_port: 443,
            password: "test".to_string(),
            sni: "example.test".to_string(),
            pool_size: 2,
            pfs: false,
            udp_mux: None,
        }
    }

    #[tokio::test]
    async fn build_for_swap_with_fake_ip_preserves_mappings() {
        let node = inherit_test_node("fakeip-swap-test");
        let old = Engine::build_for_swap(&node).expect("旧引擎构建应成功");
        let ip = old
            .fake_ip_allocate("keep.example.test")
            .expect("fake-IP 分配不应失败");
        assert_eq!(
            old.fake_ip_reverse(&IpAddr::V4(ip)).as_deref(),
            Some("keep.example.test")
        );

        // 热切换候选引擎继承旧 mapper: 同一实例, 映射与反查原样保留。
        let swapped = Engine::build_for_swap_with_fake_ip(&node, Arc::clone(&old.fake_ip))
            .expect("继承 fake-IP 的热切换引擎构建应成功");
        assert!(
            Arc::ptr_eq(&swapped.fake_ip, &old.fake_ip),
            "build_for_swap_with_fake_ip 必须复用同一 FakeIpMapper 实例"
        );
        assert_eq!(
            swapped.fake_ip_reverse(&IpAddr::V4(ip)).as_deref(),
            Some("keep.example.test"),
            "热切换不得丢失既有 Fake-IP 域名映射"
        );
        // 发号器进度也继承: 新域名继续向后发号, 不回退到已占用槽位。
        let ip2 = swapped
            .fake_ip_allocate("next.example.test")
            .expect("fake-IP 分配不应失败");
        assert_ne!(ip2, ip);
        assert_eq!(
            swapped.fake_ip_reverse(&IpAddr::V4(ip2)).as_deref(),
            Some("next.example.test")
        );

        swapped.shutdown();
        old.shutdown();
    }

    #[tokio::test]
    async fn new_with_fake_ip_preserves_mappings_and_resets_session() {
        let node = inherit_test_node("fakeip-new-test");
        let old = Engine::build_for_swap(&node).expect("旧引擎构建应成功");
        let ip = old
            .fake_ip_allocate("keep-new.example.test")
            .expect("fake-IP 分配不应失败");

        // 预写一条直连 DNS 缓存 (全局缓存可能被并发测试清空, 消失则重写重试)。
        let domain = "keep-new-cache.example.test";
        let cached = std::net::Ipv4Addr::new(203, 0, 113, 3);
        let mut present = false;
        for _ in 0..10 {
            crate::tun::dns::insert_direct_cache(domain.to_string(), cached, true);
            if crate::tun::dns::direct_dns_lookup(domain).is_some() {
                present = true;
                break;
            }
        }
        assert!(present, "直连 DNS 缓存条目写入失败");

        // 保 TUN 原地重启路径: 继承旧 fake_ip 构建新引擎。
        let fresh = Engine::new_with_fake_ip(&node, Arc::clone(&old.fake_ip))
            .expect("继承 fake-IP 的新引擎构建应成功");
        assert!(
            Arc::ptr_eq(&fresh.fake_ip, &old.fake_ip),
            "new_with_fake_ip 必须复用同一 FakeIpMapper 实例"
        );
        assert_eq!(
            fresh.fake_ip_reverse(&IpAddr::V4(ip)).as_deref(),
            Some("keep-new.example.test"),
            "保 TUN 重启不得丢失既有 Fake-IP 域名映射"
        );
        // apply_session_activation 副作用: 直连 DNS 缓存已清空 (monitor 会话同时重置)。
        assert!(
            crate::tun::dns::direct_dns_lookup(domain).is_none(),
            "new_with_fake_ip 仍须经 apply_session_activation 清空直连 DNS 缓存"
        );

        fresh.shutdown();
        old.shutdown();
    }
}

/// 切网清缓存纯净性: `clear_direct_dns_cache()` 只清直连 DNS 缓存,
/// 绝不动运行期 Fake-IP 映射表与发号器。
#[cfg(test)]
mod clear_dns_cache_tests {
    use super::*;

    #[tokio::test]
    async fn clear_direct_dns_cache_keeps_fake_ip_mappings_and_allocator() {
        // 仅使用 RFC 5737 保留地址 (TEST-NET-3), 不涉及任何真实端点。
        let node = NodeInfo {
            tag: "clear-cache-test".to_string(),
            server: "203.0.113.1".to_string(),
            server_port: 443,
            password: "test".to_string(),
            sni: "example.test".to_string(),
            pool_size: 2,
            pfs: false,
            udp_mux: None,
        };
        let engine = Engine::build_for_swap(&node).expect("引擎构建应成功");

        // 预写一条直连 DNS 缓存 (全局缓存可能被并发测试清空, 消失则重写重试)。
        let domain = "clear-dns-cache.example.test";
        let cached = std::net::Ipv4Addr::new(203, 0, 113, 2);
        let mut present = false;
        for _ in 0..10 {
            crate::tun::dns::insert_direct_cache(domain.to_string(), cached, true);
            if crate::tun::dns::direct_dns_lookup(domain).is_some() {
                present = true;
                break;
            }
        }
        assert!(present, "直连 DNS 缓存条目写入失败");

        // 分配两个 fake-IP, 记录发号器进度。
        let ip1 = engine
            .fake_ip_allocate("a.example.test")
            .expect("fake-IP 分配不应失败");
        let ip2 = engine
            .fake_ip_allocate("b.example.test")
            .expect("fake-IP 分配不应失败");
        assert_ne!(ip1, ip2);

        engine.clear_direct_dns_cache();

        // 1. 直连 DNS 缓存已清空
        assert!(
            crate::tun::dns::direct_dns_lookup(domain).is_none(),
            "clear_direct_dns_cache 必须清空直连 DNS 缓存"
        );

        // 2. Fake-IP 映射完好且反查一致
        assert_eq!(
            engine.fake_ip_reverse(&IpAddr::V4(ip1)).as_deref(),
            Some("a.example.test"),
            "切网清缓存不得清空 Fake-IP 正向映射"
        );
        assert_eq!(
            engine.fake_ip_reverse(&IpAddr::V4(ip2)).as_deref(),
            Some("b.example.test"),
            "切网清缓存不得清空 Fake-IP 正向映射"
        );

        // 3. 发号器未被重置: 新域名继续按当前进度发号, 不回退到起始槽位。
        let ip3 = engine
            .fake_ip_allocate("c.example.test")
            .expect("fake-IP 分配不应失败");
        assert_ne!(ip3, ip1, "发号器被重置会重发已占用的 fake-IP");
        assert_ne!(ip3, ip2, "发号器被重置会重发已占用的 fake-IP");
    }
}

#[cfg(test)]
mod multi_outbound_tests {
    use super::*;

    fn mk_entry(name: &str, ip: &str, port: u16) -> NodeEntry {
        const SCHEME: &str = "mirage://";
        NodeEntry {
            uri: format!("{SCHEME}testpw@{ip}:{port}?sni=example.com"),
            name: name.to_string(),
        }
    }

    #[test]
    fn select_urltest_winner_hysteresis_and_failover() {
        let a = mk_entry("JP-A", "203.0.113.10", 443);
        let b = mk_entry("JP-B", "203.0.113.11", 443);
        let c = mk_entry("JP-C", "203.0.113.12", 443);
        let cands = [&a, &b, &c];

        // 1. 首次无 current: 选最低延迟
        let mut rtts = HashMap::new();
        rtts.insert(a.uri.clone(), Some(120));
        rtts.insert(b.uri.clone(), Some(65));
        rtts.insert(c.uri.clone(), None);
        let w = select_urltest_winner(&cands, &rtts, None, true, 50).unwrap();
        assert_eq!(w.name, "JP-B");

        // 2. 防抖容差内 (current=JP-A 100ms, best=JP-B 65ms, diff=35 <= tolerance 50) → 保持 JP-A
        rtts.insert(a.uri.clone(), Some(100));
        let w = select_urltest_winner(&cands, &rtts, Some(&a.uri), true, 50).unwrap();
        assert_eq!(w.name, "JP-A", "容差内应保持当前健康胜出者避免抖动");

        // 3. 超出容差 (current=JP-A 130ms, best=JP-B 65ms, diff=65 > 50) → 切换 JP-B
        rtts.insert(a.uri.clone(), Some(130));
        let w = select_urltest_winner(&cands, &rtts, Some(&a.uri), true, 50).unwrap();
        assert_eq!(w.name, "JP-B", "超过防抖容差必须切到更低延迟节点");

        // 4. 当前胜出者不健康 → 即使在容差内也立即切换
        rtts.insert(a.uri.clone(), Some(80));
        let w = select_urltest_winner(&cands, &rtts, Some(&a.uri), false, 50).unwrap();
        assert_eq!(w.name, "JP-B", "当前胜出者不健康必须立即切换");

        // 5. 全部探测失败 → 回落首候选
        let all_fail: HashMap<String, Option<u64>> =
            cands.iter().map(|e| (e.uri.clone(), None)).collect();
        let w = select_urltest_winner(&cands, &all_fail, Some(&b.uri), true, 50).unwrap();
        assert_eq!(w.name, "JP-A");
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // 串行化共享全局 direct 规则与 failover 节点列表的测试
    async fn resolve_outbound_pool_lazy_dedup_group_and_shutdown() {
        let _guard = crate::direct::acquire_test_guard();
        let _failover_guard = crate::failover::acquire_test_guard();
        let primary_info = NodeInfo {
            tag: "proxy-443".to_string(),
            server: "203.0.113.10".to_string(),
            server_port: 443,
            password: "pw".to_string(),
            sni: "example.com".to_string(),
            pool_size: 32,
            pfs: false,
            udp_mux: None,
        };
        let engine = Engine::build_for_swap(&primary_info).expect("engine build");
        let primary_pool = engine.primary_pool().expect("primary pool");

        let nodes_json = r#"[
            {"name":"Primary-HK","uri":"mirage://pw@203.0.113.10:443?sni=example.com"},
            {"name":"US-AI-1","uri":"mirage://pw@198.51.100.1:443?sni=example.com"},
            {"name":"US-AI-2","uri":"mirage://pw@198.51.100.2:443?sni=example.com"}
        ]"#;
        assert_eq!(crate::failover::set_node_list(nodes_json), Some(3));
        assert!(crate::direct::set_custom_rules(
            r#"{
                "default_action":"proxy",
                "rules":[],
                "node_groups":[
                    {"name":"美国备选","mode":"fallback","nodes":["US-AI-1","US-AI-2"],"filter":"","tolerance_ms":50},
                    {"name":"美国优选","mode":"urltest","nodes":[],"filter":"(?i)^US-AI-","tolerance_ms":50}
                ]
            }"#
        ));

        // 1. 不存在的目标 → 回落主池且无副池创建
        let (p0, lbl0) = engine.resolve_outbound_pool(Some("NoSuchNode")).unwrap();
        assert!(Arc::ptr_eq(&p0, &primary_pool));
        assert!(lbl0.is_none());
        assert_eq!(engine.secondary_pools.read().unwrap().len(), 0);

        // 2. 与主节点同签名 → 复用主池且无副池创建
        let (p1, lbl1) = engine.resolve_outbound_pool(Some("Primary-HK")).unwrap();
        assert!(Arc::ptr_eq(&p1, &primary_pool));
        assert_eq!(lbl1.as_deref(), Some("Primary-HK"));
        assert_eq!(engine.secondary_pools.read().unwrap().len(), 0);

        // 3. 指定其他单节点 → 懒建轻量副池
        let (p2, lbl2) = engine.resolve_outbound_pool(Some("US-AI-1")).unwrap();
        assert!(!Arc::ptr_eq(&p2, &primary_pool));
        assert_eq!(lbl2.as_deref(), Some("US-AI-1"));
        assert_eq!(engine.secondary_pools.read().unwrap().len(), 1);

        // 4. Fallback 分组 → 复用已有健康的 US-AI-1 副池并带 "组→节点" 标签
        let (p3, lbl3) = engine
            .resolve_outbound_pool(Some("group:美国备选"))
            .unwrap();
        assert!(Arc::ptr_eq(&p3, &p2));
        assert_eq!(lbl3.as_deref(), Some("美国备选→US-AI-1"));

        // 5. Urltest 分组 → 0ms 首包快路径返回首候选并带正确标签
        let (p4, lbl4) = engine
            .resolve_outbound_pool(Some("group:美国优选"))
            .unwrap();
        assert!(Arc::ptr_eq(&p4, &p2));
        assert_eq!(lbl4.as_deref(), Some("美国优选→US-AI-1"));

        // 6. shutdown 清理全部副池
        engine.shutdown();
        assert_eq!(engine.secondary_pools.read().unwrap().len(), 0);
        assert!(p2.is_shutdown());
    }
}
