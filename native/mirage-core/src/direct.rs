//! 路由规则引擎: 复合多条件判定 (直连 vs 代理 vs 拦截)。
//!
//! 100% 由 Geo 动态规则库 (geosite.dat / geoip.dat) 与用户自定义复合规则驱动。
//! 支持:
//! - 复合条件组合 (AND / OR 逻辑算子)
//! - 多维度匹配: GeoSite, GeoIP, Domain (Suffix/Exact/Keyword/Regex), IP-CIDR, Port/Port-Range, Protocol (TCP/UDP)
//! - 规则启用/禁用状态 (Enabled)
//! - 首条命中即生效 (First Match Wins)
//! - 策略指定出口节点 (规则可选 `target_node`, 仅 Proxy 动作生效)
//! - 按地区自动优选组 (可选顶层 `node_groups`: Urltest 防抖优选 / Fallback 顺序回退)

use std::net::IpAddr;
use std::sync::{OnceLock, RwLock};
use tracing::debug;

use crate::geo::{match_geoip_code, match_geosite_tag, IpCidr, Ipv4Cidr, Ipv6Cidr};

/// 规则动作
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RuleAction {
    Direct,
    #[default]
    Proxy,
    Block,
}

impl RuleAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            RuleAction::Direct => "direct",
            RuleAction::Proxy => "proxy",
            RuleAction::Block => "block",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "direct" => RuleAction::Direct,
            "block" | "reject" => RuleAction::Block,
            _ => RuleAction::Proxy,
        }
    }
}

/// 复合逻辑算子
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatchLogic {
    #[default]
    Or,
    And,
}

impl MatchLogic {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "AND" => MatchLogic::And,
            _ => MatchLogic::Or,
        }
    }
}

/// 单个原子匹配条件
#[derive(Debug, Clone)]
pub enum ConditionKind {
    GeoSite(String),
    GeoIp(String),
    DomainSuffix(String),
    DomainExact(String),
    DomainKeyword(String),
    DomainRegex(String, Option<regex::Regex>),
    /// [CORE-02] 双栈 CIDR 条件: 解析阶段已严格校验 (非法 IP / 非法前缀一律拒绝),
    /// 不再持有 `Option` 空 CIDR 占位 (防止 unwrap_or(32) 掩盖非法前缀放大成 /1)。
    IpCidr(String, IpCidr),
    Port(Vec<u16>, Vec<(u16, u16)>), // 单端口列表 + 端口范围区间 (min, max)
    Protocol(String),                // "tcp" | "udp"
}

impl ConditionKind {
    pub fn matches(
        &self,
        domain: Option<&str>,
        ip: Option<IpAddr>,
        port: Option<u16>,
        protocol: Option<&str>,
    ) -> bool {
        match self {
            ConditionKind::GeoSite(tag) => {
                if let Some(d) = domain {
                    match_geosite_tag(tag, d)
                } else {
                    false
                }
            }
            ConditionKind::GeoIp(code) => {
                if let Some(ip_addr) = ip {
                    if is_fake_ip(ip_addr) {
                        return false;
                    }
                    match_geoip_code(code, ip_addr)
                } else {
                    false
                }
            }
            ConditionKind::DomainSuffix(s) => {
                if let Some(d) = domain {
                    let d_lower = d.trim_end_matches('.').to_ascii_lowercase();
                    d_lower == *s || d_lower.ends_with(&format!(".{s}"))
                } else {
                    false
                }
            }
            ConditionKind::DomainExact(s) => {
                if let Some(d) = domain {
                    d.trim_end_matches('.').eq_ignore_ascii_case(s)
                } else {
                    false
                }
            }
            ConditionKind::DomainKeyword(s) => {
                if let Some(d) = domain {
                    d.to_ascii_lowercase().contains(s)
                } else {
                    false
                }
            }
            ConditionKind::DomainRegex(raw, re) => {
                if let Some(d) = domain {
                    if let Some(r) = re {
                        r.is_match(d)
                    } else {
                        d.contains(raw)
                    }
                } else {
                    false
                }
            }
            ConditionKind::IpCidr(_, cidr) => {
                let Some(ip_addr) = ip else {
                    return false;
                };
                match (ip_addr, cidr) {
                    (IpAddr::V4(v4), IpCidr::V4(c)) => {
                        // 所有 CIDR 规则均跳过 Fake-IP: 既防止 0.0.0.0/0 误伤, 也避免
                        // sys_fake_ip_guard 在步骤 2 抢先截走国内域名 (步骤 3 CN 直连必须先于兜底);
                        // Fake-IP 在 default_action=direct 下的代理保护在步骤 5 兜底前独立执行。
                        if is_fake_ip(ip_addr) {
                            return false;
                        }
                        c.contains(v4)
                    }
                    (IpAddr::V6(v6), IpCidr::V6(c)) => c.contains(v6),
                    (IpAddr::V6(v6), IpCidr::V4(c)) => {
                        // IPv4-mapped IPv6 (::ffff:a.b.c.d) 归一后匹配 V4 CIDR
                        let Some(v4) = v6.to_ipv4_mapped() else {
                            return false;
                        };
                        if is_fake_ip(IpAddr::V4(v4)) {
                            return false;
                        }
                        c.contains(v4)
                    }
                    (IpAddr::V4(_), IpCidr::V6(_)) => false,
                }
            }
            ConditionKind::Port(singles, ranges) => {
                if let Some(p) = port {
                    if singles.contains(&p) {
                        return true;
                    }
                    for &(start, end) in ranges {
                        if p >= start && p <= end {
                            return true;
                        }
                    }
                }
                false
            }
            ConditionKind::Protocol(proto) => {
                if let Some(p) = protocol {
                    p.eq_ignore_ascii_case(proto)
                } else {
                    false
                }
            }
        }
    }
}

/// 地区优选组模式 (对齐 Mirage-rs urltest/fallback 组语义的移动端裁剪)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GroupMode {
    #[default]
    Urltest,
    Fallback,
}

impl GroupMode {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "fallback" => GroupMode::Fallback,
            _ => GroupMode::Urltest,
        }
    }
}

/// 按地区自动优选组配置 (懒加载轻量副池: 仅当流量实际命中时才按需建池,
/// 未命中节点 0 Socket、0 内存、0 心跳)。
#[derive(Debug, Clone)]
pub struct NodeGroupConfig {
    pub name: String,
    pub mode: GroupMode,
    /// 显式勾选的节点名称列表 (按顺序)
    pub nodes: Vec<String>,
    /// 可选正则过滤节点名 (如 "(?i)jp|日本"), 编译失败安全忽略为 None
    pub filter_raw: String,
    pub filter: Option<regex::Regex>,
    /// Urltest 防抖容差 (毫秒, 缺省或为 0 时回落 50)
    pub tolerance_ms: u64,
}

/// 复合规则实体
#[derive(Debug, Clone)]
pub struct CompositeRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub logic: MatchLogic,
    pub conditions: Vec<ConditionKind>,
    pub action: RuleAction,
    /// 策略指定出口节点 (可选 JSON 字段 `"target_node"`):
    /// 仅 `action == Proxy` 时保留, 其他动作与空/纯空白一律归一为 `None`。
    pub target_node: Option<String>,
}

impl CompositeRule {
    pub fn matches(
        &self,
        domain: Option<&str>,
        ip: Option<IpAddr>,
        port: Option<u16>,
        protocol: Option<&str>,
    ) -> bool {
        if !self.enabled || self.conditions.is_empty() {
            return false;
        }

        match self.logic {
            MatchLogic::Or => {
                for c in &self.conditions {
                    if c.matches(domain, ip, port, protocol) {
                        return true;
                    }
                }
                false
            }
            MatchLogic::And => {
                for c in &self.conditions {
                    if !c.matches(domain, ip, port, protocol) {
                        return false;
                    }
                }
                true
            }
        }
    }
}

/// 全局规则仓库
#[derive(Default)]
pub struct RouterStore {
    pub rules: Vec<CompositeRule>,
    pub default_action: RuleAction,
    /// 按地区自动优选组 (键 = `name.trim()`; 查找另支持忽略大小写, 见 [`get_node_group`])
    pub node_groups: std::collections::HashMap<String, NodeGroupConfig>,
}

fn router_store() -> &'static RwLock<RouterStore> {
    static R: OnceLock<RwLock<RouterStore>> = OnceLock::new();
    R.get_or_init(|| RwLock::new(RouterStore::default()))
}

static BLOCK_QUIC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_block_quic(block: bool) {
    BLOCK_QUIC.store(block, std::sync::atomic::Ordering::Relaxed);
}

pub fn is_block_quic() -> bool {
    BLOCK_QUIC.load(std::sync::atomic::Ordering::Relaxed)
}

/// 判断是否为 Fake-IP 虚拟保留地址 (198.18.0.0/15, 即 198.18.0.0 ~ 198.19.255.255)
#[inline]
pub fn is_fake_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => (u32::from(v4) & 0xFFFE0000) == 0xC6120000,
        _ => false,
    }
}

/// 判断 IP 是否为私有 IP / 局域网保留 IP (RFC 1918 / RFC 3927 / CGNAT / 组播 / 广播)
///
/// ⚠️ 绝不可走代理: 任何发往局域网路由器、NAS、打印机、智能家居设备的私有单播与组播必须走本地直连。
pub fn is_private_ip(ip: IpAddr) -> bool {
    if is_fake_ip(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            let u = u32::from(v4);
            // 10.0.0.0/8 (RFC 1918)
            (u & 0xFF000000) == 0x0A000000
            // 172.16.0.0/12 (RFC 1918)
            || (u & 0xFFF00000) == 0xAC100000
            // 192.168.0.0/16 (RFC 1918)
            || (u & 0xFFFF0000) == 0xC0A80000
            // 127.0.0.0/8 (Loopback)
            || (u & 0xFF000000) == 0x7F000000
            // 169.254.0.0/16 (Link-Local RFC 3927)
            || (u & 0xFFFF0000) == 0xA9FE0000
            // 100.64.0.0/10 (CGNAT RFC 6598)
            || (u & 0xFFC00000) == 0x64400000
            // 224.0.0.0/4 (Multicast RFC 5771)
            || (u & 0xF0000000) == 0xE0000000
            // 240.0.0.0/4 (Reserved / Broadcast RFC 1112)
            || (u & 0xF0000000) == 0xF0000000
            // 0.0.0.0/8 ("This network" RFC 1122)
            || (u & 0xFF000000) == 0x00000000
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            // ::1 (Loopback) or :: (Unspecified)
            v6.is_loopback() || v6.is_unspecified()
            // fe80::/10 (Link-Local Unicast)
            || (segs[0] & 0xFFC0) == 0xFE80
            // fc00::/7 (Unique Local Address ULA)
            || (segs[0] & 0xFE00) == 0xFC00
            // ff00::/8 (Multicast)
            || (segs[0] & 0xFF00) == 0xFF00
            // ::ffff:0:0/96 (IPv4-mapped IPv6)
            || (segs[0] == 0 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0xFFFF && {
                let v4 = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xFF) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xFF) as u8,
                );
                is_private_ip(IpAddr::V4(v4))
            })
        }
    }
}

/// 静态局域网与路由器管理域名列表 (严格限定为路由器本地后台管理域名)
const LAN_ROUTER_EXACT_DOMAINS: &[&str] = &[
    "router.asus.com",
    "asusrouter.com",
    "tplogin.cn",
    "tplinkwifi.net",
    "tplinklogin.net",
    "miwifi.com",
    "tendawifi.com",
    "pcloudlink.com",
    "phicomm.me",
    "zte.home",
    "my.router",
    "netcore.cc",
    "melogin.cn",
    "falogin.cn",
    "hiwifi.com",
    "leike.cc",
    "routerlogin.net",
    "routerlogin.com",
    "speedport.ip",
    "fritz.box",
    "repeater.setup",
    "router.ctc",
    "gateway.zte",
];

const LAN_DOMAIN_SUFFIXES: &[&str] = &[
    "local",
    "lan",
    "home.arpa",
    "localhost",
    "internal",
    "home",
    "corp",
    "box",
];

/// 判断域名是否属于局域网主机名、mDNS 或主流路由器后台管理域名
pub fn is_lan_or_router_domain(domain: &str) -> bool {
    let d = domain.trim_end_matches('.').to_ascii_lowercase();
    if LAN_ROUTER_EXACT_DOMAINS
        .iter()
        .any(|&r| d == r || d.ends_with(&format!(".{r}")))
    {
        return true;
    }
    for &s in LAN_DOMAIN_SUFFIXES {
        if d == s || d.ends_with(&format!(".{s}")) {
            return true;
        }
    }
    false
}

/// 局域网主流路由器管理域名默认回退 IP (严格匹配域名全等或合法子域后缀，杜绝 substring 伪造劫持)
pub fn default_router_ip_for_domain(domain: &str) -> Option<IpAddr> {
    let d = domain.trim_end_matches('.').to_ascii_lowercase();
    let matches = |target: &str| d == target || d.ends_with(&format!(".{target}"));
    if matches("miwifi.com") {
        Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 31, 1)))
    } else if matches("tendawifi.com") {
        Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 0, 1)))
    } else if matches("phicomm.me") || matches("speedport.ip") {
        Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 2, 1)))
    } else if matches("fritz.box") {
        Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 178, 1)))
    } else if matches("router.asus.com")
        || matches("asusrouter.com")
        || matches("tplogin.cn")
        || matches("tplinkwifi.net")
        || matches("melogin.cn")
        || matches("falogin.cn")
        || matches("hiwifi.com")
        || matches("netcore.cc")
        || matches("leike.cc")
    {
        Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 1)))
    } else {
        None
    }
}

/// 判断 IP 是否属于中国段 (优先查动态加载的 GeoIP: CN，未就绪时二分查找内置 7730 条 CN IP 段)
///
/// ⚠️ 二分正确性前提: 不能用 partition_point 按 net 直接二分 —— CN_IPV4 的 net 并非全部
/// 对齐 CIDR 基点且段间存在重叠 (实测 20 万随机 IP 采样有 ~0.6% 误判)。必须先把每段转成
/// 真实区间 [start, end] 并合并重叠, 再对合并后的互斥区间二分 (与 R1 修复同思路)。
pub fn is_cn_ip(ip: IpAddr) -> bool {
    if is_fake_ip(ip) {
        return false;
    }
    if match_geoip_code("CN", ip) {
        return true;
    }

    // 2. 静态内置网段兜底二分查找
    if let IpAddr::V4(v4) = ip {
        let target = u32::from(v4);
        static CN_RANGES: std::sync::LazyLock<Vec<(u32, u32)>> = std::sync::LazyLock::new(|| {
            // 每段 → 真实 [start, end] (按 CIDR 语义: 网络号相同即命中)
            let mut ranges: Vec<(u32, u32)> = crate::direct_cn_ipv4::CN_IPV4
                .iter()
                .map(|&(net, prefix)| {
                    let mask = if prefix == 0 {
                        0
                    } else {
                        !0u32 << (32 - prefix)
                    };
                    let start = net & mask;
                    let end = start | !mask;
                    (start, end)
                })
                .collect();
            ranges.sort_unstable_by_key(|&(start, _)| start);
            // 合并重叠与相邻区间 (保证互斥, 二分正确)
            let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
            for (s, e) in ranges {
                if let Some(last) = merged.last_mut() {
                    if s <= last.1.saturating_add(1) {
                        if e > last.1 {
                            last.1 = e;
                        }
                        continue;
                    }
                }
                merged.push((s, e));
            }
            merged
        });
        let found = CN_RANGES.binary_search_by(|&(start, end)| {
            if target < start {
                std::cmp::Ordering::Greater
            } else if target > end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        });
        if found.is_ok() {
            return true;
        }
    } else if let IpAddr::V6(v6) = ip {
        let segs = v6.segments();
        let top = segs[0];
        // 中国大陆高置信 IPv6 运营商/教育/科研/企业分配地址块 (APNIC / CNNIC 专属段):
        // ⚠️ 严禁使用粗粒度 2400::/12！2400::/12 是 APNIC 分配给整个亚太地区的总保留块，
        // 日本 NTT(2400:8500::/32)、IIJ(2400:1f00::/32)、韩国(2400:2e00::/32)、新加坡、台湾等大量亚太 IP 均在此块内。
        //
        // 静态高置信国内段:
        // - 2408::/16 (中国联通)
        // - 2409::/16 (中国移动)
        // - 240a::/16 (CERNET 教育网)
        // - 240b::/16 (CSTNET 科技网)
        // - 240c::/16, 240d::/16, 240e::/16 (中国电信)
        // - 240f::/16 (中国铁通)
        // - 2400:3200::/32 (阿里公共 DNS / 阿里云)
        // - 2400:da00::/32 (百度公共 DNS / 百度云)
        // - 2001:da8::/32 (CERNET2 中国教育网)
        // - 2001:250::/32 (CSTNET 中国科技网)
        // - 2001:cc0::/32 (CERNET)
        if (0x2408..=0x240f).contains(&top)
            || (top == 0x2400 && (segs[1] == 0x3200 || segs[1] == 0xda00))
            || (top == 0x2001 && (segs[1] == 0xda8 || segs[1] == 0x250 || segs[1] == 0xcc0))
        {
            return true;
        }
    }
    false
}

/// 校验上游 DNS 应答 IP 是否为可信的中国大陆公网 IP
/// (严格拒绝私有 IP、保留地址与 240.0.0.0/4 Bogon 投毒 IP)
pub fn is_trustworthy_cn_answer(ip: IpAddr) -> bool {
    !is_private_ip(ip) && is_cn_ip(ip)
}

/// 已知典型境外主流服务根域名 (防止 GeoSite:CN 上游数据库污染误将 Google/YouTube/Telegram/X 等判定为国内直连)
pub fn is_known_non_cn_domain(domain: &str) -> bool {
    let d = domain.trim_end_matches('.').to_ascii_lowercase();
    const NON_CN_ROOTS: &[&str] = &[
        // Google 生态
        "google.com",
        "googleapis.com",
        "googlevideo.com",
        "gstatic.com",
        "ggpht.com",
        "gvt1.com",
        "gvt2.com",
        "1e100.net",
        "googleusercontent.com",
        "googleadservices.com",
        "googlesyndication.com",
        "google-analytics.com",
        "doubleclick.net",
        "youtube.com",
        "youtu.be",
        "ytimg.com",
        "yt.be",
        "android.com",
        "g.co",
        "goo.gl",
        // Telegram
        "telegram.org",
        "t.me",
        "telesco.pe",
        "tdesktop.com",
        "telegra.ph",
        "telegram.me",
        // Twitter / X
        "twitter.com",
        "x.com",
        "twimg.com",
        "t.co",
        // Meta (Facebook, Instagram, WhatsApp, Threads)
        "facebook.com",
        "fbcdn.net",
        "instagram.com",
        "cdninstagram.com",
        "whatsapp.com",
        "threads.net",
        // 国际流媒体
        "netflix.com",
        "nflxvideo.net",
        "nflximg.net",
        "nflxext.com",
        "spotify.com",
        "scdn.co",
        "spotifycdn.com",
        "disneyplus.com",
        "disney.com",
        "hbo.com",
        "max.com",
        "paramountplus.com",
        "ted.com",
        "tedcdn.com",
        // 开发者平台与代码托管
        "github.com",
        "githubusercontent.com",
        "github.io",
        "git.io",
        "gitlab.com",
        "bitbucket.org",
        "docker.com",
        "docker.io",
        "npmjs.org",
        "npmjs.com",
        "pypi.org",
        "crates.io",
        // AI 专区
        "openai.com",
        "chatgpt.com",
        "oaistatic.com",
        "oaiusercontent.com",
        "anthropic.com",
        "claude.ai",
        "x.ai",
        "grok.com",
        "midjourney.com",
        "huggingface.co",
        "perplexity.ai",
        "cursor.com",
        "cursor.sh",
        "groq.com",
        "mistral.ai",
        "cohere.com",
        // 国际社交与媒体
        "tiktok.com",
        "tiktokv.com",
        "byteoversea.com",
        "ibytedtos.com",
        "musical.ly",
        "wikipedia.org",
        "wikimedia.org",
        "reddit.com",
        "redd.it",
        "medium.com",
        "pinterest.com",
        "quora.com",
        "discord.com",
        "discordapp.com",
        "discord.gg",
        "line.me",
        "kakao.com",
        // 云基础设施与企业服务
        "cloudflare.com",
        "cloudflare-dns.com",
        "apple.com",
        "icloud.com",
        "aaplimg.com",
        "mzstatic.com",
        "microsoft.com",
        "live.com",
        "office.com",
        "azure.com",
        "bing.com",
        "windows.com",
        "msn.com",
        "amazon.com",
        "amazonaws.com",
        "steamcommunity.com",
        "steampowered.com",
        "epicgames.com",
        "playstation.com",
        "nintendo.com",
        "nintendo.net",
        "notion.so",
        "figma.com",
        "slack.com",
        // 国际支付与金融
        "paypal.com",
        "stripe.com",
        "binance.com",
        "coinbase.com",
        "okx.com",
    ];
    for &root in NON_CN_ROOTS {
        if d == root || d.ends_with(&format!(".{root}")) {
            return true;
        }
    }
    false
}

/// 严格国内域名判定 (只查内置白名单 + .cn 后缀, 不查 Geo 数据)。
pub fn is_cn_domain_strict(domain: &str) -> bool {
    if is_known_non_cn_domain(domain) {
        return false;
    }
    let d_lower = domain.trim_end_matches('.').to_ascii_lowercase();
    if d_lower.ends_with(".cn") || d_lower == "cn" {
        return true;
    }
    for &d in crate::direct_cn_domains::CN_DOMAINS {
        if d_lower == d || d_lower.ends_with(&format!(".{d}")) {
            return true;
        }
    }
    false
}

pub fn is_cn_domain(domain: &str) -> bool {
    if is_known_non_cn_domain(domain) {
        return false;
    }
    if match_geosite_tag("CN", domain) {
        return true;
    }
    let d_lower = domain.trim_end_matches('.').to_ascii_lowercase();
    if d_lower.ends_with(".cn") || d_lower == "cn" {
        return true;
    }
    for &d in crate::direct_cn_domains::CN_DOMAINS {
        if d_lower == d || d_lower.ends_with(&format!(".{d}")) {
            return true;
        }
    }
    false
}

pub fn builtin_domains() -> Vec<String> {
    crate::direct_cn_domains::CN_DOMAINS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

pub fn builtin_ip_count() -> usize {
    crate::direct_cn_ipv4::CN_IPV4.len()
}

/// 规则命中统计: key = "rule_id|name|action", 值 = 命中次数
fn rule_hits(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::atomic::AtomicU64>> {
    static H: OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::atomic::AtomicU64>>,
    > = OnceLock::new();
    H.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn record_rule_hit(id: &str, name: &str, action: &str) {
    let key = format!("{id}|{name}|{action}");
    let mut map = rule_hits().lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_default()
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub fn get_rule_hits() -> String {
    let map = rule_hits().lock().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<serde_json::Value> = Vec::new();
    for (key, hits) in map.iter() {
        let mut parts = key.splitn(3, '|');
        if let (Some(id), Some(name), Some(action)) = (parts.next(), parts.next(), parts.next()) {
            list.push(serde_json::json!({
                "kind": id,
                "pattern": name,
                "action": action,
                "hits": hits.load(std::sync::atomic::Ordering::Relaxed),
            }));
        }
    }
    serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string())
}

pub fn reset_rule_hits() {
    rule_hits()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// 出站模式 (Outbound Mode)
/// 0 = Rule (规则模式，默认)
/// 1 = GlobalProxy (全局代理模式)
/// 2 = Direct (全局直连模式)
static OUTBOUND_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn set_outbound_mode(mode: u8) {
    OUTBOUND_MODE.store(mode, std::sync::atomic::Ordering::Relaxed);
    tracing::info!(
        "[ROUTER] 出站模式已切换为: {}",
        match mode {
            1 => "全局代理 (GlobalProxy)",
            2 => "直接连接 (Direct)",
            _ => "规则分流 (Rule)",
        }
    );
}

pub fn get_outbound_mode() -> u8 {
    OUTBOUND_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

/// 规则决策来源分类 (精确区分局域网、全局模式、用户规则、域名白名单与默认动作)
///
/// 数据面据此区分「用户显式授权的直连」与「Default 兜底的直连」，
/// 前者兑现用户意图，后者必须走防泄露降级。变体的可达性并不均匀，
/// 直连数据面 (`tun::tcp::resolve_direct_target`) 实际只会见到其中一部分:
///
/// - `Lan` / `Rule` / `CnDomain` / `DynamicLearned`: 正常可达
/// - `GlobalMode`: 仅全局直连 (mode 2) 可达; 全局代理 (mode 1) 判定为 Proxy，不进直连路径
/// - `CnIp`: 不可达。该变体只在无域名的裸 IP 请求上产生，
///   而裸 IP 请求的目标不是 Fake-IP，走不到需要域名解析的分支
/// - `Default`: 仅当用户把 `default_action` 配成 `direct` 时可达
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionSource {
    Lan,
    GlobalMode,
    Rule,
    CnDomain,
    DynamicLearned,
    CnIp,
    Default,
}

/// 综合决策请求的目标动作、决策来源、匹配细节与策略指定出口节点。
///
/// 第 4 个返回值仅当 Rule 模式下命中配置了 `target_node` 的 `Proxy` 规则时为
/// `Some(target)`; `GlobalProxy` / `GlobalDirect` / 默认兜底 / Direct / Block
/// 一律返回 `None` (数据面走默认主池)。
pub fn route_decision_full(
    domain: Option<&str>,
    ip: Option<IpAddr>,
    port: Option<u16>,
    protocol: Option<&str>,
) -> (RuleAction, DecisionSource, String, Option<String>) {
    // 0. 私有 IP / 局域网主机与路由器后台域名内置本地直连 (最高保护，任何模式均不破坏 LAN)
    if let Some(ip_addr) = ip {
        // 拦截发往 Mirage 本地 DNS 虚拟地址 (198.19.0.53) 的 TCP 请求 (如 Android 14/15/16 DoT 853 端口探测)
        // 立即 Block 触发 RST，使 Android 系统 DnsResolver 0ms 快速回退到标准 UDP 53，杜绝 15 秒挂起
        if ip_addr == IpAddr::V4(std::net::Ipv4Addr::new(198, 19, 0, 53)) {
            return (
                RuleAction::Block,
                DecisionSource::Lan,
                "Block: Local DNS Virtual IP TCP".to_string(),
                None,
            );
        }
        if is_private_ip(ip_addr) {
            return (
                RuleAction::Direct,
                DecisionSource::Lan,
                "Private IP (LAN)".to_string(),
                None,
            );
        }
    }
    if let Some(dom) = domain {
        if is_lan_or_router_domain(dom) {
            return (
                RuleAction::Direct,
                DecisionSource::Lan,
                "Router / LAN Domain".to_string(),
                None,
            );
        }
    }

    // 1. 全局模式判断 (Global Proxy / Direct Override)
    let mode = get_outbound_mode();
    if mode == 1 {
        return (
            RuleAction::Proxy,
            DecisionSource::GlobalMode,
            "Global Proxy Override".to_string(),
            None,
        );
    } else if mode == 2 {
        return (
            RuleAction::Direct,
            DecisionSource::GlobalMode,
            "Global Direct Override".to_string(),
            None,
        );
    }

    let r = router_store().read().unwrap_or_else(|e| e.into_inner());

    // 2. 遍历用户自定义复合规则 (自上而下，首条命中即返回)
    for rule in &r.rules {
        if rule.matches(domain, ip, port, protocol) {
            // 防污染守卫: 若规则命中但动作是 Direct，且域名明确属于已知境外服务，跳过该直连规则
            if rule.action == RuleAction::Direct {
                if let Some(d) = domain {
                    if is_known_non_cn_domain(d) {
                        tracing::debug!(
                            "[ROUTER] 域名 [{d}] 属于已知境外服务，忽略直连规则: {}",
                            rule.name
                        );
                        continue;
                    }
                }
            }
            record_rule_hit(&rule.id, &rule.name, rule.action.as_str());
            // 策略指定出口节点: 仅 Proxy 动作携带 (解析阶段已归一, 此处再防御性过滤空白)
            let target_node = if rule.action == RuleAction::Proxy {
                rule.target_node
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            } else {
                None
            };
            return (
                rule.action,
                DecisionSource::Rule,
                format!("Rule: {}", rule.name),
                target_node,
            );
        }
    }

    // 3. 国内域名智能直连判定 (静态白名单 + DNS 动态学习缓存)
    if let Some(dom) = domain {
        if is_cn_domain(dom) {
            return (
                RuleAction::Direct,
                DecisionSource::CnDomain,
                "CN Domain (Direct)".to_string(),
                None,
            );
        }
        if let Some(true) = crate::tun::dns::is_dynamic_direct_domain(dom) {
            return (
                RuleAction::Direct,
                DecisionSource::DynamicLearned,
                "Dynamic CN Domain (Learned)".to_string(),
                None,
            );
        }
        // 注意: 若动态学习为 Some(false) 或 None，不在此短路阻断，平滑落入第 4 步 CN IP 强证据判定
    }

    // 4. 国内裸 IP 智能直连兜底 (GeoIP / CIDR 二分查找)
    if let Some(ip_addr) = ip {
        if is_cn_ip(ip_addr) {
            return (
                RuleAction::Direct,
                DecisionSource::CnIp,
                "CN IP (Direct)".to_string(),
                None,
            );
        }
    }

    // 5. 回退至默认动作 (境外未命中规则默认走 proxy)
    let action = r.default_action;
    // [CORE-07] Fake-IP 兜底代理保护: 经过用户规则与 CN 域名直连后仍未命中的 Fake-IP 流量,
    // 即使 default_action 设为 Direct 也绝不可落入裸 Fake-IP 直连, 强制拉回 Proxy。
    if action == RuleAction::Direct && ip.is_some_and(is_fake_ip) {
        record_rule_hit(
            "sys_fake_ip_guard",
            "Fake-IP 虚拟网段代理保护 (系统保护)",
            RuleAction::Proxy.as_str(),
        );
        return (
            RuleAction::Proxy,
            DecisionSource::Rule,
            "Rule: Fake-IP 虚拟网段代理保护 (系统保护)".to_string(),
            None,
        );
    }
    (
        action,
        DecisionSource::Default,
        format!("Default {:?}", action),
        None,
    )
}

/// 综合决策请求的目标动作、决策来源与匹配细节 (用于准确路由执行与防泄露安全降级)。
/// 委托 [`route_decision_full`], 丢弃第 4 元策略指定出口节点, 100% 向后兼容旧三元组接口。
pub fn route_decision_sourced(
    domain: Option<&str>,
    ip: Option<IpAddr>,
    port: Option<u16>,
    protocol: Option<&str>,
) -> (RuleAction, DecisionSource, String) {
    let (action, source, matched_rule, _target_node) =
        route_decision_full(domain, ip, port, protocol);
    (action, source, matched_rule)
}

/// 综合决策请求的目标动作 (支持传入 域名、IP、端口、协议)
///
/// 仅在调用方确实不关心决策来源时使用 (如 `should_direct` / `should_block` 这类布尔判定)。
/// 数据面执行路径必须用 [`route_decision_sourced`]: 丢掉 [`DecisionSource`] 会让
/// 下游无法区分「用户显式规则」与「Default 兜底」，正是 N1 回归的成因。
pub fn route_decision(
    domain: Option<&str>,
    ip: Option<IpAddr>,
    port: Option<u16>,
    protocol: Option<&str>,
) -> RuleAction {
    route_decision_sourced(domain, ip, port, protocol).0
}

/// 解析单端口或端口范围字符串 (如 "80,443,8000-8080")
fn parse_ports(s: &str) -> (Vec<u16>, Vec<(u16, u16)>) {
    let mut singles = Vec::new();
    let mut ranges = Vec::new();

    for part in s.split(',') {
        let trimmed = part.trim();
        if let Some(dash_idx) = trimmed.find('-') {
            let start = trimmed[..dash_idx].trim().parse::<u16>().ok();
            let end = trimmed[dash_idx + 1..].trim().parse::<u16>().ok();
            if let (Some(s), Some(e)) = (start, end) {
                if s <= e {
                    ranges.push((s, e));
                }
            }
        } else if let Ok(p) = trimmed.parse::<u16>() {
            singles.push(p);
        }
    }

    (singles, ranges)
}

/// 安全清洗并注入系统保护规则 (对齐 meow strip_and_inject 设计)
///
/// 1. 过滤掉语法无效、空条件、非法的脏规则
/// 2. 注入顶级优先保护规则:
///    - LAN 私有网段 (RFC 1918 / 路由器后台域名) 强制直连保护
/// 3. 注入 Fake-IP 虚拟网段代理保护 (198.18.0.0/15 -> Proxy)
/// 4. 兜底注入统一默认动作
pub fn strip_and_inject_rules(raw_rules_json: &str) -> String {
    let parsed: serde_json::Value = match serde_json::from_str(raw_rules_json) {
        Ok(v) => v,
        Err(_) => serde_json::json!({
            "rules": [],
            "default_action": "proxy"
        }),
    };

    let default_action = parsed
        .get("default_action")
        .and_then(|x| x.as_str())
        .unwrap_or("proxy");

    let mut clean_rules: Vec<serde_json::Value> = Vec::new();

    // ── 注入 1: 强制系统最高优先级保护规则 (LAN 私有网段与路由器直连) ──
    clean_rules.push(serde_json::json!({
        "id": "sys_lan_private_direct",
        "name": "局域网与路由器私有地址直连 (系统保护)",
        "enabled": true,
        "action": "direct",
        "logic": "OR",
        "conditions": [
            { "type": "geoip", "pattern": "PRIVATE" },
            { "type": "geosite", "pattern": "PRIVATE" }
        ]
    }));

    // ── 注入 2: 过滤与清洗用户规则 ──
    if let Some(arr) = parsed.get("rules").and_then(|a| a.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let id = item.get("id").and_then(|x| x.as_str()).unwrap_or("");
            if id.starts_with("sys_") {
                continue; // 避免重复注入
            }
            let enabled = item
                .get("enabled")
                .and_then(|x| x.as_bool())
                .unwrap_or(true);
            let action = item
                .get("action")
                .and_then(|x| x.as_str())
                .unwrap_or("proxy");
            let logic = item.get("logic").and_then(|x| x.as_str()).unwrap_or("OR");
            let name = item
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("自定义规则");

            let mut valid_conditions = Vec::new();

            if let Some(cond_arr) = item.get("conditions").and_then(|c| c.as_array()) {
                for cond in cond_arr {
                    let ctype = cond
                        .get("type")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim();
                    let cpat = cond
                        .get("pattern")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .trim();
                    if !ctype.is_empty()
                        && !cpat.is_empty()
                        && parse_condition_kind(ctype, cpat).is_some()
                    {
                        valid_conditions.push(serde_json::json!({
                            "type": ctype,
                            "pattern": cpat
                        }));
                    }
                }
            } else if let (Some(kind), Some(pattern)) = (
                item.get("kind")
                    .or_else(|| item.get("type"))
                    .and_then(|x| x.as_str()),
                item.get("pattern").and_then(|x| x.as_str()),
            ) {
                if !kind.trim().is_empty()
                    && !pattern.trim().is_empty()
                    && parse_condition_kind(kind, pattern).is_some()
                {
                    valid_conditions.push(serde_json::json!({
                        "type": kind.trim(),
                        "pattern": pattern.trim()
                    }));
                }
            }

            if !valid_conditions.is_empty() {
                let mut cleaned = serde_json::json!({
                    "id": if id.is_empty() { format!("user_rule_{idx}") } else { id.to_string() },
                    "name": name,
                    "enabled": enabled,
                    "action": action,
                    "logic": logic,
                    "conditions": valid_conditions
                });
                // 透传策略指定出口节点 (可选字段): trim 与非 Proxy 归一由 set_custom_rules 执行
                if let Some(tn) = item.get("target_node").and_then(|x| x.as_str()) {
                    let tn = tn.trim();
                    if !tn.is_empty() {
                        cleaned["target_node"] = serde_json::Value::String(tn.to_string());
                    }
                }
                clean_rules.push(cleaned);
            }
        }
    }

    // ── 注入 3: 注入 Fake-IP 虚拟网段代理保护 ──
    clean_rules.push(serde_json::json!({
        "id": "sys_fake_ip_guard",
        "name": "Fake-IP 虚拟网段代理保护 (系统保护)",
        "enabled": true,
        "action": "proxy",
        "logic": "OR",
        "conditions": [
            { "type": "cidr", "pattern": "198.18.0.0/15" }
        ]
    }));

    // 透传按地区自动优选组 (可选顶层字段): 解析与校验由 set_custom_rules 执行
    let result = match parsed.get("node_groups").and_then(|g| g.as_array()) {
        Some(groups) => serde_json::json!({
            "rules": clean_rules,
            "default_action": default_action,
            "node_groups": groups.clone()
        }),
        None => serde_json::json!({
            "rules": clean_rules,
            "default_action": default_action
        }),
    };

    serde_json::to_string(&result).unwrap_or_else(|_| raw_rules_json.to_string())
}

/// 设置自定义规则 (经过 strip_and_inject 安全清洗与注入)
pub fn set_custom_rules(json: &str) -> bool {
    // [CORE-13] 非法 JSON / 非 Object 根必须在注入前拒绝: 直接返回 false 并保留既有规则,
    // 严禁回退成空规则覆盖用户已生效配置。
    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(v) if v.is_object() => {}
        _ => {
            debug!("[ROUTER] set_custom_rules 拒绝非法 JSON 输入, 保留既有规则");
            return false;
        }
    }
    let sanitized = strip_and_inject_rules(json);
    let parsed: Result<serde_json::Value, _> = serde_json::from_str(&sanitized);
    let Ok(v) = parsed else { return false };
    let mut new_rules = Vec::new();

    let default_action = v
        .get("default_action")
        .and_then(|x| x.as_str())
        .map(RuleAction::from_str)
        .unwrap_or(RuleAction::Proxy);

    if let Some(arr) = v.get("rules").and_then(|a| a.as_array()) {
        for (idx, item) in arr.iter().enumerate() {
            let enabled = item
                .get("enabled")
                .and_then(|x| x.as_bool())
                .unwrap_or(true);
            let action_str = item
                .get("action")
                .and_then(|x| x.as_str())
                .unwrap_or("proxy");
            let action = RuleAction::from_str(action_str);
            let id = item
                .get("id")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("rule_{idx}"));
            let name = item
                .get("name")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    item.get("pattern")
                        .and_then(|x| x.as_str())
                        .unwrap_or("自定义规则")
                        .to_string()
                });
            let logic_str = item.get("logic").and_then(|x| x.as_str()).unwrap_or("OR");
            let logic = MatchLogic::from_str(logic_str);

            let mut conditions = Vec::new();

            // 模式 A: 复合规则 (包含 "conditions" 数组)
            if let Some(cond_arr) = item.get("conditions").and_then(|c| c.as_array()) {
                for cond in cond_arr {
                    let (Some(ctype), Some(cpat)) = (
                        cond.get("type").and_then(|x| x.as_str()),
                        cond.get("pattern").and_then(|x| x.as_str()),
                    ) else {
                        continue;
                    };

                    if let Some(k) = parse_condition_kind(ctype, cpat) {
                        conditions.push(k);
                    }
                }
            } else if let (Some(kind), Some(pattern)) = (
                item.get("kind")
                    .or_else(|| item.get("type"))
                    .and_then(|x| x.as_str()),
                item.get("pattern").and_then(|x| x.as_str()),
            ) {
                // 模式 B: 传统单条件规则兼容
                if let Some(k) = parse_condition_kind(kind, pattern) {
                    conditions.push(k);
                }
            }

            if !conditions.is_empty() {
                // 策略指定出口节点 (可选): 仅 Proxy 动作保留; 空/纯空白归一为 None
                let target_node = if action == RuleAction::Proxy {
                    item.get("target_node")
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                } else {
                    None
                };
                new_rules.push(CompositeRule {
                    id,
                    name,
                    enabled,
                    logic,
                    conditions,
                    action,
                    target_node,
                });
            }
        }
    }

    // ── 解析按地区自动优选组 (可选顶层字段; 旧 JSON 无此字段时为空, 向后兼容) ──
    let mut new_groups: std::collections::HashMap<String, NodeGroupConfig> =
        std::collections::HashMap::new();
    if let Some(arr) = v.get("node_groups").and_then(|a| a.as_array()) {
        for g in arr {
            // 跳过 name 为空的项
            let name = g
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }
            let mode = g
                .get("mode")
                .and_then(|x| x.as_str())
                .map(GroupMode::from_str)
                .unwrap_or_default();
            let nodes = g
                .get("nodes")
                .and_then(|x| x.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let filter_raw = g
                .get("filter")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            // 正则编译失败安全忽略为 None (不因非法正则拒收整组配置)
            let filter = if filter_raw.is_empty() {
                None
            } else {
                regex::Regex::new(&filter_raw).ok()
            };
            // tolerance_ms: 缺省或为 0 时回落 50 (Urltest 防抖默认容差)
            let tolerance_ms = g
                .get("tolerance_ms")
                .and_then(|x| x.as_u64())
                .filter(|t| *t > 0)
                .unwrap_or(50);
            new_groups.insert(
                name.clone(),
                NodeGroupConfig {
                    name,
                    mode,
                    nodes,
                    filter_raw,
                    filter,
                    tolerance_ms,
                },
            );
        }
    }

    // 清理已删除/已变更旧规则的命中统计，防止 HashMap 无界内存增长
    let valid_ids: std::collections::HashSet<String> =
        new_rules.iter().map(|r| r.id.clone()).collect();
    let mut hits = rule_hits().lock().unwrap_or_else(|e| e.into_inner());
    hits.retain(|k, _| {
        let id = k.split('|').next().unwrap_or("");
        valid_ids.contains(id)
    });
    drop(hits);

    let mut store = router_store().write().unwrap_or_else(|e| e.into_inner());
    store.rules = new_rules;
    store.default_action = default_action;
    store.node_groups = new_groups;
    debug!(
        "[ROUTER] 路由规则已更新 (共 {} 条规则, {} 个节点分组, 默认动作: {:?})",
        store.rules.len(),
        store.node_groups.len(),
        store.default_action
    );
    true
}

/// 按名称查找地区优选组配置: 优先 `name.trim()` 精确匹配, 其次忽略大小写匹配。
pub fn get_node_group(name: &str) -> Option<NodeGroupConfig> {
    let key = name.trim();
    if key.is_empty() {
        return None;
    }
    let store = router_store().read().unwrap_or_else(|e| e.into_inner());
    if let Some(g) = store.node_groups.get(key) {
        return Some(g.clone());
    }
    store
        .node_groups
        .values()
        .find(|g| g.name.eq_ignore_ascii_case(key))
        .cloned()
}

/// 节点展示名: 优先 `name`; name 为空时用 URI 解析出的 `host:port` (解析失败返回空串)。
pub fn node_display_name(entry: &crate::failover::NodeEntry) -> String {
    let name = entry.name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    match crate::node_uri::NodeUri::parse(&entry.uri) {
        Ok(u) => format!("{}:{}", u.host, u.port),
        Err(_) => String::new(),
    }
}

/// 在节点清单中按名称匹配单个节点: `entry.name` 忽略大小写比较;
/// 若节点名为空则改比 URI 解析出的 `host:port`。
pub fn match_node_by_name<'a>(
    nodes: &'a [crate::failover::NodeEntry],
    want: &str,
) -> Option<&'a crate::failover::NodeEntry> {
    let want = want.trim();
    if want.is_empty() {
        return None;
    }
    nodes.iter().find(|e| {
        let name = e.name.trim();
        if !name.is_empty() {
            name.eq_ignore_ascii_case(want)
        } else {
            crate::node_uri::NodeUri::parse(&e.uri)
                .ok()
                .is_some_and(|u| format!("{}:{}", u.host, u.port).eq_ignore_ascii_case(want))
        }
    })
}

/// 解析分组成员: 先按 `group.nodes` 顺序在 `all_nodes` 中匹配 (名称忽略大小写,
/// 节点名为空时比 `host:port`); 再若 `group.filter` 为 `Some`, 按 `all_nodes` 顺序
/// 补充展示名命中正则的节点; 整个结果按 `entry.uri` 去重并保持顺序。
pub fn resolve_group_members(
    group: &NodeGroupConfig,
    all_nodes: &[crate::failover::NodeEntry],
) -> Vec<crate::failover::NodeEntry> {
    let mut out: Vec<crate::failover::NodeEntry> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    // 1. 显式勾选的节点 (按顺序)
    for want in &group.nodes {
        if let Some(entry) = match_node_by_name(all_nodes, want) {
            if seen.insert(entry.uri.clone()) {
                out.push(entry.clone());
            }
        }
    }

    // 2. 正则过滤补充 (按 all_nodes 顺序; 非法正则在解析阶段已安全忽略为 None)
    if let Some(re) = &group.filter {
        for entry in all_nodes {
            let display = node_display_name(entry);
            if !display.is_empty() && re.is_match(&display) && seen.insert(entry.uri.clone()) {
                out.push(entry.clone());
            }
        }
    }

    out
}

fn parse_condition_kind(kind: &str, pattern: &str) -> Option<ConditionKind> {
    let pat_lower = pattern.trim().to_ascii_lowercase();
    match kind.trim().to_ascii_lowercase().as_str() {
        "geosite" => Some(ConditionKind::GeoSite(pattern.trim().to_ascii_uppercase())),
        "geoip" => Some(ConditionKind::GeoIp(pattern.trim().to_ascii_uppercase())),
        "exact" | "domain_exact" => Some(ConditionKind::DomainExact(pat_lower)),
        "keyword" | "domain_keyword" => Some(ConditionKind::DomainKeyword(pat_lower)),
        "regex" | "domain_regex" => {
            let re = regex::Regex::new(pattern.trim()).ok();
            Some(ConditionKind::DomainRegex(pattern.to_string(), re))
        }
        "cidr" | "ip_cidr" => {
            // [CORE-02] 双栈严格解析: 非法 IP / 非法前缀 (如 /33、/129、/abc) 一律返回 None,
            // 由 strip_and_inject_rules 过滤拒绝, 严禁 unwrap_or(32) 掩盖非法前缀。
            let p = pattern.trim();
            let (ip_part, prefix_part) = match p.find('/') {
                Some(i) => (p[..i].trim(), Some(p[i + 1..].trim())),
                None => (p, None),
            };
            if ip_part.is_empty() {
                return None;
            }
            if let Ok(ip_v4) = ip_part.parse::<std::net::Ipv4Addr>() {
                let prefix = match prefix_part {
                    None => 32u8, // 单 IP 默认 /32
                    Some(s) => {
                        let v: u32 = s.parse().ok()?; // 严格整数解析, 拒绝对 /abc /+1 /33.0
                        if v > 32 {
                            return None;
                        }
                        v as u8
                    }
                };
                return Some(ConditionKind::IpCidr(
                    pattern.to_string(),
                    IpCidr::V4(Ipv4Cidr::new(ip_v4, prefix)),
                ));
            }
            if let Ok(ip_v6) = ip_part.parse::<std::net::Ipv6Addr>() {
                let prefix = match prefix_part {
                    None => 128u8, // 单 IP 默认 /128
                    Some(s) => {
                        let v: u32 = s.parse().ok()?;
                        if v > 128 {
                            return None;
                        }
                        v as u8
                    }
                };
                return Some(ConditionKind::IpCidr(
                    pattern.to_string(),
                    IpCidr::V6(Ipv6Cidr::new(ip_v6, prefix)),
                ));
            }
            None
        }
        "port" => {
            let (singles, ranges) = parse_ports(pattern);
            Some(ConditionKind::Port(singles, ranges))
        }
        "protocol" => Some(ConditionKind::Protocol(pat_lower)),
        _ => Some(ConditionKind::DomainSuffix(pat_lower)), // 默认 domain_suffix
    }
}

/// 判定是否应直连 (兼容旧调用)
pub fn should_direct(domain: Option<&str>, ip: Option<IpAddr>) -> bool {
    route_decision(domain, ip, None, None) == RuleAction::Direct
}

/// 判定是否应拦截 (兼容旧调用)
pub fn should_block(domain: Option<&str>, ip: Option<IpAddr>) -> bool {
    route_decision(domain, ip, None, None) == RuleAction::Block
}

/// 直连域名解析真实 IP
pub fn resolve_direct_domain(domain: &str) -> Option<IpAddr> {
    use std::net::ToSocketAddrs;
    format!("{domain}:80")
        .to_socket_addrs()
        .ok()
        .and_then(|mut iter| iter.next().map(|s| s.ip()))
}

/// 判定指定域名是否允许向国内上游公共 DNS 发起真实解析
/// (彻底防御 DNS 泄露: 排除一切 Default 兜底、排除已知境外服务、仅放行显式直连/CN 列表/国别 TLD)
pub fn should_resolve_upstream(domain: &str) -> bool {
    let d_lower = domain.trim_end_matches('.').to_ascii_lowercase();
    if is_lan_or_router_domain(&d_lower) {
        return false; // LAN 域名走默认网关 IP，禁止向公网查询 (任何模式的绝对守卫)
    }
    if get_outbound_mode() == 1 {
        return false; // 全局代理模式下静默，禁止向国内 DNS 查询 (N2)
    }
    if get_outbound_mode() == 2 {
        // 全局直连模式: 已知境外域名同样必须解析真实 IP (否则直连目标无解，
        // 数据面会静默回退代理，违背「全局直连」语义)。
        return true;
    }
    if is_known_non_cn_domain(&d_lower) {
        return false;
    }
    if d_lower.ends_with(".cn") || d_lower.ends_with(".xn--fiqs8s") {
        return true; // 中国顶级国别域名
    }
    if is_cn_domain(&d_lower) {
        return true; // 国内白名单服务 (GeoSite CN)
    }
    // 检查是否有自定义直连规则显式命中该域名 (短作用域读锁，避免与 direct_cache 锁序倒置)
    {
        let r = router_store().read().unwrap_or_else(|e| e.into_inner());
        for rule in &r.rules {
            if rule.action == RuleAction::Direct && rule.matches(Some(&d_lower), None, None, None) {
                return true;
            }
        }
    }
    if let Some(true) = crate::tun::dns::is_dynamic_direct_domain(&d_lower) {
        return true; // 已学习确认的国内域名
    }
    false
}

#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) struct TestStateGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for TestStateGuard {
    fn drop(&mut self) {
        set_outbound_mode(0);
        let _ = set_custom_rules(r#"{"rules":[],"default_action":"proxy"}"#);
        crate::tun::dns::clear_direct_cache();
    }
}

#[cfg(test)]
pub(crate) fn acquire_test_guard() -> TestStateGuard {
    let lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_outbound_mode(0);
    let _ = set_custom_rules(r#"{"rules":[],"default_action":"proxy"}"#);
    crate::tun::dns::clear_direct_cache();
    TestStateGuard { _lock: lock }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_composite_rule_and_or() {
        let _guard = acquire_test_guard();
        let json = r#"{
            "rules": [
                {
                    "id": "r1",
                    "name": "Google HTTPS AND TCP",
                    "enabled": true,
                    "logic": "AND",
                    "conditions": [
                        { "type": "domain_suffix", "pattern": "google.com" },
                        { "type": "port", "pattern": "443" },
                        { "type": "protocol", "pattern": "tcp" }
                    ],
                    "action": "proxy"
                },
                {
                    "id": "r2",
                    "name": "Local LAN",
                    "enabled": true,
                    "logic": "OR",
                    "conditions": [
                        { "type": "ip_cidr", "pattern": "192.168.0.0/16" },
                        { "type": "ip_cidr", "pattern": "10.0.0.0/8" }
                    ],
                    "action": "direct"
                }
            ],
            "default_action": "direct"
        }"#;

        assert!(set_custom_rules(json));

        // 1. Google 443 TCP -> Proxy
        let res1 = route_decision(Some("mail.google.com"), None, Some(443), Some("tcp"));
        assert_eq!(res1, RuleAction::Proxy);

        // 2. Google 80 TCP -> Fallback to Direct (because port!=443 and logic=AND)
        let res2 = route_decision(Some("mail.google.com"), None, Some(80), Some("tcp"));
        assert_eq!(res2, RuleAction::Direct);

        // 3. 192.168.1.100 -> Direct (r2 matches)
        let ip_lan: IpAddr = "192.168.1.100".parse().unwrap();
        let res3 = route_decision(None, Some(ip_lan), Some(8080), Some("tcp"));
        assert_eq!(res3, RuleAction::Direct);
    }

    #[test]
    fn test_cold_boot_domestic_fallback() {
        let _guard = acquire_test_guard();
        // 清空所有用户自定义规则，设默认动作为 proxy
        assert!(set_custom_rules(
            r#"{"rules":[], "default_action":"proxy"}"#
        ));

        // 1. 国内常见域名 (如 baidu.com, qq.com, .cn) 应直接命中内置兜底 -> Direct
        assert_eq!(
            route_decision(Some("www.baidu.com"), None, Some(443), Some("tcp")),
            RuleAction::Direct
        );
        assert_eq!(
            route_decision(Some("api.bilibili.com"), None, Some(443), Some("tcp")),
            RuleAction::Direct
        );
        assert_eq!(
            route_decision(Some("gov.cn"), None, Some(80), Some("tcp")),
            RuleAction::Direct
        );

        // 2. 国内公网 IP (如 223.5.5.5, 114.114.114.114) 应命中内置 IP 兜底 -> Direct
        let ali_dns: IpAddr = "223.5.5.5".parse().unwrap();
        assert_eq!(
            route_decision(None, Some(ali_dns), Some(53), Some("udp")),
            RuleAction::Direct
        );

        // 3. 境外域名 (如 google.com) 无规则时回退至 default_action (Proxy)
        assert_eq!(
            route_decision(Some("google.com"), None, Some(443), Some("tcp")),
            RuleAction::Proxy
        );
    }

    #[test]
    fn test_fake_ip_routing_safety() {
        let _guard = acquire_test_guard();
        let json = r#"{
            "rules": [
                {
                    "id": "r_ads",
                    "name": "Ads Block",
                    "enabled": true,
                    "logic": "OR",
                    "conditions": [{ "type": "geosite", "pattern": "category-ads-all" }],
                    "action": "block"
                },
                {
                    "id": "r_priv",
                    "name": "Private Direct",
                    "enabled": true,
                    "logic": "OR",
                    "conditions": [
                        { "type": "ip_cidr", "pattern": "192.168.0.0/16" },
                        { "type": "geoip", "pattern": "private" }
                    ],
                    "action": "direct"
                },
                {
                    "id": "r_cn",
                    "name": "CN Direct",
                    "enabled": true,
                    "logic": "OR",
                    "conditions": [{ "type": "geosite", "pattern": "cn" }],
                    "action": "direct"
                },
                {
                    "id": "r_google",
                    "name": "Google Proxy",
                    "enabled": true,
                    "logic": "OR",
                    "conditions": [{ "type": "domain_suffix", "pattern": "google.com" }],
                    "action": "proxy"
                }
            ],
            "default_action": "proxy"
        }"#;

        assert!(set_custom_rules(json));

        let fake_ip: IpAddr = "198.18.0.3".parse().unwrap();
        assert!(is_fake_ip(fake_ip));

        // 1. Google connection through Fake-IP MUST NOT match geoip:private -> must be Proxy!
        let dec1 = route_decision(
            Some("www.google.com"),
            Some(fake_ip),
            Some(443),
            Some("tcp"),
        );
        assert_eq!(
            dec1,
            RuleAction::Proxy,
            "Google over Fake-IP must be Proxy, not hijacked by geoip:private"
        );

        // 2. Real private LAN IP (192.168.1.1) MUST match geoip:private / LAN rule -> Direct
        let lan_ip: IpAddr = "192.168.1.1".parse().unwrap();
        let dec2 = route_decision(None, Some(lan_ip), Some(80), Some("tcp"));
        assert_eq!(dec2, RuleAction::Direct);

        // 3. Domestic Baidu connection through Fake-IP MUST match CN domain direct (not hijacked by sys_fake_ip_guard)
        let dec3 = route_decision(Some("www.baidu.com"), Some(fake_ip), Some(443), Some("tcp"));
        assert_eq!(
            dec3,
            RuleAction::Direct,
            "国内域名走 Fake-IP 必须命中步骤 3 CN 域名直连, 不得被 sys_fake_ip_guard 劫持走代理"
        );

        // 4. Foreign domain without explicit rule over Fake-IP MUST fall back to default_action (Proxy)
        let dec4 = route_decision(Some("twitter.com"), Some(fake_ip), Some(443), Some("tcp"));
        assert_eq!(dec4, RuleAction::Proxy);
    }

    #[test]
    fn geosite_cn_direct_does_not_hijack_foreign_domains() {
        let _guard = acquire_test_guard(); // 与其余测试串行, 免并发 set_custom_rules 踩全局 router_store
                                           // 复现 Play 更新慢根因: geosite:cn 数据误含 googleapis.com 等境外域名,
                                           // 若 cn→direct 直接生效会把 Google 服务直连到 DNS 污染的国内假 IP。
                                           // 规则: geosite:cn→direct (排前), geosite:google→proxy (排后)。
        set_custom_rules(&format!(
            r#"{{"default_action":"proxy","rules":[
                {{"id":"r1","name":"cn-direct","action":"direct","logic":"OR","conditions":[{{"type":"geosite","pattern":"cn"}}]}},
                {{"id":"r2","name":"google-proxy","action":"proxy","logic":"OR","conditions":[{{"type":"geosite","pattern":"google"}}]}}
            ]}}"#
        ));
        // 境外 Google 域名必须走 proxy (不被 cn 数据误劫持)
        assert_eq!(
            route_decision(Some("update.googleapis.com"), None, Some(53), Some("udp")),
            RuleAction::Proxy,
            "update.googleapis.com 必须走 proxy (geosite cn 误含境外域名时不得直连)"
        );
        assert_eq!(
            route_decision(Some("play.google.com"), None, Some(443), Some("tcp")),
            RuleAction::Proxy
        );
        // 真正国内域名仍应直连 (cn 数据对真实 CN 域名有效)
        assert_eq!(
            route_decision(Some("www.baidu.com"), None, Some(80), Some("tcp")),
            RuleAction::Direct,
            "baidu 仍应直连"
        );
        set_custom_rules(r#"{"rules":[],"default_action":"proxy"}"#);
    }

    #[test]
    fn test_is_cn_ip_accuracy_and_boundary_cases() {
        let _guard = acquire_test_guard(); // 恢复模块不变量: 每个测试都持 TEST_LOCK
                                           // 1. 经典国内公共 DNS 与真实国内 IP 必中 (包括旧版线性遍历曾漏判的 114.114.114.114)
        assert!(
            is_cn_ip("114.114.114.114".parse().unwrap()),
            "114.114.114.114 必须命中 CN IP"
        );
        assert!(
            is_cn_ip("223.5.5.5".parse().unwrap()),
            "223.5.5.5 必须命中 CN IP"
        );
        assert!(
            is_cn_ip("180.76.76.76".parse().unwrap()),
            "180.76.76.76 必须命中 CN IP"
        );
        assert!(
            is_cn_ip("110.242.74.102".parse().unwrap()),
            "Baidu IP 必须命中 CN IP"
        );

        // 2. 境外公共 IP 绝不命中
        assert!(
            !is_cn_ip("8.8.8.8".parse().unwrap()),
            "Google 8.8.8.8 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("1.1.1.1".parse().unwrap()),
            "Cloudflare 1.1.1.1 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("142.250.190.46".parse().unwrap()),
            "Google Web IP 绝不能误判为 CN"
        );

        // 3. Fake-IP (198.18.0.0/15) 必须在入口短路拦截为 false，防止代理流量倒灌
        assert!(!is_cn_ip("198.18.0.1".parse().unwrap()));
        assert!(!is_cn_ip("198.18.254.254".parse().unwrap()));
        assert!(!is_cn_ip("198.19.255.255".parse().unwrap()));

        // 4. 边界地址
        assert!(!is_cn_ip("0.0.0.0".parse().unwrap()));
        assert!(!is_cn_ip("255.255.255.255".parse().unwrap()));

        // 5. IPv6 中国运营商与科研网地址段
        assert!(
            is_cn_ip("2408:8000::1".parse().unwrap()),
            "联通 IPv6 必须命中 CN"
        );
        assert!(
            is_cn_ip("2409:8000::1".parse().unwrap()),
            "移动 IPv6 必须命中 CN"
        );
        assert!(
            is_cn_ip("240e:8000::1".parse().unwrap()),
            "电信 IPv6 必须命中 CN"
        );
        assert!(
            is_cn_ip("2400:3200::1".parse().unwrap()),
            "阿里 DNS IPv6 必须命中 CN"
        );
        assert!(
            is_cn_ip("2001:da8::1".parse().unwrap()),
            "教育网 CERNET2 必须命中 CN"
        );
        assert!(
            is_cn_ip("2001:250::1".parse().unwrap()),
            "科技网 CSTNET 必须命中 CN"
        );

        // 6. IPv6 境外公共 IP 与亚太非中国 IP 绝不命中 (防止 2400::/12 粗范围误伤)
        assert!(
            !is_cn_ip("2001:4860:4860::8888".parse().unwrap()),
            "Google DNS IPv6 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2606:4700:4700::1111".parse().unwrap()),
            "Cloudflare DNS IPv6 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2400:8500::1".parse().unwrap()),
            "日本 NTT 2400:8500 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2400:2e00::1".parse().unwrap()),
            "韩国 2400:2e00 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2400:1f00::1".parse().unwrap()),
            "日本 IIJ 2400:1f00 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2400:cb00::1".parse().unwrap()),
            "台湾 2400:cb00 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2400:7800::1".parse().unwrap()),
            "印度 2400:7800 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2401:1800::1".parse().unwrap()),
            "印尼 2401:1800 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2402:4e00::1".parse().unwrap()),
            "新加坡 2402:4e00 绝不能误判为 CN"
        );
        assert!(
            !is_cn_ip("2407:4000::1".parse().unwrap()),
            "日本 2407:4000 绝不能误判为 CN"
        );
    }

    #[test]
    fn test_private_ip_and_lan_router_domain() {
        let _guard = acquire_test_guard();
        // 清空所有规则，默认动作为 proxy
        set_custom_rules(r#"{"rules":[],"default_action":"proxy"}"#);

        // 1. IPv4 私有网段
        assert!(is_private_ip("192.168.1.1".parse().unwrap()));
        assert!(is_private_ip("192.168.0.254".parse().unwrap()));
        assert!(is_private_ip("10.0.0.1".parse().unwrap()));
        assert!(is_private_ip("10.254.254.254".parse().unwrap()));
        assert!(is_private_ip("172.16.0.1".parse().unwrap()));
        assert!(is_private_ip("172.31.255.255".parse().unwrap()));
        assert!(is_private_ip("127.0.0.1".parse().unwrap()));
        assert!(is_private_ip("169.254.1.1".parse().unwrap()));
        assert!(is_private_ip("100.64.0.1".parse().unwrap()));
        assert!(
            is_private_ip("224.0.0.251".parse().unwrap()),
            "mDNS 组播必须为 private"
        );
        assert!(
            is_private_ip("239.255.255.250".parse().unwrap()),
            "SSDP 组播必须为 private"
        );
        assert!(
            is_private_ip("255.255.255.255".parse().unwrap()),
            "广播必须为 private"
        );

        // 2. 公网 IP 绝不能为 private
        assert!(!is_private_ip("1.1.1.1".parse().unwrap()));
        assert!(!is_private_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_private_ip("223.5.5.5".parse().unwrap()));
        assert!(!is_private_ip("172.32.0.1".parse().unwrap()));

        // 3. Fake-IP (198.18.0.0/15) 必须在入口短路为 false
        assert!(!is_private_ip("198.18.0.1".parse().unwrap()));
        assert!(!is_private_ip("198.19.255.255".parse().unwrap()));

        // 4. IPv6 私有与本地地址
        assert!(is_private_ip("::1".parse().unwrap()));
        assert!(is_private_ip("fe80::1".parse().unwrap()));
        assert!(is_private_ip("fc00::1".parse().unwrap()));
        assert!(is_private_ip("ff02::fb".parse().unwrap())); // IPv6 mDNS
        assert!(!is_private_ip("2400:3200::1".parse().unwrap())); // AliDNS IPv6
        assert!(!is_private_ip("2001:4860:4860::8888".parse().unwrap())); // Google DNS IPv6

        // 5. 局域网与路由器域名
        assert!(is_lan_or_router_domain("router.asus.com"));
        assert!(is_lan_or_router_domain("tplogin.cn"));
        assert!(is_lan_or_router_domain("miwifi.com"));
        assert!(is_lan_or_router_domain("my-nas.local"));
        assert!(is_lan_or_router_domain("openwrt.lan"));
        assert!(is_lan_or_router_domain("printer.home.arpa"));
        assert!(!is_lan_or_router_domain("google.com"));
        assert!(!is_lan_or_router_domain("baidu.com"));

        // 6. route_decision 强制直连决策验证
        assert_eq!(
            route_decision(
                None,
                Some("192.168.1.1".parse().unwrap()),
                Some(80),
                Some("tcp")
            ),
            RuleAction::Direct,
            "局域网 IP 必须返回 Direct"
        );
        assert_eq!(
            route_decision(Some("router.asus.com"), None, Some(80), Some("tcp")),
            RuleAction::Direct,
            "路由器域名必须返回 Direct"
        );
        assert_eq!(
            route_decision(
                None,
                Some("224.0.0.251".parse().unwrap()),
                Some(5353),
                Some("udp")
            ),
            RuleAction::Direct,
            "mDNS 组播必须返回 Direct"
        );

        // 7. GeoIP / GeoSite 特殊标签识别
        assert_eq!(
            route_decision(Some("my-server.local"), None, Some(80), Some("tcp")),
            RuleAction::Direct
        );
    }

    #[test]
    fn test_outbound_modes_switching_matrix() {
        let _guard = acquire_test_guard();
        // 初始化干净路由表 (默认 proxy 动作)
        set_custom_rules(r#"{"rules":[],"default_action":"proxy"}"#);

        // ── 测试 1: 规则模式 (Mode 0) ──
        set_outbound_mode(0);
        assert_eq!(get_outbound_mode(), 0);

        // 1.1 局域网 IP / 路由器域名 -> DIRECT
        let (action, _, rule) =
            route_decision_sourced(Some("router.asus.com"), None, Some(80), Some("tcp"));
        assert_eq!(action, RuleAction::Direct);
        assert!(rule.contains("Router"));

        let (action, _, rule) = route_decision_sourced(
            None,
            Some("192.168.1.1".parse().unwrap()),
            Some(80),
            Some("tcp"),
        );
        assert_eq!(action, RuleAction::Direct);
        assert!(rule.contains("Private IP"));

        // 1.2 境外域名 / 境外 IP -> PROXY (默认回退)
        let (action, _, _) =
            route_decision_sourced(Some("www.google.com"), None, Some(443), Some("tcp"));
        assert_eq!(action, RuleAction::Proxy);

        let (action, _, _) = route_decision_sourced(
            None,
            Some("8.8.8.8".parse().unwrap()),
            Some(53),
            Some("udp"),
        );
        assert_eq!(action, RuleAction::Proxy);

        // 1.3 国内域名 / 国内 IP -> DIRECT (内置兜底)
        let (action, _, rule) =
            route_decision_sourced(Some("www.bilibili.com"), None, Some(443), Some("tcp"));
        assert_eq!(action, RuleAction::Direct);
        assert!(rule.contains("CN Domain"));

        let (action, _, rule) = route_decision_sourced(
            None,
            Some("114.114.114.114".parse().unwrap()),
            Some(53),
            Some("udp"),
        );
        assert_eq!(action, RuleAction::Direct);
        assert!(rule.contains("CN IP"));

        // ── 测试 2: 全局代理模式 (Mode 1) ──
        set_outbound_mode(1);
        assert_eq!(get_outbound_mode(), 1);

        // 2.1 局域网保护依然有效 -> DIRECT
        let (action, _, _) =
            route_decision_sourced(Some("tplogin.cn"), None, Some(80), Some("tcp"));
        assert_eq!(
            action,
            RuleAction::Direct,
            "全局代理下局域网路由器管理域名必须直连保护"
        );

        let (action, _, _) = route_decision_sourced(
            None,
            Some("10.0.0.1".parse().unwrap()),
            Some(80),
            Some("tcp"),
        );
        assert_eq!(
            action,
            RuleAction::Direct,
            "全局代理下局域网私有 IP 必须直连保护"
        );

        // 2.2 境外域名与国内域名全部无差别走代理 -> PROXY
        let (action, _, rule) =
            route_decision_sourced(Some("www.google.com"), None, Some(443), Some("tcp"));
        assert_eq!(action, RuleAction::Proxy);
        assert!(rule.contains("Global Proxy Override"));

        let (action, _, rule) =
            route_decision_sourced(Some("www.bilibili.com"), None, Some(443), Some("tcp"));
        assert_eq!(action, RuleAction::Proxy);
        assert!(rule.contains("Global Proxy Override"));

        let (action, _, rule) = route_decision_sourced(
            None,
            Some("114.114.114.114".parse().unwrap()),
            Some(53),
            Some("udp"),
        );
        assert_eq!(action, RuleAction::Proxy);
        assert!(rule.contains("Global Proxy Override"));

        // ── 测试 3: 全局直连模式 (Mode 2) ──
        set_outbound_mode(2);
        assert_eq!(get_outbound_mode(), 2);

        // 3.1 局域网 -> DIRECT
        let (action, _, _) = route_decision_sourced(
            None,
            Some("192.168.1.1".parse().unwrap()),
            Some(80),
            Some("tcp"),
        );
        assert_eq!(action, RuleAction::Direct);

        // 3.2 境外域名与国内域名全部走直连 -> DIRECT
        let (action, _, rule) =
            route_decision_sourced(Some("www.google.com"), None, Some(443), Some("tcp"));
        assert_eq!(action, RuleAction::Direct);
        assert!(rule.contains("Global Direct Override"));

        let (action, _, rule) =
            route_decision_sourced(Some("www.bilibili.com"), None, Some(443), Some("tcp"));
        assert_eq!(action, RuleAction::Direct);
        assert!(rule.contains("Global Direct Override"));

        let (action, _, rule) = route_decision_sourced(
            None,
            Some("8.8.8.8".parse().unwrap()),
            Some(53),
            Some("udp"),
        );
        assert_eq!(action, RuleAction::Direct);
        assert!(rule.contains("Global Direct Override"));

        // 复原回默认模式
        set_outbound_mode(0);
    }

    #[test]
    fn test_known_non_cn_domains_never_routed_to_direct_by_cn_rule() {
        let _guard = acquire_test_guard();
        set_custom_rules(r#"{"rules":[],"default_action":"proxy"}"#);
        set_outbound_mode(0);

        let non_cn_test_domains = [
            "update.googleapis.com",
            "play.googleapis.com",
            "youtubei.googleapis.com",
            "rr1---sn-xxx.googlevideo.com",
            "i.ytimg.com",
            "yt3.ggpht.com",
            "api.twitter.com",
            "t.co",
            "api.telegram.org",
            "api.spotify.com",
            "api.tiktokv.com",
            "api.openai.com",
            "api.anthropic.com",
            "claude.ai",
        ];

        for &dom in &non_cn_test_domains {
            assert!(
                is_known_non_cn_domain(dom),
                "{dom} 必须被识别为已知境外主流域名"
            );
            assert!(
                !is_cn_domain(dom),
                "{dom} 绝不能被 is_cn_domain 误判为国内域名"
            );
            assert!(
                !is_cn_domain_strict(dom),
                "{dom} 绝不能被 is_cn_domain_strict 误判为国内域名"
            );
            let (action, _, _) = route_decision_sourced(Some(dom), None, Some(443), Some("tcp"));
            assert_eq!(
                action,
                RuleAction::Proxy,
                "{dom} 在规则模式下必须命中 PROXY"
            );
        }
    }

    #[test]
    fn test_dual_verification_routing_scheme_d() {
        let _guard = acquire_test_guard();
        // 设置规则: geosite:cn -> direct, 默认 proxy
        set_custom_rules(
            r#"{
            "rules": [
                {
                    "id": "cn_direct",
                    "name": "国内直连",
                    "enabled": true,
                    "logic": "OR",
                    "conditions": [
                        { "type": "geosite", "value": "cn" }
                    ],
                    "action": "direct"
                }
            ],
            "default_action": "proxy"
        }"#,
        );
        set_outbound_mode(0);

        // 1. 国内顶级 .com 域名: 经 is_cn_domain / geosite:cn 判定，必须走 DIRECT (不要求 .cn 后缀)
        assert!(
            is_cn_domain("bilibili.com") || is_cn_domain("qq.com") || is_cn_domain("baidu.com")
        );
        let (action_bili, _, _) =
            route_decision_sourced(Some("api.bilibili.com"), None, Some(443), Some("tcp"));
        assert_eq!(action_bili, RuleAction::Direct);

        // 2. 境外 Google / YouTube / Telegram: 即使在 geosite:cn 规则存在的情况下，依然被 NON_CN_ROOTS 防污染守卫拦截，走 PROXY
        let (action_google, _, _) =
            route_decision_sourced(Some("play.googleapis.com"), None, Some(443), Some("tcp"));
        assert_eq!(action_google, RuleAction::Proxy);

        let (action_yt, _, _) = route_decision_sourced(
            Some("rr1---sn-xxx.googlevideo.com"),
            None,
            Some(443),
            Some("tcp"),
        );
        assert_eq!(action_yt, RuleAction::Proxy);

        let (action_cf, _, _) =
            route_decision_sourced(Some("dash.cloudflare.com"), None, Some(443), Some("tcp"));
        assert_eq!(action_cf, RuleAction::Proxy);
    }

    #[test]
    fn test_dynamic_domain_learning_and_zero_ip_poisoning() {
        let _guard = acquire_test_guard();
        crate::tun::dns::clear_direct_cache();
        set_custom_rules(r#"{"rules": [], "default_action": "proxy"}"#);
        set_outbound_mode(0);

        let unlisted_cn_dom = "dynamic-cdn-test-999.xyz";
        let unlisted_foreign_dom = "obscure-foreign-site-888.org";

        // 1. 初始状态: 未在缓存中的未知域名默认走 Proxy
        let (act_before, _, _) =
            route_decision_sourced(Some(unlisted_cn_dom), None, Some(443), Some("tcp"));
        assert_eq!(act_before, RuleAction::Proxy);

        // 2. 模拟 DNS 异步自学习成功: 写入国内真实 IP 并标记为 is_direct = true
        let cn_ip = std::net::Ipv4Addr::new(220, 181, 38, 148);
        assert!(is_cn_ip(std::net::IpAddr::V4(cn_ip)));
        crate::tun::dns::insert_direct_cache(unlisted_cn_dom.to_string(), cn_ip, true);

        // 学习生效: 再次裁决，立即升格为 Direct
        let (act_after, _, reason) =
            route_decision_sourced(Some(unlisted_cn_dom), None, Some(443), Some("tcp"));
        assert_eq!(act_after, RuleAction::Direct);
        assert_eq!(reason, "Dynamic CN Domain (Learned)");

        // 3. 模拟负向自学习 (境外长尾域名或 GFW 投毒地址): 标记为 is_direct = false
        let foreign_ip = std::net::Ipv4Addr::new(8, 8, 8, 8);
        crate::tun::dns::insert_direct_cache(unlisted_foreign_dom.to_string(), foreign_ip, false);

        let (act_foreign, _, reason_foreign) =
            route_decision_sourced(Some(unlisted_foreign_dom), None, Some(443), Some("tcp"));
        assert_eq!(act_foreign, RuleAction::Proxy);
        assert_eq!(reason_foreign, "Default Proxy");

        // 4. 验证强证据优先: 即使域名动态学习为负向 (Some(false))，若实际目标 IP 是中国大陆公网 IP (强证据)，依然放行直连
        let real_cn_target = std::net::IpAddr::V4(std::net::Ipv4Addr::new(223, 5, 5, 5));
        let (act_override, _, reason_override) = route_decision_sourced(
            Some(unlisted_foreign_dom),
            Some(real_cn_target),
            Some(443),
            Some("tcp"),
        );
        assert_eq!(act_override, RuleAction::Direct);
        assert_eq!(reason_override, "CN IP (Direct)");

        // 5. 裸境外 Anycast IP (如 104.16.1.1 Cloudflare): 绝不直连，走 Proxy (零 IP 毒化)
        let cf_ip = std::net::IpAddr::V4(std::net::Ipv4Addr::new(104, 16, 1, 1));
        let (act_ip, _, _) = route_decision_sourced(None, Some(cf_ip), Some(443), Some("tcp"));
        assert_eq!(
            act_ip,
            RuleAction::Proxy,
            "境外 Anycast IP 绝不被误判为直连"
        );
    }

    #[test]
    fn test_default_router_ip_substring_immunity() {
        let _guard = acquire_test_guard(); // 恢复模块不变量: 每个测试都持 TEST_LOCK
                                           // 1. 精确匹配与子域名匹配应正常返回对应路由器 IP
        assert_eq!(
            default_router_ip_for_domain("tplogin.cn"),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 1)))
        );
        assert_eq!(
            default_router_ip_for_domain("admin.tplogin.cn"),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 1)))
        );
        assert_eq!(
            default_router_ip_for_domain("miwifi.com"),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 31, 1)))
        );
        assert_eq!(
            default_router_ip_for_domain("wifi.miwifi.com"),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 31, 1)))
        );

        // 2. 恶意攻击者构造的前缀子串域名，绝不可被误判劫持 (杜绝 contains 漏洞)
        assert_eq!(
            default_router_ip_for_domain("tplogin.cn.attacker.com"),
            None
        );
        assert_eq!(
            default_router_ip_for_domain("miwifi.com.attacker.com"),
            None
        );
        assert_eq!(default_router_ip_for_domain("shanleike.cc"), None);
        assert_eq!(
            default_router_ip_for_domain("www.releike.cc.example.com"),
            None
        );
        assert_eq!(default_router_ip_for_domain("notmiwifi.com"), None);

        // 3. 同时验证 is_lan_or_router_domain 前置守卫同样免疫
        assert!(!is_lan_or_router_domain("tplogin.cn.attacker.com"));
        assert!(!is_lan_or_router_domain("shanleike.cc"));
        assert!(is_lan_or_router_domain("tplogin.cn"));
        assert!(is_lan_or_router_domain("admin.tplogin.cn"));
    }

    #[test]
    fn test_route_decision_sourced_variants() {
        let _guard = acquire_test_guard();
        set_outbound_mode(0);
        assert!(set_custom_rules(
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

        // 1. 命中复合规则 (Rule)
        let (action, source, rule_name) =
            route_decision_sourced(Some("api.mycorp.example"), None, Some(8080), Some("tcp"));
        assert_eq!(action, RuleAction::Direct);
        assert_eq!(source, DecisionSource::Rule);
        assert_eq!(rule_name, "Rule: Corp App");

        // 端口不匹配未命中规则，回退 Default
        let (action_def, source_def, _) =
            route_decision_sourced(Some("api.mycorp.example"), None, Some(80), Some("tcp"));
        assert_eq!(action_def, RuleAction::Proxy);
        assert_eq!(source_def, DecisionSource::Default);

        // 2. 局域网主机 / 路由器域名 (Lan)
        let (action_lan, source_lan, _) =
            route_decision_sourced(Some("tplogin.cn"), None, Some(80), Some("tcp"));
        assert_eq!(action_lan, RuleAction::Direct);
        assert_eq!(source_lan, DecisionSource::Lan);

        // 3. 全局模式覆盖 (GlobalMode)
        set_outbound_mode(1);
        let (action_mode, source_mode, _) =
            route_decision_sourced(Some("bilibili.com"), None, Some(443), Some("tcp"));
        assert_eq!(action_mode, RuleAction::Proxy);
        assert_eq!(source_mode, DecisionSource::GlobalMode);
    }

    /// [CORE-02] 非法 IPv4/IPv6 CIDR 前缀必须被 parse_condition_kind 拒绝 (返回 None),
    /// 不得被 unwrap_or(32) 掩盖或截断放大成 /1 匹配全网。
    #[test]
    fn test_cidr_strict_parsing_rejects_invalid_prefix() {
        // 非法 IPv4 前缀
        assert!(parse_condition_kind("cidr", "203.0.113.0/33").is_none());
        assert!(parse_condition_kind("cidr", "203.0.113.0/255").is_none());
        assert!(parse_condition_kind("cidr", "203.0.113.0/abc").is_none());
        assert!(parse_condition_kind("cidr", "203.0.113.0/").is_none());
        // 非法 IP
        assert!(parse_condition_kind("cidr", "203.0.113.999/24").is_none());
        assert!(parse_condition_kind("cidr", "example.com/24").is_none());
        // 非法 IPv6 前缀
        assert!(parse_condition_kind("ip_cidr", "2001:db8::/129").is_none());
        assert!(parse_condition_kind("ip_cidr", "2001:db8::/256").is_none());
        assert!(parse_condition_kind("ip_cidr", "2001:db8::/abc").is_none());
        // 合法边界: /32 与 /128 及单 IP 缺省前缀
        assert!(parse_condition_kind("cidr", "203.0.113.0/32").is_some());
        assert!(parse_condition_kind("cidr", "203.0.113.7").is_some());
        assert!(parse_condition_kind("cidr", "2001:db8::/128").is_some());
        assert!(parse_condition_kind("cidr", "2001:db8::").is_some());

        // 端到端: 非法 CIDR 条件被 strip_and_inject_rules 过滤, 规则不生效 (绝不放大为 /1)
        let _guard = acquire_test_guard();
        assert!(set_custom_rules(
            r#"{"rules":[{"id":"r_bad","name":"Bad CIDR","enabled":true,"logic":"OR","conditions":[{"type":"cidr","pattern":"203.0.113.0/33"}],"action":"block"}],"default_action":"proxy"}"#
        ));
        let dec = route_decision(
            None,
            Some("203.0.113.5".parse().unwrap()),
            Some(443),
            Some("tcp"),
        );
        assert_eq!(
            dec,
            RuleAction::Proxy,
            "非法 CIDR 规则必须被过滤, 203.0.113.5 不得被放大成 /1 拦截"
        );
    }

    /// [CORE-02] IPv6 CIDR 规则正常匹配 2001:db8::/32, 且不误伤 /32 之外的地址;
    /// IPv4-mapped IPv6 归一匹配 V4 CIDR。
    #[test]
    fn test_ipv6_cidr_rule_matching() {
        let _guard = acquire_test_guard();
        assert!(set_custom_rules(
            r#"{"rules":[{"id":"r_v6","name":"IPv6 Doc Block","enabled":true,"logic":"OR","conditions":[{"type":"cidr","pattern":"2001:db8::/32"}],"action":"block"}],"default_action":"proxy"}"#
        ));
        let inside: IpAddr = "2001:db8::1".parse().unwrap();
        // 注意: 2001:db8:1::1 的前 32 位仍为 2001:0db8, 实际仍在 /32 内 (必须命中);
        // 任务书原例「不误伤 2001:db8:1::1」在技术上不成立 (该地址在 /32 内),
        // 真正的段外地址用 fc00::1 (RFC 4193 ULA, 门禁保留段) 直接验证条件匹配。
        let in_third_seg: IpAddr = "2001:db8:1::1".parse().unwrap();
        assert_eq!(
            route_decision(None, Some(inside), Some(443), Some("tcp")),
            RuleAction::Block,
            "2001:db8::1 必须命中 2001:db8::/32"
        );
        assert_eq!(
            route_decision(None, Some(in_third_seg), Some(443), Some("tcp")),
            RuleAction::Block,
            "2001:db8:1::1 前 32 位仍为 2001:0db8, 属于 /32 内, 必须命中"
        );

        // 段外地址不得误伤: fc00::1 为 ULA, 经 route_decision 会被 LAN 短路拦截,
        // 故直接验证 CIDR 条件匹配本身。
        let cond_v6 = parse_condition_kind("cidr", "2001:db8::/32").unwrap();
        assert!(cond_v6.matches(None, Some(inside), None, None));
        assert!(
            !cond_v6.matches(None, Some("fc00::1".parse().unwrap()), None, None),
            "fc00::1 在 2001:db8::/32 之外, 不得误伤"
        );

        // IPv4-mapped IPv6 (::ffff:203.0.113.7) 归一匹配 V4 CIDR
        let cond = parse_condition_kind("cidr", "203.0.113.0/24").unwrap();
        let mapped: IpAddr = "::ffff:203.0.113.7".parse().unwrap();
        assert!(cond.matches(None, Some(mapped), None, None));
        let mapped_out: IpAddr = "::ffff:192.0.2.7".parse().unwrap();
        assert!(!cond.matches(None, Some(mapped_out), None, None));
    }

    /// [CORE-07] default_action=direct 下 Fake-IP 必须命中 sys_fake_ip_guard 强制 Proxy,
    /// 使 Fake-IP 保护在默认直连模式下真正生效, 不得泄露为 Direct。
    #[test]
    fn test_fake_ip_guard_effective_under_default_direct() {
        let _guard = acquire_test_guard();
        assert!(set_custom_rules(
            r#"{"rules":[],"default_action":"direct"}"#
        ));
        let fake_ip: IpAddr = "198.18.0.10".parse().unwrap();
        let (action, source, rule) =
            route_decision_sourced(Some("example.com"), Some(fake_ip), Some(443), Some("tcp"));
        assert_eq!(
            action,
            RuleAction::Proxy,
            "default direct 下 Fake-IP 必须被 sys_fake_ip_guard 拉回 Proxy"
        );
        assert_eq!(source, DecisionSource::Rule);
        // 决策理由格式为 "Rule: {规则名}", 命中规则名即 sys_fake_ip_guard 的展示名
        assert!(
            rule.contains("Fake-IP"),
            "命中规则应为 sys_fake_ip_guard: {rule}"
        );
    }

    /// [CORE-13] 非法 JSON 必须被 set_custom_rules 拒绝 (返回 false) 且保留既有规则,
    /// 不得回退成空规则覆盖已生效配置。
    #[test]
    fn test_set_custom_rules_invalid_json_preserves_existing() {
        let _guard = acquire_test_guard();
        assert!(set_custom_rules(
            r#"{"rules":[{"id":"r_keep","name":"Keep Example","enabled":true,"logic":"OR","conditions":[{"type":"domain_suffix","pattern":"example.com"}],"action":"block"}],"default_action":"proxy"}"#
        ));

        // 非法输入: 截断 JSON / 空串 / 非 Object 根
        assert!(!set_custom_rules("{bad json"));
        assert!(!set_custom_rules(""));
        assert!(!set_custom_rules("[1,2,3]"));
        assert!(!set_custom_rules("\"just a string\""));

        // 既有规则必须原样保留
        let dec = route_decision(Some("www.example.com"), None, Some(443), Some("tcp"));
        assert_eq!(
            dec,
            RuleAction::Block,
            "非法 JSON 被拒后, 此前已加载的规则必须保留"
        );
    }

    /// 全局直连模式 (mode 2) 回归防线: `should_resolve_upstream` 必须把
    /// mode 2 判定提前到 `is_known_non_cn_domain` 之前, 否则已知境外域名
    /// (google.com 等) 在直连模式下被禁止上游解析, 数据面只能静默回退代理。
    #[test]
    fn test_should_resolve_upstream_mode_matrix() {
        let _guard = acquire_test_guard();
        set_custom_rules(r#"{"rules":[],"default_action":"proxy"}"#);

        // ── Mode 0 (Rule): 防泄露逻辑完全不变 ──
        set_outbound_mode(0);
        // 已知境外域名: 严禁向国内上游 DNS 查询 (防 GFW 投毒 + 防泄露)
        assert!(
            !should_resolve_upstream("google.com"),
            "Rule 模式下已知境外域名绝不可触发上游解析"
        );
        assert!(!should_resolve_upstream("www.youtube.com"));
        // 国内域名与国别 TLD: 放行
        assert!(should_resolve_upstream("bilibili.com"));
        assert!(should_resolve_upstream("test.cn"));
        // 局域网/路由器域名: 任何模式下绝不发往公网 DNS
        assert!(!should_resolve_upstream("tplogin.cn"));
        assert!(!should_resolve_upstream("nas.local"));

        // ── Mode 1 (GlobalProxy): 全局静默, 禁止向国内 DNS 查询 (N2) ──
        set_outbound_mode(1);
        assert!(
            !should_resolve_upstream("google.com"),
            "全局代理模式不得向国内 DNS 查询境外域名"
        );
        assert!(
            !should_resolve_upstream("bilibili.com"),
            "全局代理模式不得向国内 DNS 查询国内域名"
        );
        // 局域网守卫依然最高优先
        assert!(!should_resolve_upstream("tplogin.cn"));
        assert!(!should_resolve_upstream("nas.local"));

        // ── Mode 2 (GlobalDirect): 除局域网域名外全部放行 ──
        set_outbound_mode(2);
        assert!(
            should_resolve_upstream("google.com"),
            "全局直连模式下已知境外域名必须允许上游解析 (否则直连静默回退代理)"
        );
        assert!(should_resolve_upstream("www.youtube.com"));
        assert!(should_resolve_upstream("bilibili.com"));
        assert!(should_resolve_upstream("test.cn"));
        // 局域网/路由器域名: 全局直连模式下同样绝不发往公网 DNS
        assert!(
            !should_resolve_upstream("tplogin.cn"),
            "路由器管理域名在全局直连模式下也必须走本地网关, 禁止公网解析"
        );
        assert!(!should_resolve_upstream("nas.local"));

        // 复原回默认模式
        set_outbound_mode(0);
    }

    /// 策略指定出口节点 + 地区优选组解析、向后兼容与成员合并去重测试。
    #[test]
    fn test_target_node_and_node_groups_routing() {
        let _guard = acquire_test_guard();
        set_outbound_mode(0);

        // 1. 向后兼容: 无 target_node / node_groups 的旧 JSON 照常解析
        assert!(set_custom_rules(
            r#"{"default_action":"proxy","rules":[{"id":"r_legacy","name":"Legacy","enabled":true,"action":"proxy","logic":"OR","conditions":[{"type":"domain_suffix","pattern":"legacy.example"}]}]}"#
        ));
        let (act, _, _, tgt) =
            route_decision_full(Some("a.legacy.example"), None, Some(443), Some("tcp"));
        assert_eq!(act, RuleAction::Proxy);
        assert_eq!(tgt, None);
        assert!(get_node_group("不存在").is_none());

        // 2. 新格式: target_node + node_groups (含非法正则容错)
        assert!(set_custom_rules(
            r#"{
                "default_action":"proxy",
                "rules":[
                    {"id":"r_ai","name":"AI","enabled":true,"action":"proxy","target_node":"group:美国优选","logic":"OR","conditions":[{"type":"domain_suffix","pattern":"ai.example"}]},
                    {"id":"r_media","name":"Media","enabled":true,"action":"proxy","target_node":"JP-Tokyo","logic":"OR","conditions":[{"type":"domain_suffix","pattern":"media.example"}]},
                    {"id":"r_dir","name":"DirectIgnored","enabled":true,"action":"direct","target_node":"ShouldBeIgnored","logic":"OR","conditions":[{"type":"domain_suffix","pattern":"dir.example"}]}
                ],
                "node_groups":[
                    {"name":"美国优选","mode":"urltest","nodes":["US-Manual"],"filter":"(?i)us|美国","tolerance_ms":80},
                    {"name":"坏正则组","mode":"fallback","nodes":["JP-Tokyo"],"filter":"[invalid","tolerance_ms":0}
                ]
            }"#
        ));

        // Rule 模式返回 target_node (Direct 规则忽略 target_node)
        let (act_ai, src_ai, _, tgt_ai) =
            route_decision_full(Some("chat.ai.example"), None, Some(443), Some("tcp"));
        assert_eq!(act_ai, RuleAction::Proxy);
        assert_eq!(src_ai, DecisionSource::Rule);
        assert_eq!(tgt_ai.as_deref(), Some("group:美国优选"));

        let (_, _, _, tgt_media) =
            route_decision_full(Some("vid.media.example"), None, Some(443), Some("tcp"));
        assert_eq!(tgt_media.as_deref(), Some("JP-Tokyo"));

        let (act_dir, _, _, tgt_dir) =
            route_decision_full(Some("x.dir.example"), None, Some(443), Some("tcp"));
        assert_eq!(act_dir, RuleAction::Direct);
        assert_eq!(tgt_dir, None, "非 Proxy 动作必须忽略 target_node");

        // GlobalProxy / GlobalDirect 模式均不返回单条规则的 target_node
        set_outbound_mode(1);
        let (act_gp, _, _, tgt_gp) =
            route_decision_full(Some("chat.ai.example"), None, Some(443), Some("tcp"));
        assert_eq!(act_gp, RuleAction::Proxy);
        assert_eq!(tgt_gp, None);
        set_outbound_mode(2);
        let (act_gd, _, _, tgt_gd) =
            route_decision_full(Some("chat.ai.example"), None, Some(443), Some("tcp"));
        assert_eq!(act_gd, RuleAction::Direct);
        assert_eq!(tgt_gd, None);
        set_outbound_mode(0);

        // 3. 分组成员解析: 显式 nodes + 正则 filter 合并去重保序 + 非法正则容错
        let all_nodes = vec![
            crate::failover::NodeEntry {
                uri: "mirage://p@203.0.113.1:443?sni=example.com".to_string(),
                name: "JP-Tokyo".to_string(),
            },
            crate::failover::NodeEntry {
                uri: "mirage://p@203.0.113.2:443?sni=example.com".to_string(),
                name: "US-Manual".to_string(),
            },
            crate::failover::NodeEntry {
                uri: "mirage://p@203.0.113.3:443?sni=example.com".to_string(),
                name: "美国-西海岸".to_string(),
            },
            crate::failover::NodeEntry {
                uri: "mirage://p@203.0.113.4:443?sni=example.com".to_string(),
                name: "us-east".to_string(),
            },
        ];
        let us_group = get_node_group("美国优选").expect("美国优选组存在");
        assert_eq!(us_group.mode, GroupMode::Urltest);
        assert_eq!(us_group.tolerance_ms, 80);
        let members = resolve_group_members(&us_group, &all_nodes);
        let names: Vec<&str> = members.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["US-Manual", "美国-西海岸", "us-east"]);

        let bad_re_group = get_node_group("坏正则组").expect("坏正则组存在");
        assert_eq!(bad_re_group.mode, GroupMode::Fallback);
        assert_eq!(bad_re_group.tolerance_ms, 50, "0 容差应回落默认 50ms");
        assert!(bad_re_group.filter.is_none(), "非法正则应安全忽略");
        let members2 = resolve_group_members(&bad_re_group, &all_nodes);
        assert_eq!(members2.len(), 1);
        assert_eq!(members2[0].name, "JP-Tokyo");
    }
}
