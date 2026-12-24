//! 移动端引擎: 持有出站管理 + fake-IP 映射, 提供 TUN 数据面需要的连接 API。
//!
//! 对应上游 lite.rs 的 `build_core_state` (单 Mirage 出站 + 全转发), 但更薄:
//! 没有 config_watcher / 热重载 / 看板, 配置由 App 通过 JNI 一次性注入。

use anyhow::{Context, Result};
use std::net::IpAddr;
use std::sync::Arc;

use crate::config::{self, Config};
use crate::dns::fake_ip::FakeIpMapper;
use crate::proxy::outbound::{Address, OutStream, OutboundManager, OutboundNode};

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

/// 移动端引擎。全部字段 Arc, 可跨线程共享。
pub struct Engine {
    pub outbounds: Arc<OutboundManager>,
    pub fake_ip: Arc<FakeIpMapper>,
    /// 默认出站 tag (单节点 = 那个 Mirage 出站的 tag)。
    default_tag: String,
}

impl Engine {
    /// 无全局副作用的引擎构建逻辑 (正式启动与探测路径共用)。
    /// `pool_size` 由调用方给定 (探测路径会压缩容量, 见 [`Engine::new_for_probe`])。
    /// udp_mux 仅**读**当前全局开关参与配置派生, 绝不在此写全局 (写全局的副作用在 `Engine::new`)。
    fn build(node: &NodeInfo, pool_size: usize) -> Result<Arc<Self>> {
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
        let fake_ip = FakeIpMapper::new(FAKE_IP_CIDR).context("初始化 fake-IP 失败")?;
        Ok(Arc::new(Self {
            outbounds: Arc::new(mgr),
            fake_ip: Arc::new(fake_ip),
            default_tag: node.tag.clone(),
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

    pub fn new(node: &NodeInfo) -> Result<Arc<Self>> {
        Self::apply_session_activation(node);
        Self::build(node, node.pool_size)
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
        Ok(Arc::new(Self {
            outbounds: Arc::new(mgr),
            fake_ip: Arc::new(fake_ip),
            default_tag: default_tag.to_string(),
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
    /// 2. 卡死检测 (M2): 存在活跃**隧道**连接 (TCP/UDP/DNS 代理) 却连续
    ///    [`TUNNEL_STALL_SEC`] 秒无隧道流量 → 服务器"半死"(连接在但吞包)。
    ///    纯直连会话 (无隧道连接) 不受影响, 避免用户空闲时误判。
    pub fn is_healthy(&self) -> bool {
        let node = match self.outbounds.get(&self.default_tag) {
            Some(n) => n,
            None => return false,
        };
        if !node.is_healthy() {
            return false;
        }
        if tunnel_stalled(
            crate::monitor::tunnel_conn_count(),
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

    /// 重置 Fake-IP 映射、直连 DNS 缓存与会话度量状态 (VPN 启动/重连时清理历史残留)
    pub fn reset_dns_and_fake_ip(&self) {
        self.fake_ip.clear();
        crate::tun::dns::clear_direct_cache();
        crate::monitor::reset_session();
        tracing::info!("[Engine] Fake-IP 映射、直连 DNS 缓存与会话度量已重置");
    }

    /// 移动端网络环境改变或唤醒时，主动冲刷所有出站节点中的空闲预热连接，
    /// 迫使下一次请求使用最新绑定的网卡与网络路由。
    pub fn flush_pool(&self) {
        self.outbounds.purge_idle();
    }

    /// 安全终止引擎所有出站连接池与后台协程
    pub fn shutdown(&self) {
        self.outbounds.shutdown();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 隧道卡死判定阈值: 活跃隧道连接存在但超过该秒数无隧道流量 → 不健康。
pub const TUNNEL_STALL_SEC: u64 = 30;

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
