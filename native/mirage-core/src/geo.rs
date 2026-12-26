//! Geo 数据文件解析与规则集匹配器 (geosite.dat / geoip.dat)。
//!
//! 零外部依赖解析标准 v2ray-rules-dat / Loyalsoldier / v2fly 格式的 protobuf 数据集。

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, OnceLock, RwLock};
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub enum SiteDomain {
    Keyword(String),
    Regex(String, Option<regex::Regex>),
    Suffix(String),
    Exact(String),
}

impl SiteDomain {
    pub fn matches(&self, domain: &str) -> bool {
        let d = domain.trim_end_matches('.').to_ascii_lowercase();
        match self {
            SiteDomain::Exact(v) => d == *v,
            SiteDomain::Suffix(v) => d == *v || d.ends_with(&format!(".{v}")),
            SiteDomain::Keyword(v) => d.contains(v),
            SiteDomain::Regex(_, Some(re)) => re.is_match(&d),
            SiteDomain::Regex(raw, None) => d.contains(raw),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Ipv4Cidr {
    pub net: u32,
    pub mask: u32,
    pub prefix: u8,
}

impl Ipv4Cidr {
    pub fn new(ip: Ipv4Addr, prefix: u8) -> Self {
        // [CORE-02] 越界前缀钳制到 32: 防止 `32 - prefix` 在 debug 下溢出 panic、
        // release 下回绕成 128.0.0.0/1 全网匹配。
        let prefix = prefix.min(32);
        let net = u32::from(ip);
        let mask = if prefix == 0 {
            0
        } else {
            !0u32 << (32 - prefix)
        };
        Self {
            net: net & mask,
            mask,
            prefix,
        }
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        (u32::from(ip) & self.mask) == self.net
    }
}

#[derive(Debug, Clone)]
pub struct Ipv6Cidr {
    pub net: u128,
    pub mask: u128,
    pub prefix: u8,
}

impl Ipv6Cidr {
    pub fn new(ip: std::net::Ipv6Addr, prefix: u8) -> Self {
        // [CORE-02] 同 Ipv4Cidr: 越界前缀钳制到 128, 防止移位溢出。
        let prefix = prefix.min(128);
        let net = u128::from(ip);
        let mask = if prefix == 0 {
            0
        } else {
            !0u128 << (128 - prefix)
        };
        Self {
            net: net & mask,
            mask,
            prefix,
        }
    }

    pub fn contains(&self, ip: std::net::Ipv6Addr) -> bool {
        (u128::from(ip) & self.mask) == self.net
    }
}

#[derive(Debug, Clone)]
pub enum IpCidr {
    V4(Ipv4Cidr),
    V6(Ipv6Cidr),
}

/// GeoIP IPv4 匹配器: CIDR 列表 → 排序合并后的闭区间 + 二分查找 (O(log N), 取代逐 CIDR 线性扫描)。
#[derive(Debug, Clone, Default)]
pub struct GeoIpV4Matcher {
    pub count: usize,
    pub ranges: Vec<(u32, u32)>,
}

impl GeoIpV4Matcher {
    /// CIDR 列表 → 闭区间排序后合并重叠/相邻区间 (相邻判定: next_start <= cur_end + 1)。
    pub fn from_cidrs(cidrs: Vec<Ipv4Cidr>) -> Self {
        let count = cidrs.len();
        let mut ranges: Vec<(u32, u32)> = cidrs
            .into_iter()
            .map(|c| {
                if c.prefix == 0 {
                    (0, u32::MAX)
                } else {
                    (c.net, c.net | !c.mask)
                }
            })
            .collect();
        ranges.sort();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            match merged.last_mut() {
                Some(cur) if start <= cur.1.saturating_add(1) => {
                    cur.1 = cur.1.max(end);
                }
                _ => merged.push((start, end)),
            }
        }
        merged.shrink_to_fit();
        Self {
            count,
            ranges: merged,
        }
    }

    /// 二分查找: 最后一个 start <= ip 的区间是否覆盖 ip。
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let ip_u = u32::from(ip);
        let idx = self.ranges.partition_point(|&(start, _)| start <= ip_u);
        idx > 0 && ip_u <= self.ranges[idx - 1].1
    }
}

/// GeoIP IPv6 匹配器: 同 [`GeoIpV4Matcher`], u128 区间版。
#[derive(Debug, Clone, Default)]
pub struct GeoIpV6Matcher {
    pub count: usize,
    pub ranges: Vec<(u128, u128)>,
}

impl GeoIpV6Matcher {
    pub fn from_cidrs(cidrs: Vec<Ipv6Cidr>) -> Self {
        let count = cidrs.len();
        let mut ranges: Vec<(u128, u128)> = cidrs
            .into_iter()
            .map(|c| {
                if c.prefix == 0 {
                    (0, u128::MAX)
                } else {
                    (c.net, c.net | !c.mask)
                }
            })
            .collect();
        ranges.sort();
        let mut merged: Vec<(u128, u128)> = Vec::with_capacity(ranges.len());
        for (start, end) in ranges {
            match merged.last_mut() {
                Some(cur) if start <= cur.1.saturating_add(1) => {
                    cur.1 = cur.1.max(end);
                }
                _ => merged.push((start, end)),
            }
        }
        merged.shrink_to_fit();
        Self {
            count,
            ranges: merged,
        }
    }

    pub fn contains(&self, ip: std::net::Ipv6Addr) -> bool {
        let ip_u = u128::from(ip);
        let idx = self.ranges.partition_point(|&(start, _)| start <= ip_u);
        idx > 0 && ip_u <= self.ranges[idx - 1].1
    }
}

/// GeoSite 快速哈希索引匹配器 (将 O(N) 线性搜索优化为 O(1) 哈希查询)
#[derive(Debug, Clone, Default)]
pub struct GeoSiteMatcher {
    pub count: usize,
    pub exact_set: std::collections::HashSet<String>,
    pub suffix_set: std::collections::HashSet<String>,
    pub other_rules: Vec<SiteDomain>,
}

impl GeoSiteMatcher {
    pub fn new(domains: Vec<SiteDomain>) -> Self {
        let count = domains.len();
        // 按 Exact/Suffix 各自真实条目数预分配 (0 条时不预分配),
        // 消除旧实现两个集合同时按 domains.len() 预留的双倍容量浪费。
        let exact_n = domains
            .iter()
            .filter(|d| matches!(d, SiteDomain::Exact(_)))
            .count();
        let suffix_n = domains
            .iter()
            .filter(|d| matches!(d, SiteDomain::Suffix(_)))
            .count();
        let mut exact_set = if exact_n > 0 {
            std::collections::HashSet::with_capacity(exact_n)
        } else {
            std::collections::HashSet::new()
        };
        let mut suffix_set = if suffix_n > 0 {
            std::collections::HashSet::with_capacity(suffix_n)
        } else {
            std::collections::HashSet::new()
        };
        let mut other_rules = Vec::new();

        for d in domains {
            match d {
                SiteDomain::Exact(v) => {
                    exact_set.insert(v.trim_end_matches('.').to_ascii_lowercase());
                }
                SiteDomain::Suffix(v) => {
                    suffix_set.insert(v.trim_end_matches('.').to_ascii_lowercase());
                }
                other => other_rules.push(other),
            }
        }
        exact_set.shrink_to_fit();
        suffix_set.shrink_to_fit();
        other_rules.shrink_to_fit();
        Self {
            count,
            exact_set,
            suffix_set,
            other_rules,
        }
    }

    pub fn matches(&self, domain: &str) -> bool {
        let d = domain.trim_end_matches('.').to_ascii_lowercase();
        if self.exact_set.contains(&d) {
            return true;
        }
        if self.suffix_set.contains(&d) {
            return true;
        }
        // 快速遍历子域后缀 (例如 "sub.example.com" 遍历 "example.com" 和 "com")
        let mut remaining = d.as_str();
        while let Some(idx) = remaining.find('.') {
            remaining = &remaining[idx + 1..];
            if self.suffix_set.contains(remaining) {
                return true;
            }
        }
        for item in &self.other_rules {
            if item.matches(domain) {
                return true;
            }
        }
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSig {
    path: String,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn file_sig(path: &str) -> Option<FileSig> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileSig {
        path: path.to_string(),
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

/// 延迟编译的 GeoSite 条目: 仅记录该 `GeoSite` 消息在原始字节缓冲中的精确区间与条目数,
/// matcher 在首次被命中时才经 `OnceLock` 编译 (未使用的 tag 零 matcher 开销)。
pub(crate) struct LazyGeoSite {
    pub range: std::ops::Range<usize>,
    pub count: usize,
    matcher: OnceLock<GeoSiteMatcher>,
}

/// 延迟编译的 GeoIP 条目: 同 [`LazyGeoSite`], matcher 为 (IPv4, IPv6) 对。
pub(crate) struct LazyGeoIp {
    pub range: std::ops::Range<usize>,
    pub v4_count: usize,
    pub v6_count: usize,
    matcher: OnceLock<(GeoIpV4Matcher, GeoIpV6Matcher)>,
}

type ParsedSiteIndex = (Arc<[u8]>, HashMap<String, LazyGeoSite>);
type ParsedIpIndex = (Arc<[u8]>, HashMap<String, LazyGeoIp>);

#[derive(Default)]
pub struct GeoStore {
    /// geosite.dat 原始字节缓冲 (tag 按需延迟编译, 避免全量预编译 matcher/regex)
    geosite_raw: Arc<[u8]>,
    /// geosite: tag (大写, 如 "CN", "GOOGLE", "CATEGORY-ADS-ALL") -> 延迟编译索引条目
    site_entries: HashMap<String, LazyGeoSite>,
    /// geoip.dat 原始字节缓冲
    geoip_raw: Arc<[u8]>,
    /// geoip: code (大写, 如 "CN", "TELEGRAM", "PRIVATE") -> 延迟编译索引条目
    ip_entries: HashMap<String, LazyGeoIp>,
    pub geosite_path: String,
    pub geoip_path: String,
    geosite_sig: Option<FileSig>,
    geoip_sig: Option<FileSig>,
}

impl GeoStore {
    pub fn match_geosite(&self, tag: &str, domain: &str) -> bool {
        let tag_upper = tag.trim().to_ascii_uppercase();
        if let Some(entry) = self.site_entries.get(&tag_upper) {
            // 首次命中才解析该 tag 的字节切片并编译 matcher, 后续命中零锁原子读取。
            let matcher = entry.matcher.get_or_init(|| {
                parse_geosite_entry(&self.geosite_raw[entry.range.clone()])
                    .map(|(_, domains)| GeoSiteMatcher::new(domains))
                    .unwrap_or_default()
            });
            if matcher.matches(domain) {
                return true;
            }
        }
        if tag_upper == "PRIVATE" || tag_upper == "LAN" {
            return crate::direct::is_lan_or_router_domain(domain);
        }
        false
    }

    pub fn match_geoip(&self, code: &str, ip: IpAddr) -> bool {
        if crate::direct::is_fake_ip(ip) {
            return false;
        }
        let code_upper = code.trim().to_ascii_uppercase();
        if code_upper == "PRIVATE" || code_upper == "LAN" {
            return crate::direct::is_private_ip(ip);
        }
        let Some(entry) = self.ip_entries.get(&code_upper) else {
            return false;
        };
        let (v4_matcher, v6_matcher) = entry.matcher.get_or_init(|| {
            let (v4_cidrs, v6_cidrs) = match parse_geoip_entry(&self.geoip_raw[entry.range.clone()])
            {
                Some((_, v4, v6)) => (v4, v6),
                None => (Vec::new(), Vec::new()),
            };
            (
                GeoIpV4Matcher::from_cidrs(v4_cidrs),
                GeoIpV6Matcher::from_cidrs(v6_cidrs),
            )
        });
        match ip {
            IpAddr::V4(v4) => v4_matcher.contains(v4),
            IpAddr::V6(v6) => v6_matcher.contains(v6),
        }
    }
}

fn global_geo() -> &'static RwLock<GeoStore> {
    static G: OnceLock<RwLock<GeoStore>> = OnceLock::new();
    G.get_or_init(|| RwLock::new(GeoStore::default()))
}

// ── 简易 Protobuf Wire 解码器 ────────────────────────────────────────────────

fn read_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0;
    while pos < buf.len() {
        let b = buf[pos];
        pos += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some((result, pos));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn read_len_delim(buf: &[u8], pos: usize) -> Option<(&[u8], usize)> {
    let (len, pos) = read_varint(buf, pos)?;
    // [CORE-03] 彻底消除 `pos + len` 整数溢出 panic: 先 try_from 再 checked_add。
    let len = usize::try_from(len).ok()?;
    let end = pos.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    Some((&buf[pos..end], end))
}

// ── geosite.dat 解析 ─────────────────────────────────────────────────────────

fn parse_domain_msg(buf: &[u8]) -> Option<SiteDomain> {
    let mut pos = 0;
    let mut dtype = 0u64;
    let mut value = String::new();

    while pos < buf.len() {
        let (tag, next_pos) = read_varint(buf, pos)?;
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        match (fn_num, wire_type) {
            (1, 0) => {
                // type
                let (v, next_pos) = read_varint(buf, pos)?;
                dtype = v;
                pos = next_pos;
            }
            (2, 2) => {
                // value
                let (data, next_pos) = read_len_delim(buf, pos)?;
                value = String::from_utf8_lossy(data)
                    .trim_end_matches('.')
                    .to_ascii_lowercase();
                pos = next_pos;
            }
            (_, 0) => {
                let (_, next_pos) = read_varint(buf, pos)?;
                pos = next_pos;
            }
            (_, 2) => {
                let (_, next_pos) = read_len_delim(buf, pos)?;
                pos = next_pos;
            }
            (_, 1) => {
                if buf.len().saturating_sub(pos) < 8 {
                    break;
                }
                pos += 8;
            }
            (_, 5) => {
                if buf.len().saturating_sub(pos) < 4 {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }

    if value.is_empty() {
        return None;
    }

    match dtype {
        0 => Some(SiteDomain::Keyword(value)),
        1 => {
            let compiled = regex::Regex::new(&value).ok();
            Some(SiteDomain::Regex(value, compiled))
        }
        2 => Some(SiteDomain::Suffix(value)),
        3 => Some(SiteDomain::Exact(value)),
        _ => Some(SiteDomain::Suffix(value)),
    }
}

fn parse_geosite_entry(buf: &[u8]) -> Option<(String, Vec<SiteDomain>)> {
    let mut pos = 0;
    let mut code = String::new();
    let mut domains = Vec::new();

    while pos < buf.len() {
        let (tag, next_pos) = read_varint(buf, pos)?;
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        match (fn_num, wire_type) {
            (1, 2) => {
                // country_code
                let (data, next_pos) = read_len_delim(buf, pos)?;
                code = String::from_utf8_lossy(data).trim().to_ascii_uppercase();
                pos = next_pos;
            }
            (2, 2) => {
                // domain message
                let (data, next_pos) = read_len_delim(buf, pos)?;
                if let Some(d) = parse_domain_msg(data) {
                    domains.push(d);
                }
                pos = next_pos;
            }
            (_, 0) => {
                let (_, next_pos) = read_varint(buf, pos)?;
                pos = next_pos;
            }
            (_, 2) => {
                let (_, next_pos) = read_len_delim(buf, pos)?;
                pos = next_pos;
            }
            (_, 1) => {
                if buf.len().saturating_sub(pos) < 8 {
                    break;
                }
                pos += 8;
            }
            (_, 5) => {
                if buf.len().saturating_sub(pos) < 4 {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }

    if code.is_empty() {
        None
    } else {
        Some((code, domains))
    }
}

pub fn parse_geosite_file(data: &[u8]) -> HashMap<String, Vec<SiteDomain>> {
    let mut map = HashMap::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some((tag, next_pos)) = read_varint(data, pos) else {
            break;
        };
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        if fn_num == 1 && wire_type == 2 {
            let Some((entry_data, next_pos)) = read_len_delim(data, pos) else {
                break;
            };
            if let Some((code, domains)) = parse_geosite_entry(entry_data) {
                map.insert(code, domains);
            }
            pos = next_pos;
        } else if wire_type == 0 {
            let Some((_, next_pos)) = read_varint(data, pos) else {
                break;
            };
            pos = next_pos;
        } else if wire_type == 2 {
            let Some((_, next_pos)) = read_len_delim(data, pos) else {
                break;
            };
            pos = next_pos;
        } else if wire_type == 1 {
            if data.len().saturating_sub(pos) < 8 {
                break;
            }
            pos += 8;
        } else if wire_type == 5 {
            if data.len().saturating_sub(pos) < 4 {
                break;
            }
            pos += 4;
        } else {
            break;
        }
    }
    map
}

// ── geosite.dat 延迟索引 (轻量单遍: 仅提取 code 与计数, 不构建 matcher/regex) ──

/// 轻量校验单个 `Domain` 消息合法性: 与 [`parse_domain_msg`] 返回 `None` 的语义一致
/// (解析出错或 value 去除尾点后为空), 但不分配字符串、绝不编译 regex。
fn domain_msg_is_valid(buf: &[u8]) -> bool {
    let mut pos = 0;
    let mut value_nonempty = false;
    while pos < buf.len() {
        let (tag, next_pos) = match read_varint(buf, pos) {
            Some(v) => v,
            None => return false,
        };
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        match (fn_num, wire_type) {
            (1, 0) => {
                // type (合法性不影响判定, 仅需能解析)
                let (_, np) = match read_varint(buf, pos) {
                    Some(v) => v,
                    None => return false,
                };
                pos = np;
            }
            (2, 2) => {
                // value: 与 parse_domain_msg 一致, 以最后一次出现的 value 为准
                let (data, np) = match read_len_delim(buf, pos) {
                    Some(v) => v,
                    None => return false,
                };
                // value 去除尾部 '.' 后非空 ⟺ 存在至少一个非点字节 (与 parse_domain_msg 的 trim 语义等价)
                value_nonempty = data.iter().any(|&b| b != b'.');
                pos = np;
            }
            (_, 0) => {
                let (_, np) = match read_varint(buf, pos) {
                    Some(v) => v,
                    None => return false,
                };
                pos = np;
            }
            (_, 2) => {
                let (_, np) = match read_len_delim(buf, pos) {
                    Some(v) => v,
                    None => return false,
                };
                pos = np;
            }
            (_, 1) => {
                if buf.len().saturating_sub(pos) < 8 {
                    break;
                }
                pos += 8;
            }
            (_, 5) => {
                if buf.len().saturating_sub(pos) < 4 {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }
    value_nonempty
}

/// 轻量解析单个 `GeoSite` 消息: 仅提取 `country_code` 并统计有效 domain 条目数
/// (不构建 `SiteDomain`, 绝不编译 `regex::Regex`)。
fn index_geosite_entry(buf: &[u8]) -> Option<(String, usize)> {
    let mut pos = 0;
    let mut code = String::new();
    let mut count = 0usize;

    while pos < buf.len() {
        let (tag, next_pos) = read_varint(buf, pos)?;
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        match (fn_num, wire_type) {
            (1, 2) => {
                // country_code
                let (data, np) = read_len_delim(buf, pos)?;
                code = String::from_utf8_lossy(data).trim().to_ascii_uppercase();
                pos = np;
            }
            (2, 2) => {
                // domain message: 仅计数, 不解析内容
                let (data, np) = read_len_delim(buf, pos)?;
                if domain_msg_is_valid(data) {
                    count += 1;
                }
                pos = np;
            }
            (_, 0) => {
                let (_, np) = read_varint(buf, pos)?;
                pos = np;
            }
            (_, 2) => {
                let (_, np) = read_len_delim(buf, pos)?;
                pos = np;
            }
            (_, 1) => {
                if buf.len().saturating_sub(pos) < 8 {
                    break;
                }
                pos += 8;
            }
            (_, 5) => {
                if buf.len().saturating_sub(pos) < 4 {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }

    if code.is_empty() {
        None
    } else {
        Some((code, count))
    }
}

/// `geosite.dat` 轻量单遍索引: 仅记录每个 tag 在 `data` 中的精确字节切片与条目计数,
/// 绝不预编译 matcher/regex。重复 code 与 [`parse_geosite_file`] 一致后覆盖前。
fn index_geosite_file(data: &[u8]) -> HashMap<String, LazyGeoSite> {
    let mut map = HashMap::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some((tag, next_pos)) = read_varint(data, pos) else {
            break;
        };
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        if fn_num == 1 && wire_type == 2 {
            let Some((entry_data, next_pos)) = read_len_delim(data, pos) else {
                break;
            };
            let entry_start = next_pos - entry_data.len();
            if let Some((code, count)) = index_geosite_entry(entry_data) {
                map.insert(
                    code,
                    LazyGeoSite {
                        range: entry_start..next_pos,
                        count,
                        matcher: OnceLock::new(),
                    },
                );
            }
            pos = next_pos;
        } else if wire_type == 0 {
            let Some((_, next_pos)) = read_varint(data, pos) else {
                break;
            };
            pos = next_pos;
        } else if wire_type == 2 {
            let Some((_, next_pos)) = read_len_delim(data, pos) else {
                break;
            };
            pos = next_pos;
        } else if wire_type == 1 {
            if data.len().saturating_sub(pos) < 8 {
                break;
            }
            pos += 8;
        } else if wire_type == 5 {
            if data.len().saturating_sub(pos) < 4 {
                break;
            }
            pos += 4;
        } else {
            break;
        }
    }
    map
}

// ── geoip.dat 解析 ───────────────────────────────────────────────────────────

fn parse_cidr_msg(buf: &[u8]) -> Option<IpCidr> {
    let mut pos = 0;
    let mut ip_bytes = Vec::new();
    // [CORE-03] 前缀以原始 u64 保存, 最后严格校验: 禁止 `(v as u8).min(128)` 截断
    // (256 as u8 == 0 会把损坏记录变成 /0 匹配全网)。
    let mut prefix: Option<u64> = None;

    while pos < buf.len() {
        let (tag, next_pos) = read_varint(buf, pos)?;
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        match (fn_num, wire_type) {
            (1, 2) => {
                let (data, next_pos) = read_len_delim(buf, pos)?;
                ip_bytes = data.to_vec();
                pos = next_pos;
            }
            (2, 0) => {
                let (v, next_pos) = read_varint(buf, pos)?;
                prefix = Some(v);
                pos = next_pos;
            }
            (_, 0) => {
                let (_, next_pos) = read_varint(buf, pos)?;
                pos = next_pos;
            }
            (_, 2) => {
                let (_, next_pos) = read_len_delim(buf, pos)?;
                pos = next_pos;
            }
            (_, 1) => {
                if buf.len().saturating_sub(pos) < 8 {
                    break;
                }
                pos += 8;
            }
            (_, 5) => {
                if buf.len().saturating_sub(pos) < 4 {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }

    let prefix = prefix.unwrap_or(0);
    if ip_bytes.len() == 4 {
        // 严格校验: IPv4 前缀超限 (如 /33) 的损坏记录直接丢弃, 绝不截断放大。
        if prefix > 32 {
            return None;
        }
        let ip = Ipv4Addr::new(ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]);
        Some(IpCidr::V4(Ipv4Cidr::new(ip, prefix as u8)))
    } else if ip_bytes.len() == 16 {
        // 严格校验: IPv6 前缀超限 (如 /129) 的损坏记录直接丢弃。
        if prefix > 128 {
            return None;
        }
        let mut octets = [0u8; 16];
        octets.copy_from_slice(&ip_bytes[..16]);
        let ip = std::net::Ipv6Addr::from(octets);
        Some(IpCidr::V6(Ipv6Cidr::new(ip, prefix as u8)))
    } else {
        None
    }
}

fn parse_geoip_entry(buf: &[u8]) -> Option<(String, Vec<Ipv4Cidr>, Vec<Ipv6Cidr>)> {
    let mut pos = 0;
    let mut code = String::new();
    let mut v4_cidrs = Vec::new();
    let mut v6_cidrs = Vec::new();

    while pos < buf.len() {
        let (tag, next_pos) = read_varint(buf, pos)?;
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        match (fn_num, wire_type) {
            (1, 2) => {
                let (data, next_pos) = read_len_delim(buf, pos)?;
                code = String::from_utf8_lossy(data).trim().to_ascii_uppercase();
                pos = next_pos;
            }
            (2, 2) => {
                let (data, next_pos) = read_len_delim(buf, pos)?;
                if let Some(c) = parse_cidr_msg(data) {
                    match c {
                        IpCidr::V4(v4) => v4_cidrs.push(v4),
                        IpCidr::V6(v6) => v6_cidrs.push(v6),
                    }
                }
                pos = next_pos;
            }
            (_, 0) => {
                let (_, next_pos) = read_varint(buf, pos)?;
                pos = next_pos;
            }
            (_, 2) => {
                let (_, next_pos) = read_len_delim(buf, pos)?;
                pos = next_pos;
            }
            (_, 1) => {
                if buf.len().saturating_sub(pos) < 8 {
                    break;
                }
                pos += 8;
            }
            (_, 5) => {
                if buf.len().saturating_sub(pos) < 4 {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }

    if code.is_empty() {
        None
    } else {
        Some((code, v4_cidrs, v6_cidrs))
    }
}

pub fn parse_geoip_file(
    data: &[u8],
) -> (
    HashMap<String, Vec<Ipv4Cidr>>,
    HashMap<String, Vec<Ipv6Cidr>>,
) {
    let mut v4_map = HashMap::new();
    let mut v6_map = HashMap::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some((tag, next_pos)) = read_varint(data, pos) else {
            break;
        };
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        if fn_num == 1 && wire_type == 2 {
            let Some((entry_data, next_pos)) = read_len_delim(data, pos) else {
                break;
            };
            if let Some((code, v4, v6)) = parse_geoip_entry(entry_data) {
                if !v4.is_empty() {
                    v4_map.insert(code.clone(), v4);
                }
                if !v6.is_empty() {
                    v6_map.insert(code, v6);
                }
            }
            pos = next_pos;
        } else if wire_type == 0 {
            let Some((_, next_pos)) = read_varint(data, pos) else {
                break;
            };
            pos = next_pos;
        } else if wire_type == 2 {
            let Some((_, next_pos)) = read_len_delim(data, pos) else {
                break;
            };
            pos = next_pos;
        } else if wire_type == 1 {
            if data.len().saturating_sub(pos) < 8 {
                break;
            }
            pos += 8;
        } else if wire_type == 5 {
            if data.len().saturating_sub(pos) < 4 {
                break;
            }
            pos += 4;
        } else {
            break;
        }
    }
    (v4_map, v6_map)
}

// ── geoip.dat 延迟索引 (轻量单遍: 仅提取 code 与计数, 不保留临时 CIDR Vec) ────

/// 轻量解析单个 `CIDR` 消息的协议族: 与 [`parse_cidr_msg`] 合法性规则一致
/// (IPv4 前缀 ≤ 32、IPv6 前缀 ≤ 128, 其余视为损坏记录丢弃), 但不分配 IP 字节缓冲。
fn cidr_family(buf: &[u8]) -> Option<u8> {
    let mut pos = 0;
    let mut ip_len = 0usize;
    let mut prefix: Option<u64> = None;

    while pos < buf.len() {
        let (tag, next_pos) = read_varint(buf, pos)?;
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        match (fn_num, wire_type) {
            (1, 2) => {
                let (data, np) = read_len_delim(buf, pos)?;
                ip_len = data.len();
                pos = np;
            }
            (2, 0) => {
                let (v, np) = read_varint(buf, pos)?;
                prefix = Some(v);
                pos = np;
            }
            (_, 0) => {
                let (_, np) = read_varint(buf, pos)?;
                pos = np;
            }
            (_, 2) => {
                let (_, np) = read_len_delim(buf, pos)?;
                pos = np;
            }
            (_, 1) => {
                if buf.len().saturating_sub(pos) < 8 {
                    break;
                }
                pos += 8;
            }
            (_, 5) => {
                if buf.len().saturating_sub(pos) < 4 {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }

    let prefix = prefix.unwrap_or(0);
    if ip_len == 4 && prefix <= 32 {
        Some(4)
    } else if ip_len == 16 && prefix <= 128 {
        Some(6)
    } else {
        None
    }
}

/// 轻量解析单个 `GeoIP` 消息: 仅提取 `country_code` 并按 [`parse_cidr_msg`]
/// 相同的合法性规则统计 v4/v6 条数 (不保留临时 `Vec<Ipv4Cidr>`/`Vec<Ipv6Cidr>`)。
fn index_geoip_entry(buf: &[u8]) -> Option<(String, usize, usize)> {
    let mut pos = 0;
    let mut code = String::new();
    let mut v4_count = 0usize;
    let mut v6_count = 0usize;

    while pos < buf.len() {
        let (tag, next_pos) = read_varint(buf, pos)?;
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        match (fn_num, wire_type) {
            (1, 2) => {
                // country_code
                let (data, np) = read_len_delim(buf, pos)?;
                code = String::from_utf8_lossy(data).trim().to_ascii_uppercase();
                pos = np;
            }
            (2, 2) => {
                // cidr message: 仅计数, 不构建 CIDR 结构
                let (data, np) = read_len_delim(buf, pos)?;
                match cidr_family(data) {
                    Some(4) => v4_count += 1,
                    Some(6) => v6_count += 1,
                    _ => {}
                }
                pos = np;
            }
            (_, 0) => {
                let (_, np) = read_varint(buf, pos)?;
                pos = np;
            }
            (_, 2) => {
                let (_, np) = read_len_delim(buf, pos)?;
                pos = np;
            }
            (_, 1) => {
                if buf.len().saturating_sub(pos) < 8 {
                    break;
                }
                pos += 8;
            }
            (_, 5) => {
                if buf.len().saturating_sub(pos) < 4 {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }

    if code.is_empty() {
        None
    } else {
        Some((code, v4_count, v6_count))
    }
}

/// `geoip.dat` 轻量单遍索引: 仅记录每个 code 在 `data` 中的精确字节切片与 v4/v6 计数。
/// 跳过 `code.is_empty()` 或 `v4_count == 0 && v6_count == 0` 的条目
/// (与 [`parse_geoip_file`] 仅在非空时插入 v4_map/v6_map 的口径一致)。
fn index_geoip_file(data: &[u8]) -> HashMap<String, LazyGeoIp> {
    let mut map = HashMap::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some((tag, next_pos)) = read_varint(data, pos) else {
            break;
        };
        pos = next_pos;
        let fn_num = tag >> 3;
        let wire_type = tag & 7;

        if fn_num == 1 && wire_type == 2 {
            let Some((entry_data, next_pos)) = read_len_delim(data, pos) else {
                break;
            };
            let entry_start = next_pos - entry_data.len();
            if let Some((code, v4_count, v6_count)) = index_geoip_entry(entry_data) {
                if v4_count > 0 || v6_count > 0 {
                    map.insert(
                        code,
                        LazyGeoIp {
                            range: entry_start..next_pos,
                            v4_count,
                            v6_count,
                            matcher: OnceLock::new(),
                        },
                    );
                }
            }
            pos = next_pos;
        } else if wire_type == 0 {
            let Some((_, next_pos)) = read_varint(data, pos) else {
                break;
            };
            pos = next_pos;
        } else if wire_type == 2 {
            let Some((_, next_pos)) = read_len_delim(data, pos) else {
                break;
            };
            pos = next_pos;
        } else if wire_type == 1 {
            if data.len().saturating_sub(pos) < 8 {
                break;
            }
            pos += 8;
        } else if wire_type == 5 {
            if data.len().saturating_sub(pos) < 4 {
                break;
            }
            pos += 4;
        } else {
            break;
        }
    }
    map
}

// ── 公共加载与匹配接口 ───────────────────────────────────────────────────────

/// 加载外部 Geo 文件 (geosite.dat 与 geoip.dat), 返回当前全局生效的
/// `(geosite 条数, geoip 条数)`。
pub fn load_geo_files(geosite_path: &str, geoip_path: &str) -> (usize, usize) {
    let (site_count, ip_count, _, _) = load_geo_files_checked(geosite_path, geoip_path);
    (site_count, ip_count)
}

/// 加载外部 Geo 文件并返回分路径加载状态, 返回
/// `(当前生效 geosite 条数, 当前生效 geoip 条数, geosite 是否替换成功, geoip 是否替换成功)`。
///
/// [CORE-09] 路径为空、文件不存在、读取或解析失败时, **保留 `g` 中已加载的旧数据不被清空**;
/// 仅当路径非空、读取成功且解析出非空结果时才替换对应的延迟索引与原始字节缓冲。
pub fn load_geo_files_checked(geosite_path: &str, geoip_path: &str) -> (usize, usize, bool, bool) {
    // 若同一文件 (path + len + modified) 已加载且非空, 直接命中跳过重复磁盘读取与 protobuf 重解析,
    // 消除重连/热启动时数百毫秒至数秒的解析延迟。文件发生 OTA 更新时 mtime/size 变化会触发重载。
    let req_site_sig = if !geosite_path.is_empty() {
        file_sig(geosite_path)
    } else {
        None
    };
    let req_ip_sig = if !geoip_path.is_empty() {
        file_sig(geoip_path)
    } else {
        None
    };
    let (site_unchanged, ip_unchanged) = {
        let g = global_geo().read().unwrap_or_else(|e| e.into_inner());
        let s_same =
            req_site_sig.is_some() && g.geosite_sig == req_site_sig && !g.site_entries.is_empty();
        let i_same = req_ip_sig.is_some() && g.geoip_sig == req_ip_sig && !g.ip_entries.is_empty();
        (s_same, i_same)
    };

    // 先在锁外完成文件 I/O 与轻量单遍索引 (仅提取 code/计数/字节切片),
    // 避免热加载期间长时间阻塞数据面路由读锁; matcher/regex 推迟到首次命中时编译。
    let parsed_sites: Option<ParsedSiteIndex> = if !geosite_path.is_empty() && !site_unchanged {
        match std::fs::read(geosite_path) {
            Ok(bytes) => {
                let entries = index_geosite_file(&bytes);
                if !entries.is_empty() {
                    info!(
                        "[GEO] 成功加载 geosite.dat ({} tags, 延迟编译, 路径: {})",
                        entries.len(),
                        geosite_path
                    );
                    Some((Arc::from(bytes), entries))
                } else {
                    warn!(
                        "[GEO] geosite.dat 解析结果为空, 保留旧数据 (路径: {})",
                        geosite_path
                    );
                    None
                }
            }
            Err(e) => {
                warn!("[GEO] 读取 geosite.dat 失败 ({}): {}", geosite_path, e);
                None
            }
        }
    } else {
        None
    };

    let parsed_ips: Option<ParsedIpIndex> = if !geoip_path.is_empty() && !ip_unchanged {
        match std::fs::read(geoip_path) {
            Ok(bytes) => {
                let entries = index_geoip_file(&bytes);
                if !entries.is_empty() {
                    let v4_codes = entries.values().filter(|e| e.v4_count > 0).count();
                    let v6_codes = entries.values().filter(|e| e.v6_count > 0).count();
                    info!(
                            "[GEO] 成功加载 geoip.dat ({} IPv4 codes, {} IPv6 codes, 延迟编译, 路径: {})",
                            v4_codes, v6_codes, geoip_path
                        );
                    Some((Arc::from(bytes), entries))
                } else {
                    warn!(
                        "[GEO] geoip.dat 解析结果为空, 保留旧数据 (路径: {})",
                        geoip_path
                    );
                    None
                }
            }
            Err(e) => {
                warn!("[GEO] 读取 geoip.dat 失败 ({}): {}", geoip_path, e);
                None
            }
        }
    } else {
        None
    };

    let mut g = global_geo().write().unwrap_or_else(|e| e.into_inner());
    let mut site_applied = site_unchanged;
    let mut ip_applied = ip_unchanged;
    if let Some((raw, entries)) = parsed_sites {
        g.geosite_raw = raw;
        g.site_entries = entries;
        g.geosite_path = geosite_path.to_string();
        g.geosite_sig = req_site_sig;
        site_applied = true;
    }
    if let Some((raw, entries)) = parsed_ips {
        g.geoip_raw = raw;
        g.ip_entries = entries;
        g.geoip_path = geoip_path.to_string();
        g.geoip_sig = req_ip_sig;
        ip_applied = true;
    }

    let site_count = g.site_entries.len();
    // 与旧口径 g.ip_v4.len() + g.ip_v6.len() 一致: v4_count > 0 的条目数 + v6_count > 0 的条目数。
    let ip_count = g.ip_entries.values().filter(|e| e.v4_count > 0).count()
        + g.ip_entries.values().filter(|e| e.v6_count > 0).count();
    (site_count, ip_count, site_applied, ip_applied)
}

/// 匹配域名是否命中指定 geosite tag
pub fn match_geosite_tag(tag: &str, domain: &str) -> bool {
    let g = global_geo().read().unwrap_or_else(|e| e.into_inner());
    g.match_geosite(tag, domain)
}

/// 匹配 IP 是否命中指定 geoip code
pub fn match_geoip_code(code: &str, ip: IpAddr) -> bool {
    let g = global_geo().read().unwrap_or_else(|e| e.into_inner());
    g.match_geoip(code, ip)
}

/// 获取当前已加载的 GeoSite tags 和 GeoIP codes 列表 (按字母排序 JSON)。
/// 直接读索引元数据, 绝不触发 `OnceLock` 全量编译。
pub fn get_geo_tags_json() -> String {
    let g = global_geo().read().unwrap_or_else(|e| e.into_inner());
    let mut sites: Vec<String> = g.site_entries.keys().cloned().collect();
    // 与既有行为一致: geoip_codes 仅列出含 IPv4 条目的 code。
    let mut ips: Vec<String> = g
        .ip_entries
        .iter()
        .filter(|(_, entry)| entry.v4_count > 0)
        .map(|(code, _)| code.clone())
        .collect();
    sites.sort();
    ips.sort();

    serde_json::json!({
        "geosite_count": sites.len(),
        "geoip_count": ips.len(),
        "geosite_tags": sites,
        "geoip_codes": ips,
    })
    .to_string()
}

/// 获取包含详细条目数量的 GeoSite 和 GeoIP 列表 (供 Tag 内省搜索器使用)。
/// 直接读索引元数据, 绝不触发 `OnceLock` 全量编译。
pub fn get_geo_tags_detail_json() -> String {
    let g = global_geo().read().unwrap_or_else(|e| e.into_inner());

    let mut site_details: Vec<serde_json::Value> = g
        .site_entries
        .iter()
        .map(|(tag, entry)| {
            serde_json::json!({
                "tag": tag,
                "count": entry.count,
            })
        })
        .collect();
    site_details.sort_by(|a, b| {
        a["tag"]
            .as_str()
            .unwrap_or("")
            .cmp(b["tag"].as_str().unwrap_or(""))
    });

    let mut ip_details: Vec<serde_json::Value> = g
        .ip_entries
        .iter()
        .filter(|(_, entry)| entry.v4_count > 0)
        .map(|(code, entry)| {
            serde_json::json!({
                "code": code,
                "count": entry.v4_count,
            })
        })
        .collect();
    ip_details.sort_by(|a, b| {
        a["code"]
            .as_str()
            .unwrap_or("")
            .cmp(b["code"].as_str().unwrap_or(""))
    });

    serde_json::json!({
        "geosite_count": site_details.len(),
        "geoip_count": ip_details.len(),
        "geosite_tags": site_details,
        "geoip_codes": ip_details,
        "geosite_path": g.geosite_path,
        "geoip_path": g.geoip_path,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全局 GeoStore 为进程级单例状态, 涉及全局加载的测试必须串行, 避免并行互相干扰。
    static GLOBAL_GEO_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn v4(ip: &str, prefix: u8) -> Ipv4Cidr {
        Ipv4Cidr::new(ip.parse().unwrap(), prefix)
    }

    fn v6(ip: &str, prefix: u8) -> Ipv6Cidr {
        Ipv6Cidr::new(ip.parse().unwrap(), prefix)
    }

    /// 构造最小 `GeoSite` 条目: country_code + 单个 Suffix domain。
    fn build_geosite_entry(code: &str, domain: &str) -> Vec<u8> {
        let value = domain.as_bytes();
        let mut domain_msg = vec![0x08u8, 0x02]; // type = SUFFIX
        domain_msg.push(0x12); // field 2 (value), LEN
        domain_msg.push(value.len() as u8);
        domain_msg.extend_from_slice(value);

        let mut entry = vec![0x0Au8, code.len() as u8]; // field 1 (country_code), LEN
        entry.extend_from_slice(code.as_bytes());
        entry.push(0x12); // field 2 (domain), LEN
        entry.push(domain_msg.len() as u8);
        entry.extend_from_slice(&domain_msg);
        entry
    }

    /// 构造最小 `GeoIP` 条目: country_code + 单个 IPv4 CIDR。
    fn build_geoip_v4_entry(code: &str, ip: [u8; 4], prefix: u8) -> Vec<u8> {
        let mut cidr = vec![0x0Au8, 0x04]; // field 1 (value/ip), LEN 4
        cidr.extend_from_slice(&ip);
        cidr.push(0x10); // field 2 (prefix), varint
        cidr.push(prefix);

        let mut entry = vec![0x0Au8, code.len() as u8]; // field 1 (country_code), LEN
        entry.extend_from_slice(code.as_bytes());
        entry.push(0x12); // field 2 (cidr), LEN
        entry.push(cidr.len() as u8);
        entry.extend_from_slice(&cidr);
        entry
    }

    /// 将若干条目包装为外层 GeoSiteList/GeoIPList (field 1, LEN) 字节流。
    fn wrap_outer_list(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut file = Vec::new();
        for e in entries {
            file.push(0x0Au8);
            file.push(e.len() as u8);
            file.extend_from_slice(e);
        }
        file
    }

    /// 嵌套重叠网段: 10.1.1.0/24 被 10.0.0.0/8 覆盖, 合并后只剩 1 条区间。
    #[test]
    fn v4_nested_overlap_merged() {
        let m = GeoIpV4Matcher::from_cidrs(vec![v4("10.0.0.0", 8), v4("10.1.1.0", 24)]);
        assert_eq!(m.count, 2, "count 保留原始 CIDR 条数");
        assert_eq!(m.ranges.len(), 1, "嵌套区间必须合并为 1 条");
        assert_eq!(
            m.ranges[0],
            (
                u32::from(Ipv4Addr::new(10, 0, 0, 0)),
                u32::from(Ipv4Addr::new(10, 255, 255, 255))
            )
        );
        assert!(
            m.contains("10.2.0.1".parse().unwrap()),
            "大区间内 IP 必须命中"
        );
        assert!(
            m.contains("10.1.1.5".parse().unwrap()),
            "子网内 IP 必须命中"
        );
        assert!(
            !m.contains("198.51.100.1".parse().unwrap()),
            "集合外不得误命中"
        );
    }

    /// 相邻网段合并: 192.0.2.0/25 + 192.0.2.128/25 → 1 条覆盖整个 /24。
    #[test]
    fn v4_adjacent_ranges_merge() {
        let m = GeoIpV4Matcher::from_cidrs(vec![v4("192.0.2.0", 25), v4("192.0.2.128", 25)]);
        assert_eq!(m.ranges.len(), 1, "相邻 /25 必须合并为 1 条");
        assert_eq!(
            m.ranges[0],
            (
                u32::from(Ipv4Addr::new(192, 0, 2, 0)),
                u32::from(Ipv4Addr::new(192, 0, 2, 255))
            )
        );
        assert!(m.contains("192.0.2.0".parse().unwrap()));
        assert!(m.contains("192.0.2.127".parse().unwrap()));
        assert!(m.contains("192.0.2.128".parse().unwrap()));
        assert!(m.contains("192.0.2.255".parse().unwrap()));
        assert!(
            !m.contains("203.0.113.1".parse().unwrap()),
            "集合外不得命中"
        );
    }

    /// 极值边界: /0 覆盖全空间; /32 单主机; 二分查找不得越界。
    #[test]
    fn v4_edge_prefixes() {
        // /0: 上下界与任意中间地址均命中。
        let zero = GeoIpV4Matcher::from_cidrs(vec![v4("0.0.0.0", 0)]);
        assert!(zero.contains("0.0.0.0".parse().unwrap()), "/0 下界必须命中");
        assert!(
            zero.contains("255.255.255.255".parse().unwrap()),
            "/0 上界必须命中"
        );
        assert!(
            zero.contains("203.0.113.8".parse().unwrap()),
            "/0 内任意地址必须命中"
        );

        // /32: 单主机, 相邻地址不得误命中。
        let host = GeoIpV4Matcher::from_cidrs(vec![v4("203.0.113.7", 32)]);
        assert!(
            host.contains("203.0.113.7".parse().unwrap()),
            "/32 主机位必须命中"
        );
        assert!(
            !host.contains("203.0.113.6".parse().unwrap()),
            "/32 前一地址不得命中"
        );
        assert!(
            !host.contains("203.0.113.8".parse().unwrap()),
            "/32 后一地址不得命中"
        );
    }

    /// IPv6: 嵌套合并 + /0 与 /128 极值边界。
    #[test]
    fn v6_nested_and_edge_boundaries() {
        let m = GeoIpV6Matcher::from_cidrs(vec![v6("2001:db8::", 32), v6("2001:db8:1::", 48)]);
        assert_eq!(m.count, 2);
        assert_eq!(m.ranges.len(), 1, "嵌套 v6 区间必须合并");
        // 合并后必须恰好是 2001:db8::/32 (不被外层放大, 也不被内层截断)
        assert_eq!(
            m.ranges[0],
            (
                u128::from("2001:db8::".parse::<std::net::Ipv6Addr>().unwrap()),
                u128::from(
                    "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff"
                        .parse::<std::net::Ipv6Addr>()
                        .unwrap()
                ),
            )
        );
        assert!(m.contains("2001:db8::1".parse().unwrap()));
        assert!(m.contains("2001:db8:1::ffff".parse().unwrap()));
        assert!(
            m.contains(
                "2001:db8:ffff:ffff:ffff:ffff:ffff:ffff"
                    .parse::<std::net::Ipv6Addr>()
                    .unwrap()
            ),
            "/32 上界地址必须命中"
        );

        let e = GeoIpV6Matcher::from_cidrs(vec![
            v6("::", 0),
            v6("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", 128),
        ]);
        assert!(e.contains("::".parse().unwrap()), "/0 下界必须命中");
        assert!(
            e.contains("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff".parse().unwrap()),
            "/128 上界必须命中"
        );
    }

    /// [CORE-03] 畸形 varint 长度 (u64::MAX) 必须返回 None, 不得因 `pos + len` 整数溢出 panic。
    #[test]
    fn read_len_delim_rejects_huge_length() {
        // 9 个继续位字节 + 1 个终止字节 = u64::MAX 的 varint 编码
        let mut buf = vec![0xFFu8; 9];
        buf.push(0x01);
        assert!(read_len_delim(&buf, 0).is_none());
        // 正常长度仍可用
        let ok = [0x02u8, b'h', b'i'];
        let (data, next) = read_len_delim(&ok, 0).unwrap();
        assert_eq!(data, b"hi");
        assert_eq!(next, 3);
    }

    /// [CORE-02] 越界前缀钳制到 32/128: 不溢出 panic, 也不放大成全网匹配。
    #[test]
    fn cidr_new_clamps_out_of_range_prefix() {
        let c = Ipv4Cidr::new("203.0.113.7".parse().unwrap(), 200);
        assert_eq!(c.prefix, 32);
        assert!(c.contains("203.0.113.7".parse().unwrap()));
        assert!(
            !c.contains("203.0.113.8".parse().unwrap()),
            "钳制后不得放大成全网匹配"
        );

        let c6 = Ipv6Cidr::new("2001:db8::1".parse().unwrap(), 200);
        assert_eq!(c6.prefix, 128);
        assert!(c6.contains("2001:db8::1".parse().unwrap()));
        assert!(!c6.contains("2001:db8::2".parse().unwrap()));
    }

    /// [CORE-03] 损坏前缀 (IPv4 /33、IPv6 /129、varint 256) 必须丢弃记录 (返回 None),
    /// 绝不得被 `(v as u8).min(128)` 截断成 /0 匹配全网。
    #[test]
    fn parse_cidr_msg_rejects_corrupt_prefix() {
        let v4_bytes: [u8; 4] = [203, 0, 113, 7]; // 203.0.113.7 (RFC 5737)
        let build = |ip_len: u8, ip: &[u8], prefix: &[u8]| -> Vec<u8> {
            let mut buf = vec![0x0A, ip_len]; // field 1 (ip), LEN
            buf.extend_from_slice(ip);
            buf.push(0x10); // field 2, varint
            buf.extend_from_slice(prefix);
            buf
        };

        // IPv4 prefix = 256 (varint 0x80 0x02): 旧逻辑会截断成 /0 匹配全网
        assert!(parse_cidr_msg(&build(4, &v4_bytes, &[0x80, 0x02])).is_none());
        // IPv4 prefix = 33: 超限丢弃
        assert!(parse_cidr_msg(&build(4, &v4_bytes, &[0x21])).is_none());
        // IPv4 prefix = 24: 合法
        let ok = parse_cidr_msg(&build(4, &v4_bytes, &[0x18])).unwrap();
        assert!(matches!(ok, IpCidr::V4(ref c) if c.prefix == 24));

        // IPv6 prefix = 129 (varint 0x81 0x01): 超限丢弃
        let mut v6 = [0u8; 16];
        v6[..4].copy_from_slice(&[0x20, 0x01, 0x0D, 0xB8]); // 2001:db8::
        assert!(parse_cidr_msg(&build(16, &v6, &[0x81, 0x01])).is_none());
        // IPv6 prefix = 128 (varint 0x80 0x01): 合法
        let ok6 = parse_cidr_msg(&build(16, &v6, &[0x80, 0x01])).unwrap();
        assert!(matches!(ok6, IpCidr::V6(ref c) if c.prefix == 128));
    }

    /// [CORE-09] 空路径 / 不存在路径 / 读取失败不得清空先前已加载的 Geo 数据;
    /// 仅非空路径且解析出非空结果时才替换。
    #[test]
    fn load_geo_files_preserves_data_on_failure() {
        let _lock = GLOBAL_GEO_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join("mirage_geo_p1a_test");
        std::fs::create_dir_all(&dir).unwrap();
        let geosite_path = dir.join("geosite_p1a_test.dat");

        // 最小 geosite.dat: GeoSiteList { site: GeoSite { country_code = "P1ATEST",
        //   domain: Domain { type = 2 (SUFFIX), value = "p1atest.example" } } }
        let mut domain_msg = vec![0x08u8, 0x02, 0x12, 0x0F]; // type=2 (SUFFIX), len 15
        domain_msg.extend_from_slice(b"p1atest.example");
        let mut entry = vec![0x0Au8, 0x07]; // field 1 (LEN), len 7
        entry.extend_from_slice(b"P1ATEST");
        entry.push(0x12); // field 2 (domain), LEN
        entry.push(domain_msg.len() as u8);
        entry.extend_from_slice(&domain_msg);
        let mut file = vec![0x0Au8, entry.len() as u8]; // 外层 field 1 (LEN)
        file.extend_from_slice(&entry);
        std::fs::write(&geosite_path, &file).unwrap();

        // 1. 正常加载
        let (sites_before, _, site_applied, ip_applied) =
            load_geo_files_checked(geosite_path.to_str().unwrap(), "");
        assert_eq!(sites_before, 1);
        assert!(site_applied && !ip_applied);
        assert!(match_geosite_tag("P1ATEST", "sub.p1atest.example"));

        // 2. 空路径: 保留旧数据
        let (sites_after, _, site_applied, ip_applied) = load_geo_files_checked("", "");
        assert_eq!(sites_after, 1, "空路径不得清空已加载数据");
        assert!(!site_applied && !ip_applied);
        assert!(match_geosite_tag("P1ATEST", "x.p1atest.example"));

        // 3. 不存在路径: 保留旧数据
        let (sites_after2, _, site_applied, ip_applied) =
            load_geo_files_checked(&dir.join("nonexistent_p1a.dat").to_string_lossy(), "");
        assert_eq!(sites_after2, 1, "不存在路径不得清空已加载数据");
        assert!(!site_applied && !ip_applied);
        assert!(match_geosite_tag("P1ATEST", "x.p1atest.example"));

        // 4. 同文件指纹未变: 跳过重复解析并保持 applied=true
        let (sites_cached, _, site_applied_cached, ip_applied_cached) =
            load_geo_files_checked(geosite_path.to_str().unwrap(), "");
        assert_eq!(sites_cached, 1);
        assert!(site_applied_cached && !ip_applied_cached);

        // 5. 文件内容/长度变化: 指纹失效并重新加载新 tag
        let mut domain_msg2 = vec![0x08u8, 0x02, 0x12, 0x11]; // type=2 (SUFFIX), len 17
        domain_msg2.extend_from_slice(b"reloaded2.example");
        let mut entry2 = vec![0x0Au8, 0x08]; // field 1 (LEN), len 8
        entry2.extend_from_slice(b"P1ATEST2");
        entry2.push(0x12);
        entry2.push(domain_msg2.len() as u8);
        entry2.extend_from_slice(&domain_msg2);
        let mut file2 = vec![0x0Au8, entry2.len() as u8];
        file2.extend_from_slice(&entry2);
        std::fs::write(&geosite_path, &file2).unwrap();
        let (sites_reloaded, _, site_applied_reloaded, _) =
            load_geo_files_checked(geosite_path.to_str().unwrap(), "");
        assert_eq!(sites_reloaded, 1);
        assert!(site_applied_reloaded);
        assert!(match_geosite_tag("P1ATEST2", "a.reloaded2.example"));

        // 6. load_geo_files 旧签名行为一致
        let (sites_after3, _) = load_geo_files("", "");
        assert_eq!(sites_after3, 1);

        let _ = std::fs::remove_file(&geosite_path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// 延迟编译语义: 加载与 JSON 查询不得触发全量编译,
    /// 仅首次命中的 tag/code 才编译 matcher, 未使用的条目保持 None。
    #[test]
    fn lazy_geo_compile_only_on_first_match() {
        let _lock = GLOBAL_GEO_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join("mirage_geo_lazy_test");
        std::fs::create_dir_all(&dir).unwrap();
        let geosite_path = dir.join("geosite_lazy_test.dat");
        let geoip_path = dir.join("geoip_lazy_test.dat");

        // geosite: LAZY_USED (lazyused.example) + LAZY_UNUSED (lazyunused.example)
        let geosite_file = wrap_outer_list(&[
            build_geosite_entry("LAZY_USED", "lazyused.example"),
            build_geosite_entry("LAZY_UNUSED", "lazyunused.example"),
        ]);
        std::fs::write(&geosite_path, &geosite_file).unwrap();
        // geoip: IPUSED (203.0.113.0/24, RFC 5737) + IPUNUSED (192.0.2.0/24, RFC 5737)
        let geoip_file = wrap_outer_list(&[
            build_geoip_v4_entry("IPUSED", [203, 0, 113, 0], 24),
            build_geoip_v4_entry("IPUNUSED", [192, 0, 2, 0], 24),
        ]);
        std::fs::write(&geoip_path, &geoip_file).unwrap();

        let (site_count, ip_count, site_applied, ip_applied) =
            load_geo_files_checked(geosite_path.to_str().unwrap(), geoip_path.to_str().unwrap());
        assert_eq!(site_count, 2);
        assert_eq!(ip_count, 2);
        assert!(site_applied && ip_applied);

        // JSON 元数据直接读索引, 不得触发任何 OnceLock 编译
        let tags: serde_json::Value = serde_json::from_str(&get_geo_tags_json()).unwrap();
        assert_eq!(tags["geosite_count"], 2);
        assert_eq!(tags["geoip_count"], 2);
        assert_eq!(
            tags["geosite_tags"],
            serde_json::json!(["LAZY_UNUSED", "LAZY_USED"])
        );
        assert_eq!(
            tags["geoip_codes"],
            serde_json::json!(["IPUNUSED", "IPUSED"])
        );
        let detail: serde_json::Value = serde_json::from_str(&get_geo_tags_detail_json()).unwrap();
        assert_eq!(detail["geosite_count"], 2);
        assert_eq!(detail["geoip_count"], 2);
        assert_eq!(detail["geosite_tags"][0]["count"], 1);
        assert_eq!(detail["geoip_codes"][0]["count"], 1);

        {
            let g = global_geo().read().unwrap_or_else(|e| e.into_inner());
            assert_eq!(g.site_entries.len(), 2);
            assert_eq!(g.ip_entries.len(), 2);
            for entry in g.site_entries.values() {
                assert!(
                    entry.matcher.get().is_none(),
                    "加载与 JSON 查询不得触发 matcher 编译"
                );
            }
            for entry in g.ip_entries.values() {
                assert!(
                    entry.matcher.get().is_none(),
                    "加载与 JSON 查询不得触发 matcher 编译"
                );
            }
        }

        // 仅匹配 LAZY_USED 与 IPUSED → 只编译这两个条目
        assert!(match_geosite_tag("LAZY_USED", "a.lazyused.example"));
        assert!(!match_geosite_tag("LAZY_USED", "other.example"));
        assert!(match_geoip_code("IPUSED", "203.0.113.5".parse().unwrap()));
        assert!(!match_geoip_code("IPUSED", "192.0.2.5".parse().unwrap()));

        {
            let g = global_geo().read().unwrap_or_else(|e| e.into_inner());
            assert!(
                g.site_entries
                    .get("LAZY_USED")
                    .unwrap()
                    .matcher
                    .get()
                    .is_some(),
                "命中过的 tag 必须已编译"
            );
            assert!(
                g.site_entries
                    .get("LAZY_UNUSED")
                    .unwrap()
                    .matcher
                    .get()
                    .is_none(),
                "未命中的 tag 不得被编译"
            );
            assert!(
                g.ip_entries.get("IPUSED").unwrap().matcher.get().is_some(),
                "命中过的 code 必须已编译"
            );
            assert!(
                g.ip_entries
                    .get("IPUNUSED")
                    .unwrap()
                    .matcher
                    .get()
                    .is_none(),
                "未命中的 code 不得被编译"
            );
        }

        // 未使用条目后续被使用时仍能正确延迟编译并匹配
        assert!(match_geosite_tag("LAZY_UNUSED", "x.lazyunused.example"));
        assert!(match_geoip_code("IPUNUSED", "192.0.2.9".parse().unwrap()));

        let _ = std::fs::remove_file(&geosite_path);
        let _ = std::fs::remove_file(&geoip_path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// 容量优化: exact/suffix 集按真实条目数预分配并收缩,
    /// 无条目的另一侧 capacity 必须为 0 (消除双倍预分配)。
    #[test]
    fn geo_site_matcher_capacity_minimal() {
        let suffix_only =
            GeoSiteMatcher::new(vec![SiteDomain::Suffix("suffix-only.example".to_string())]);
        assert_eq!(
            suffix_only.exact_set.capacity(),
            0,
            "仅 Suffix 时 exact_set 不得预分配"
        );
        assert!(suffix_only.suffix_set.capacity() >= 1);

        let exact_only =
            GeoSiteMatcher::new(vec![SiteDomain::Exact("exact-only.example".to_string())]);
        assert_eq!(
            exact_only.suffix_set.capacity(),
            0,
            "仅 Exact 时 suffix_set 不得预分配"
        );
        assert!(exact_only.exact_set.capacity() >= 1);

        let empty = GeoSiteMatcher::new(vec![]);
        assert_eq!(empty.exact_set.capacity(), 0);
        assert_eq!(empty.suffix_set.capacity(), 0);
    }
}
