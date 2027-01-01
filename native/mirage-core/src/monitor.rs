use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub static GLOBAL_UP: AtomicU64 = AtomicU64::new(0);
pub static GLOBAL_DOWN: AtomicU64 = AtomicU64::new(0);
pub static DROPPED_LOGS: AtomicU64 = AtomicU64::new(0);

pub fn add_up(bytes: u64) {
    GLOBAL_UP.fetch_add(bytes, Ordering::Relaxed);
}

pub fn add_down(bytes: u64) {
    GLOBAL_DOWN.fetch_add(bytes, Ordering::Relaxed);
}

// ── 隧道"卡死"检测 (watchdog failover 用) ────────────────────────────────
// 原理: 隧道流量 (aead 加密层) 每次读写都刷新 TUNNEL_LAST_ACTIVE。若存在活跃的
// 隧道连接 (TCP/UDP/DNS 代理) 却长时间无隧道流量 → 服务器"半死"(连接在但吞包)
// 的强信号。区别于"用户空闲"(无活跃连接时零流量是正常的, 不计卡死)。

/// 最近一次隧道流量时间戳 (unix secs, 0 = 从未)。
static TUNNEL_LAST_ACTIVE: AtomicU64 = AtomicU64::new(0);

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 隧道数据读写经过时调用 (aead 层收发路径)。
pub fn mark_tunnel_active() {
    TUNNEL_LAST_ACTIVE.store(unix_now_secs(), Ordering::Relaxed);
}

/// 距上次隧道流量的秒数。None = 从未有隧道流量 (会话刚开始, 不算卡死)。
pub fn tunnel_stall_secs() -> Option<u64> {
    let last = TUNNEL_LAST_ACTIVE.load(Ordering::Relaxed);
    if last == 0 {
        return None;
    }
    Some(unix_now_secs().saturating_sub(last))
}

/// 当前活跃的**隧道**连接数 (排除直连/拦截)。卡死判定用。
pub fn tunnel_conn_count() -> usize {
    let lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    match lock.as_ref() {
        Some(map) => map
            .values()
            .filter(|c| is_tunnel_outbound(&c.outbound))
            .count(),
        None => 0,
    }
}

/// [`active_tunnel_conn_count`] 的纯函数内核 (测试可注入连接表与当前时刻, 排除并发干扰)。
fn active_tunnel_conn_count_in(
    map: &std::collections::HashMap<u64, LiveConnection>,
    recent_window_secs: u64,
    now: u64,
) -> usize {
    map.values()
        .filter(|c| {
            is_tunnel_outbound(&c.outbound)
                && now.saturating_sub(c.last_active_sec) <= recent_window_secs
        })
        .count()
}

/// 最近窗口内**活跃**的隧道连接数 ([A1] 切网稳定): 只统计
/// [`is_tunnel_outbound`] 且最后一次 TUN 层实际收发 (见 [`mark_conn_active`])
/// 距当前不超过 `recent_window_secs` 秒的连接。后台空闲超窗的 IM 长连接
/// 不再计入「活跃卡死连接数」, 避免看门狗把「空闲但健康」误判为「半死」而重启。
pub fn active_tunnel_conn_count(recent_window_secs: u64) -> usize {
    let lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    match lock.as_ref() {
        Some(map) => active_tunnel_conn_count_in(map, recent_window_secs, unix_now_secs()),
        None => 0,
    }
}

/// 刷新指定连接的「最后活跃」时间戳 ([A1]): TUN 转发循环在实际读写到数据时调用。
/// 连接不存在 (已关闭/会话重置) 时静默忽略。
pub fn mark_conn_active(id: u64) {
    let now = unix_now_secs();
    let mut lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = lock.as_mut() {
        if let Some(c) = map.get_mut(&id) {
            c.last_active_sec = now;
        }
    }
}

/// 出站标签是否属于隧道路径 (卡死检测只统计代理隧道)。
/// 回归 [CORE-01]: 原 `contains("代理")` 永远匹配不到调用方写入的 `"PROXY"`,
/// 卡死判定的「活跃隧道连接数」恒为 0; 改为精确匹配 `"PROXY"`,
/// 同时保留对历史中文标签 `"代理"` 的兼容。
fn is_tunnel_outbound(outbound: &str) -> bool {
    outbound == "PROXY" || outbound.contains("代理")
}

// ── 流量采样 (实时速率) ────────────────────────────────────────────────────

/// 最近样本 (时间, 累计上行, 累计下行)。保留 20 个, 间隔 ≥800ms 才记 (过滤 App 高频轮询噪声)。
static RATE_SAMPLES: std::sync::Mutex<VecDeque<(std::time::Instant, u64, u64)>> =
    std::sync::Mutex::new(VecDeque::new());

/// 采样并返回 (up_total, down_total, up_rate_bps, down_rate_bps)。
/// 速率 = 最近两个样本的字节差 / 时间差。
pub fn sample() -> (u64, u64, f64, f64) {
    let now = std::time::Instant::now();
    let (up, down) = (
        GLOBAL_UP.load(Ordering::Relaxed),
        GLOBAL_DOWN.load(Ordering::Relaxed),
    );
    let mut q = RATE_SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
    let (mut up_rate, mut down_rate) = (0f64, 0f64);
    if let Some((prev_t, prev_up, prev_dn)) = q.back() {
        let dt = now.duration_since(*prev_t).as_secs_f64();
        if dt >= 0.8 {
            up_rate = (up - prev_up) as f64 / dt;
            down_rate = (down - prev_dn) as f64 / dt;
            q.push_back((now, up, down));
            while q.len() > 20 {
                q.pop_front();
            }
        }
    } else {
        q.push_back((now, up, down));
    }
    (up, down, up_rate, down_rate)
}

#[derive(Clone)]
pub struct MemoryWriter {
    tx: std::sync::mpsc::SyncSender<String>,
    buffer: Arc<Mutex<VecDeque<String>>>,
}

impl Default for MemoryWriter {
    fn default() -> Self {
        Self::new()
    }
}

const LOG_CAP: usize = 2000;

impl MemoryWriter {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel(2000);
        let buffer = Arc::new(Mutex::new(VecDeque::with_capacity(LOG_CAP)));
        let bg_buf = buffer.clone();

        std::thread::spawn(move || {
            while let Ok(s) = rx.recv() {
                let mut q = bg_buf.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() >= LOG_CAP {
                    q.pop_front();
                }
                q.push_back(s);
            }
        });

        Self { tx, buffer }
    }

    /// 追加一行到环形日志。
    pub fn write_line(&self, line: &str) {
        let mut q = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= LOG_CAP {
            q.pop_front();
        }
        q.push_back(line.to_string());
    }

    /// 非阻塞推送 (日志热路径): 不抢环形缓冲互斥锁, 直接入后台线程队列;
    /// 队列满时计数丢弃, 绝不让调用方被日志量阻塞。
    pub fn push_async(&self, line: String) {
        if line.is_empty() {
            return;
        }
        if self.tx.try_send(line).is_err() {
            DROPPED_LOGS.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn len(&self) -> usize {
        let q = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get_logs(&self) -> Vec<String> {
        let q = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        q.iter().cloned().collect()
    }

    pub fn get_logs_capped(&self, limit: usize) -> Vec<String> {
        let q = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() > limit {
            q.iter().skip(q.len() - limit).cloned().collect()
        } else {
            q.iter().cloned().collect()
        }
    }

    pub fn drain_logs(&self) -> Vec<String> {
        let mut q = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        q.drain(..).collect()
    }

    pub fn clear(&self) {
        let mut q = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        q.clear();
    }
}

impl Write for MemoryWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let s = String::from_utf8(buf.to_vec())
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        if s.trim().is_empty() {
            return Ok(buf.len());
        }

        if self.tx.try_send(s).is_err() {
            DROPPED_LOGS.fetch_add(1, Ordering::Relaxed);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 全局内存日志 (OnceLock, 替代上游 lazy_static)。
pub fn global_logger() -> &'static MemoryWriter {
    use std::sync::OnceLock;
    static LOGGER: OnceLock<MemoryWriter> = OnceLock::new();
    LOGGER.get_or_init(MemoryWriter::new)
}

/// 最近 N 条日志 (App 日志面板用，限制 150 条以避免 Android 16 Binder 525KB 大事务溢出)。
pub fn recent_logs() -> Vec<String> {
    global_logger().get_logs_capped(150)
}

/// 导出并清空待处理日志 (流式消费语义，规避 Binder 事务溢出)。
pub fn drain_recent_logs() -> Vec<String> {
    global_logger().drain_logs()
}

/// 清空全局内存日志。
pub fn clear_logs() {
    global_logger().clear();
}

/// 追加一行日志 (tracing writer 转发用)。
///
/// 走异步通道 [`MemoryWriter::push_async`]: 不抢环形缓冲锁, 空行/空串不发。
pub fn recent_logs_push(line: &str) {
    let mut s = line.to_string();
    if s.ends_with('\n') {
        s.pop();
    }
    if s.is_empty() {
        return;
    }
    global_logger().push_async(s);
}

/// 生成结构化内核诊断快照 JSON (用于一键诊断包导出与离线分析)。
pub fn get_diagnostic_snapshot_json() -> String {
    let (up, down, up_rate, down_rate) = sample();
    let tcp = crate::tun::tcp::TCP_ACTIVE.load(Ordering::Relaxed);
    let udp = crate::tun::udp::flow_count_global();
    let dns = crate::tun::dns::DNS_QUERIES.load(Ordering::Relaxed);
    let stall_secs = tunnel_stall_secs();
    let active_tunnels = tunnel_conn_count();
    let dropped_logs = DROPPED_LOGS.load(Ordering::Relaxed);
    let logs_count = global_logger().len();

    let snapshot = serde_json::json!({
        "timestamp": unix_now_secs(),
        "stats": {
            "up_total_bytes": up,
            "down_total_bytes": down,
            "up_rate_bps": up_rate,
            "down_rate_bps": down_rate,
            "active_tcp_connections": tcp,
            "active_udp_flows": udp,
            "total_dns_queries": dns,
            "active_tunnel_connections": active_tunnels,
            "tunnel_stall_secs": stall_secs
        },
        "logging": {
            "in_memory_log_count": logs_count,
            "log_buffer_capacity": LOG_CAP,
            "dropped_logs": dropped_logs
        },
        "version": {
            "core_version": env!("CARGO_PKG_VERSION"),
            // 版本单一真源 ([CORE-10]): 不得解析 Markdown 固定行号
            // (泄露构建路径且文案变更即出错)。
            "protocol_sync": crate::UPSTREAM_PROTOCOL_VERSION
        }
    });

    serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| "{}".to_string())
}

// ── 活跃连接监控 ────────────────────────────────────────────────────────────

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ConnectionRecord {
    pub id: u64,
    pub protocol: String,
    pub target: String,
    pub outbound: String,
    pub status: String,
    pub up_bytes: u64,
    pub down_bytes: u64,
    pub start_time: u64,
    pub duration_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct RecentRequestRecord {
    pub id: u64,
    pub protocol: String,     // "TCP", "UDP", "DNS"
    pub target: String,       // "api.github.com:443"
    pub resolved_ip: String,  // "140.82.112.4" or "198.18.0.2 (Fake-IP)"
    pub matched_rule: String, // "Rule: DOMAIN-SUFFIX (github.com)" or "GEOIP: CN"
    pub outbound: String,     // "PROXY" / "DIRECT" / "BLOCK"
    pub status: String,       // "Active", "Closed (200 OK)", "Closed (Timeout)"
    pub up_bytes: u64,
    pub down_bytes: u64,
    pub start_time: u64,
    pub duration_ms: u64,
    #[serde(default)]
    pub dns_ms: u32,
    #[serde(default)]
    pub connect_ms: u32,
    #[serde(default)]
    pub tls_ms: u32,
    #[serde(default)]
    pub ttfb_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
}

pub struct LiveConnection {
    pub id: u64,
    pub protocol: String,
    pub target: String,
    pub outbound: String,
    pub up_bytes: Arc<AtomicU64>,
    pub down_bytes: Arc<AtomicU64>,
    pub start_time: u64,
    /// 最后一次 TUN 层实际读写到数据的时刻 (unix secs, 建连时初始化为当前时刻)。
    /// [A1] 看门狗卡死判定据此剔除空闲超窗的 IM 长连接, 见 [`active_tunnel_conn_count`]。
    pub last_active_sec: u64,
    pub abort: Arc<tokio::sync::Notify>,
    pub source_app: Option<String>,
}

const RECENT_REQUESTS_CAP: usize = 300;
static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_CONNECTIONS: Mutex<Option<std::collections::HashMap<u64, LiveConnection>>> =
    Mutex::new(None);
static RECENT_REQUESTS: Mutex<Option<VecDeque<RecentRequestRecord>>> = Mutex::new(None);

/// 注册新连接 (兼容旧调用，无 source_app)
pub fn record_conn_start(
    protocol: &str,
    target: &str,
    resolved_ip: &str,
    matched_rule: &str,
    outbound: &str,
) -> (
    u64,
    Arc<AtomicU64>,
    Arc<AtomicU64>,
    Arc<tokio::sync::Notify>,
) {
    record_conn_start_with_app(protocol, target, resolved_ip, matched_rule, outbound, None)
}

/// 注册新连接，附带来源应用包名 (用于精准溯源与分流画像)
pub fn record_conn_start_with_app(
    protocol: &str,
    target: &str,
    resolved_ip: &str,
    matched_rule: &str,
    outbound: &str,
    source_app: Option<String>,
) -> (
    u64,
    Arc<AtomicU64>,
    Arc<AtomicU64>,
    Arc<tokio::sync::Notify>,
) {
    let id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
    let start_time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let up_bytes = Arc::new(AtomicU64::new(0));
    let down_bytes = Arc::new(AtomicU64::new(0));
    let abort = Arc::new(tokio::sync::Notify::new());

    let record = LiveConnection {
        id,
        protocol: protocol.to_string(),
        target: target.to_string(),
        outbound: outbound.to_string(),
        up_bytes: up_bytes.clone(),
        down_bytes: down_bytes.clone(),
        start_time,
        // [A1] 建连即视为一次活跃: 初始化为当前时刻 (start_time 即 unix_now_secs)。
        last_active_sec: start_time,
        abort: abort.clone(),
        source_app: source_app.clone(),
    };

    let req_item = RecentRequestRecord {
        id,
        protocol: protocol.to_string(),
        target: target.to_string(),
        resolved_ip: resolved_ip.to_string(),
        matched_rule: matched_rule.to_string(),
        outbound: outbound.to_string(),
        status: "Active".to_string(),
        up_bytes: 0,
        down_bytes: 0,
        start_time,
        duration_ms: 0,
        dns_ms: 0,
        connect_ms: 0,
        tls_ms: 0,
        ttfb_ms: 0,
        source_app,
    };

    {
        let mut lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
        let map = lock.get_or_insert_with(|| std::collections::HashMap::with_capacity(128));
        map.insert(id, record);
    }
    {
        let mut q_lock = RECENT_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        let q = q_lock.get_or_insert_with(|| VecDeque::with_capacity(RECENT_REQUESTS_CAP));
        if q.len() >= RECENT_REQUESTS_CAP {
            q.pop_back();
        }
        q.push_front(req_item);
    }

    (id, up_bytes, down_bytes, abort)
}

/// 记录连接关键阶段耗时瀑布流指标 (DNS 解析、TCP 握手/建连、TLS 协商、首字节响应 TTFB)
pub fn record_conn_timings(id: u64, dns_ms: u32, connect_ms: u32, tls_ms: u32, ttfb_ms: u32) {
    let mut q_lock = RECENT_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(q) = q_lock.as_mut() {
        if let Some(item) = q.iter_mut().find(|r| r.id == id) {
            if dns_ms > 0 {
                item.dns_ms = dns_ms;
            }
            if connect_ms > 0 {
                item.connect_ms = connect_ms;
            }
            if tls_ms > 0 {
                item.tls_ms = tls_ms;
            }
            if ttfb_ms > 0 {
                item.ttfb_ms = ttfb_ms;
            }
        }
    }
}

/// 异步回填连接的来源应用包名 (避免建连阻塞 Binder 调用)
pub fn update_conn_app(id: u64, app: String) {
    {
        let mut lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = lock.as_mut() {
            if let Some(c) = map.get_mut(&id) {
                c.source_app = Some(app.clone());
            }
        }
    }
    {
        let mut q_lock = RECENT_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(q) = q_lock.as_mut() {
            if let Some(r) = q.iter_mut().find(|r| r.id == id) {
                r.source_app = Some(app);
            }
        }
    }
}

/// 定向中断并关闭指定 ID 的活跃连接 (对齐 DELETE /connections/{id})
pub fn close_connection(id: u64) -> bool {
    let lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = lock.as_ref() {
        if let Some(c) = map.get(&id) {
            // [TUN-07/CORE-08] 用 notify_one 而非 notify_waiters: 每个 conn_abort
            // 只有单个 relay 等待者 (语义等价), 但 notify_one 在尚无 waiter 注册时
            // (建连窗口内 relay 还未进入 select!) 会持久化 1 个 permit, relay 随后
            // 进入等待时立即被取消, 彻底消除唤醒丢失; notify_waiters 无 waiter 时
            // 信号直接丢弃, 会导致 relay 挂死到自身超时。
            c.abort.notify_one();
            return true;
        }
    }
    false
}

/// 批量中断并重置所有活跃连接 (对齐 DELETE /connections)
pub fn close_all_connections() -> usize {
    let lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = lock.as_ref() {
        let count = map.len();
        for c in map.values() {
            // [TUN-07/CORE-08] 同 close_connection: notify_one 持久化 permit,
            // 消除建连窗口内的唤醒丢失 (每个 conn_abort 仅单个 relay 等待者)。
            c.abort.notify_one();
        }
        count
    } else {
        0
    }
}

/// 关闭连接：从活跃连接列表中彻底移除，并在 Recent Requests 队列中标记完成状态与精准耗时。
pub fn record_conn_close_with_duration(
    id: u64,
    up: u64,
    down: u64,
    status: &str,
    duration_ms: u64,
) {
    {
        let mut lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = lock.as_mut() {
            map.remove(&id);
        }
    }

    {
        let mut q_lock = RECENT_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(q) = q_lock.as_mut() {
            if let Some(item) = q.iter_mut().find(|r| r.id == id) {
                item.up_bytes = up;
                item.down_bytes = down;
                item.duration_ms = duration_ms;
                item.status = status.to_string();
            }
        }
    }
}

pub fn record_conn_close(id: u64, up: u64, down: u64, status: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut start_time = now;
    {
        let lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = lock.as_ref() {
            if let Some(live) = map.get(&id) {
                start_time = live.start_time;
            }
        }
    }
    let duration_ms = now.saturating_sub(start_time) * 1000;
    record_conn_close_with_duration(id, up, down, status, duration_ms);
}

#[derive(serde::Serialize)]
struct ConnectionRecordRef<'a> {
    pub id: u64,
    pub protocol: &'a str,
    pub target: &'a str,
    pub outbound: &'a str,
    pub status: &'static str,
    pub up_bytes: u64,
    pub down_bytes: u64,
    pub start_time: u64,
    pub duration_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_app: Option<&'a str>,
}

/// 获取当前所有活跃连接的实时 JSON 快照 (零拷贝借用序列化)
pub fn get_connections_json() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = lock.as_ref() {
        let mut refs: Vec<&LiveConnection> = map.values().collect();
        // 按照最新的连接排在前面
        refs.sort_by_key(|a| std::cmp::Reverse(a.id));
        let count = refs.len().min(100);
        let list: Vec<ConnectionRecordRef<'_>> = refs[..count]
            .iter()
            .map(|c| ConnectionRecordRef {
                id: c.id,
                protocol: &c.protocol,
                target: &c.target,
                outbound: &c.outbound,
                status: "已连接",
                up_bytes: c.up_bytes.load(Ordering::Relaxed),
                down_bytes: c.down_bytes.load(Ordering::Relaxed),
                start_time: c.start_time,
                duration_secs: now.saturating_sub(c.start_time),
                source_app: c.source_app.as_deref(),
            })
            .collect();
        serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string())
    } else {
        "[]".to_string()
    }
}

/// 获取 Surge 级 Recent Requests 请求流列表 (最新排前，包含已关闭与活跃请求)
pub fn get_recent_requests_json() -> String {
    let q_lock = RECENT_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(q) = q_lock.as_ref() {
        // 限制 Binder IPC 单次传输不超过 60 条最新记录，严格控制包体在 35KB 以内，杜绝 Android 16 大事务警告与 UI 阻塞
        let list: Vec<&RecentRequestRecord> = q.iter().take(60).collect();
        serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string())
    } else {
        "[]".to_string()
    }
}

/// 重置会话级监控与度量状态 (VPN 启动/停止时调用，杜绝跨会话幽灵连接残留导致 watchdog 误判)
pub fn reset_session() {
    {
        let mut lock = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = lock.as_mut() {
            map.clear();
        }
    }
    {
        let mut q_lock = RECENT_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(q) = q_lock.as_mut() {
            q.clear();
        }
    }
    TUNNEL_LAST_ACTIVE.store(0, Ordering::Relaxed);
    {
        let mut q = RATE_SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
        q.clear();
    }
    tracing::info!("[Monitor] 会话级状态已重置 (活跃连接、隧道活跃时间戳、速率采样)");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// recent_logs_push 经异步通道最终写入环形缓冲, 且热路径不阻塞:
    /// 一次性推送超过通道容量 (2000) 的行也必须立即返回 (满则计数丢弃)。
    #[test]
    fn recent_logs_push_is_async_and_non_blocking() {
        let start = std::time::Instant::now();
        for i in 0..5000 {
            recent_logs_push(&format!("mirage-p0-bench-{i}"));
        }
        recent_logs_push(""); // 空串直接跳过, 不入队
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "日志推送必须非阻塞, 实测 {:?}",
            start.elapsed()
        );

        // 异步通道最终写入环形缓冲: 重复推标记行 (通道满时被丢弃则下轮重试),
        // 直到它出现在环形缓冲尾部。同时验证尾部 `\n` 被剥离 (存的是原始内容)。
        let marker = "mirage-p0-marker";
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut found = false;
        while std::time::Instant::now() < deadline {
            recent_logs_push(&format!("{marker}\n"));
            if global_logger().get_logs().iter().any(|l| l == marker) {
                found = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(found, "recent_logs_push 未在超时内经异步通道写入环形缓冲");
    }

    /// 回归 [TUN-07/CORE-08]: close_connection 必须在 relay 尚未进入 select!
    /// 等待的建连窗口内也不丢唤醒 —— notify_one 在无 waiter 时持久化 1 个 permit,
    /// 先关闭、随后才轮询 notified() 必须立即就绪 (旧 notify_waiters 无 waiter
    /// 时信号直接丢弃, relay 会挂死到自身超时)。
    #[tokio::test]
    async fn close_connection_wakes_waiter_registered_after_close() {
        let (cid, _up, _down, abort) =
            record_conn_start("TCP", "example.com:443", "198.51.100.1", "Rule", "PROXY");

        // 先关闭: 此刻 relay 任务还没注册任何 waiter (模拟建连窗口)。
        assert!(close_connection(cid), "刚注册的连接应可被关闭");

        // 随后才进入等待: 持久化的 permit 必须让 notified() 立即就绪, 不得挂死。
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), abort.notified()).await;
        assert!(
            result.is_ok(),
            "close_connection 的唤醒信号不得在建连窗口丢失"
        );

        // 清理连接表残留, 避免影响其他测试的计数断言。
        record_conn_close_with_duration(cid, 0, 0, "TestClosed", 0);
    }

    /// 回归 [TUN-07/CORE-08]: close_all_connections 同样对尚未注册 waiter 的
    /// 连接持久化唤醒信号 (每条连接各自一个 permit, 互不串扰)。
    #[tokio::test]
    async fn close_all_connections_wakes_waiters_registered_after_close() {
        let (cid1, _, _, abort1) =
            record_conn_start("TCP", "example.com:443", "198.51.100.1", "Rule", "PROXY");
        let (cid2, _, _, abort2) =
            record_conn_start("UDP", "example.com:53", "198.51.100.2", "Rule", "PROXY");

        // 在两条连接的 relay 都尚未进入等待前批量切断。
        let count = close_all_connections();
        assert!(count >= 2, "应包含刚注册的 2 条连接");

        for abort in [abort1, abort2] {
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(2), abort.notified()).await;
            assert!(
                result.is_ok(),
                "close_all_connections 的唤醒信号不得在建连窗口丢失"
            );
        }

        record_conn_close_with_duration(cid1, 0, 0, "TestClosed", 0);
        record_conn_close_with_duration(cid2, 0, 0, "TestClosed", 0);
    }

    /// 回归 [CORE-01]: `tunnel_conn_count()` 统计 `"PROXY"` (及历史 `"代理"`) 连接,
    /// 排除 `"DIRECT"` / `"BLOCK"`。
    /// 测试全程持有连接表锁, 排除同进程其他测试并发写入的干扰 (确定性)。
    #[test]
    fn tunnel_conn_count_counts_proxy_only() {
        let mut guard = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
        let map = guard.get_or_insert_with(std::collections::HashMap::new);
        let count_tunnel = |m: &std::collections::HashMap<u64, LiveConnection>| {
            m.values()
                .filter(|c| is_tunnel_outbound(&c.outbound))
                .count()
        };
        let before = count_tunnel(map);

        // 直接写入连接表 (避免走会再次抢同一把锁的 record_conn_start)。
        let mut ids = Vec::new();
        for (i, outbound) in ["PROXY", "代理", "DIRECT", "BLOCK"].iter().enumerate() {
            let id = u64::MAX - 1000 + i as u64;
            ids.push(id);
            map.insert(
                id,
                LiveConnection {
                    id,
                    protocol: "TCP".to_string(),
                    target: "example.com:443".to_string(),
                    outbound: (*outbound).to_string(),
                    up_bytes: Arc::new(AtomicU64::new(0)),
                    down_bytes: Arc::new(AtomicU64::new(0)),
                    start_time: 0,
                    last_active_sec: 0,
                    abort: Arc::new(tokio::sync::Notify::new()),
                    source_app: None,
                },
            );
        }
        assert_eq!(
            count_tunnel(map),
            before + 2,
            "PROXY 与历史 '代理' 标签应计入, DIRECT / BLOCK 应排除"
        );

        for id in ids {
            map.remove(&id);
        }
        assert_eq!(count_tunnel(map), before, "清理后计数应复原");
    }

    /// 回归 [A1]: 活跃窗口语义纯函数测试 —— 空闲超窗 (> 90s) 的 IM 长连接不计入
    /// 活跃隧道连接数, 联合 `tunnel_stalled` 不触发看门狗; 近期有上行活跃
    /// (计入窗口) 但下行 AEAD 静默超阈值时仍准确判为半死。
    /// 全程使用本地连接表 + 注入时刻, 不受并发测试干扰。
    #[test]
    fn active_tunnel_conn_window_idle_vs_active() {
        let now = unix_now_secs();
        let mut map = std::collections::HashMap::new();
        let mk = |id: u64, outbound: &str, last_active: u64| LiveConnection {
            id,
            protocol: "TCP".to_string(),
            target: "im.example.com:443".to_string(),
            outbound: outbound.to_string(),
            up_bytes: Arc::new(AtomicU64::new(0)),
            down_bytes: Arc::new(AtomicU64::new(0)),
            start_time: now.saturating_sub(600),
            last_active_sec: last_active,
            abort: Arc::new(tokio::sync::Notify::new()),
            source_app: None,
        };

        // 场景①: IM 长连接后台空闲 120s (> 90s 窗口), 下行 AEAD 已静默 45s。
        map.insert(1, mk(1, "PROXY", now.saturating_sub(120)));
        assert_eq!(
            active_tunnel_conn_count_in(&map, 90, now),
            0,
            "空闲超窗连接不得计入活跃数"
        );
        // → 活跃连接数 0: 即使下行静默 45s 也不判卡死 (不再误触发看门狗重启)。
        assert!(
            !crate::engine::tunnel_stalled(
                active_tunnel_conn_count_in(&map, 90, now),
                Some(45),
                crate::engine::TUNNEL_STALL_SEC
            ),
            "空闲超窗 IM 连接不得判为隧道卡死"
        );

        // 边界: 恰好空闲 90s (== 窗口) 仍计入 (<= 窗口语义)。
        map.insert(2, mk(2, "PROXY", now.saturating_sub(90)));
        assert_eq!(active_tunnel_conn_count_in(&map, 90, now), 1);
        map.remove(&2);

        // 场景②: 10s 前有上行实际发包 (计入活跃), 但下行 AEAD 已静默 35s (>= 30s 阈值)。
        map.insert(3, mk(3, "PROXY", now.saturating_sub(10)));
        assert_eq!(active_tunnel_conn_count_in(&map, 90, now), 1);
        // → 连接存在 + 下行 AEAD 静默超阈值: 半死判定必须成立。
        assert!(
            crate::engine::tunnel_stalled(
                active_tunnel_conn_count_in(&map, 90, now),
                Some(35),
                crate::engine::TUNNEL_STALL_SEC
            ),
            "近期活跃但下行静默超阈值仍须判为卡死"
        );

        // 直连连接即使窗口内活跃也不计入隧道路径。
        map.insert(4, mk(4, "DIRECT", now));
        assert_eq!(
            active_tunnel_conn_count_in(&map, 90, now),
            1,
            "DIRECT 不得计入活跃隧道连接数"
        );
    }

    /// 回归 [A1]: `mark_conn_active` 必须把指定连接的 `last_active_sec` 刷新到当前时刻
    /// (TUN 转发循环实际读写到数据时调用)。同进程其他测试可能经
    /// `Engine::new` → `reset_session` 并发清空连接表, 采用「消失即重试」排除误伤
    /// (与 `new_for_probe_does_not_reset_monitor_session` 同法)。
    #[test]
    fn mark_conn_active_updates_last_active() {
        for _ in 0..10 {
            let (cid, _, _, _) = record_conn_start(
                "TCP",
                "push.example.com:443",
                "198.51.100.2",
                "Rule",
                "PROXY",
            );
            {
                let mut guard = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(map) = guard.as_mut() {
                    if let Some(c) = map.get_mut(&cid) {
                        c.last_active_sec = 1; // 模拟长期空闲
                    }
                }
            }
            mark_conn_active(cid);
            let updated = {
                let guard = ACTIVE_CONNECTIONS.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .as_ref()
                    .and_then(|m| m.get(&cid))
                    .is_some_and(|c| c.last_active_sec > 1)
            };
            record_conn_close_with_duration(cid, 0, 0, "TestClosed", 0);
            if updated {
                return;
            }
            // 连接被并发 reset_session 清掉 (未经过本函数刷新) → 重试。
        }
        panic!("mark_conn_active 未能刷新最后活跃时间戳 (连接持续被并发清空)");
    }

    /// 回归 [CORE-01]: 出站标签谓词本身的行为 (精确匹配 "PROXY" + 兼容历史 "代理")。
    #[test]
    fn tunnel_outbound_predicate_behavior() {
        assert!(is_tunnel_outbound("PROXY"));
        assert!(is_tunnel_outbound("代理"));
        assert!(!is_tunnel_outbound("DIRECT"));
        assert!(!is_tunnel_outbound("BLOCK"));
        assert!(!is_tunnel_outbound(""));
    }

    /// 回归 [CORE-10]: 诊断快照的 `protocol_sync` 必须来自版本单一真源
    /// `UPSTREAM_PROTOCOL_VERSION`, 且不得泄露构建路径 (`/opt/`)。
    #[test]
    fn diagnostic_snapshot_protocol_sync_from_version_source() {
        let json = get_diagnostic_snapshot_json();
        let v: serde_json::Value = serde_json::from_str(&json).expect("诊断快照应为合法 JSON");
        assert_eq!(
            v["version"]["protocol_sync"].as_str(),
            Some(crate::UPSTREAM_PROTOCOL_VERSION),
            "protocol_sync 必须等于 UPSTREAM_PROTOCOL_VERSION"
        );
        assert!(
            !json.contains("/opt/"),
            "诊断快照不得泄露构建路径 (PROTOCOL_SYNC Markdown 解析已移除)"
        );
    }
}
