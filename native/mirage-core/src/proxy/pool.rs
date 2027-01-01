use crate::crypto::aead::{create_crypto_pair, create_crypto_pair_pfs, CryptoReader, CryptoWriter};
use crate::proxy::outbound::{Address, OutboundNode};
use crate::proxy::tunnel::{Tunnel, TunnelRead, TunnelWrite};
use anyhow::Result;
use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::sync::RwLock;
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;
use tracing::{debug, error, info};

pub struct PoolConfig {
    pub server_host: String,
    pub server_port: u16,
    pub password: String,
    pub camouflage_host: String,
    pub pool_size: usize,
    /// 链式代理: 有则本 Mirage 隧道对 server 的连接经此出站拨号 (Mirage-over-X), 而非物理 TCP。
    /// OutboundManager 构建时解析 config 的 `underlying` tag 注入。None = 直连 (默认)。
    pub underlying: Option<Arc<OutboundNode>>,
    /// 前向保密: 握手做一次性 X25519 ECDH (见 crypto::pfs)。须与服务端 pfs 同开。默认 false。
    pub pfs: bool,
}

/**
 * [Brutal 拥塞控制状态机]
 * 维护每个节点出站连接的动态拥塞控制参数。
 * 它根据 eBPF 提取的 TCP RTT 和丢包情况动态调节传输速率（BDP 算法）。
 */
pub struct BrutalState {
    pub configured_rate: Option<u64>,
    pub current_rate: Arc<std::sync::atomic::AtomicU64>, // 当前动态调整的发送速率
    pub base_rtt: Option<u64>,                           // 连接池基准 RTT (测得的最快延迟)
    pub active_fds: Arc<std::sync::Mutex<std::collections::HashSet<i32>>>, // 正在传输数据的套接字文件描述符集合
}

/**
 * [活跃连接守卫 (RAII Guard)]
 * 用于自动管理 active_fds 集合的生命周期。
 * 创建时外部将其 FD 加入集合；当作用域结束（Guard 销毁）时，利用 Drop trait 自动将 FD 移出集合。
 * 这是防止死 FD 泄漏并干扰拥塞控制算法的核心安全机制。
 */
pub struct ActiveFdGuard {
    state: Arc<BrutalState>,
    fd: i32,
}

impl Drop for ActiveFdGuard {
    fn drop(&mut self) {
        if let Ok(mut lock) = self.state.active_fds.lock() {
            lock.remove(&self.fd);
        }
    }
}

/// 标识上游握手/认证类失败 (区别于普通物理网络 IO 错误)。
/// 用于 WarmPool 限制连续认证失败时的后台高频重试耗电。
#[derive(Debug)]
pub struct AuthFailure(pub String);

impl std::fmt::Display for AuthFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for AuthFailure {}

pub const AUTH_PAUSE_DURATION: Duration = Duration::from_secs(90); // [A4] 5 分钟 → 90s, 配合低频自愈探针去死锁
pub const AUTH_FAILURES_THRESHOLD: u32 = 5;
/// [A4] 熔断期低频自愈探针门控间隔: 暂停期间每 30s 放行 1 次单并发 on-demand 探测,
/// 成功即解除熔断, 避免错误凭据被高频捶打的同时不会把冷池锁死到超时。
pub const AUTH_PAUSE_PROBE_INTERVAL: Duration = Duration::from_secs(30);
/// [C1] 空闲停建闸口: 池内连续 [`POOL_IDLE_PAUSE_SECS`] 无任何 `get()` 流量
/// (息屏/夜间闲置) 时暂停后台 builder 预热, 避免整晚每 25s 轮换握手耗电;
/// `get()` 到达即刷新 `last_active_ms` 并 `demand_notify` 唤醒 builder 恢复补货。
pub const POOL_IDLE_PAUSE_SECS: u64 = 900;
/// [C1] 低流量窗口 gets 阈值 (N-1): 5s 窗口内 `total_gets < 此值` 且无等待
/// → 视为低流量, `decide_new_target` 的 floor 降为 [`LOW_TRAFFIC_FLOOR`]。
const LOW_TRAFFIC_GETS: u64 = 4;
/// [C1] 低流量档 floor (N-1): 少养 idle 隧道 (每条都是周期性握手 + 内存),
/// 有流量/突发时再抬回原有弹性 floor 防突发 wait-build 卡顿。
const LOW_TRAFFIC_FLOOR: usize = 2;

/// 认证失败暂停状态跟踪器 (可注入时间进行纯逻辑测试)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthPauseTracker {
    pub consecutive_auth_failures: u32,
    pub paused_at: Option<Instant>,
    /// [A4] 最近一次自愈探针的放行/失败时刻 (仅熔断期有意义)。
    last_probe_at: Option<Instant>,
}

impl Default for AuthPauseTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthPauseTracker {
    pub const fn new() -> Self {
        Self {
            consecutive_auth_failures: 0,
            paused_at: None,
            last_probe_at: None,
        }
    }

    /// 记录一次认证失败。
    /// 若连续认证失败达到阈值 (>= 5 次) 且未处于暂停中，进入暂停状态并返回 true (表示在此次调用中刚触发暂停)。
    pub fn record_auth_failure(&mut self, now: Instant) -> bool {
        self.consecutive_auth_failures += 1;
        if self.consecutive_auth_failures >= AUTH_FAILURES_THRESHOLD && self.paused_at.is_none() {
            self.paused_at = Some(now);
            true
        } else {
            false
        }
    }

    /// 记录一次非认证失败：清零连续认证失败计数 (非认证错误中断连续序列)。
    pub fn record_non_auth_failure(&mut self) {
        self.consecutive_auth_failures = 0;
    }

    /// 记录成功建连：清零计数并解除暂停。若此前处于暂停中，返回 true。
    pub fn record_success(&mut self) -> bool {
        self.consecutive_auth_failures = 0;
        self.last_probe_at = None;
        self.paused_at.take().is_some()
    }

    /// purge_idle 触发：清零计数并解除暂停。若此前处于暂停中，返回 true。
    pub fn purge(&mut self) -> bool {
        self.consecutive_auth_failures = 0;
        self.last_probe_at = None;
        self.paused_at.take().is_some()
    }

    /// 检查并推进暂停状态。若暂停已满 [`AUTH_PAUSE_DURATION`] 则自动解除并清零计数。
    /// 返回 `(is_paused, just_expired)`。
    pub fn check_paused(&mut self, now: Instant) -> (bool, bool) {
        if let Some(t) = self.paused_at {
            if now.saturating_duration_since(t) >= AUTH_PAUSE_DURATION {
                self.paused_at = None;
                self.consecutive_auth_failures = 0;
                self.last_probe_at = None;
                (false, true)
            } else {
                (true, false)
            }
        } else {
            (false, false)
        }
    }

    /// 查询当前是否处于暂停中
    pub fn is_paused(&self, now: Instant) -> bool {
        if let Some(t) = self.paused_at {
            now.saturating_duration_since(t) < AUTH_PAUSE_DURATION
        } else {
            false
        }
    }

    /// [A4] 熔断期低频自愈探针门控: 暂停期间每 [`AUTH_PAUSE_PROBE_INTERVAL`] (30s)
    /// 至多放行 1 次 on-demand 探测; 放行时即记录本次探针时刻 (并发调用被门控
    /// 天然串行化, 保证「单并发」)。未暂停 / 窗口内已探测过 → false。
    pub fn should_allow_probe(&mut self, now: Instant) -> bool {
        if !self.is_paused(now) {
            return false;
        }
        match self.last_probe_at {
            Some(t) if now.saturating_duration_since(t) < AUTH_PAUSE_PROBE_INTERVAL => false,
            _ => {
                self.last_probe_at = Some(now);
                true
            }
        }
    }

    /// [A4] 记录一次探测失败完成时刻: 下一次探测自该时刻起再等满一个门控间隔
    /// (探测成功走 [`Self::record_success`] 直接解除熔断, 无需记录)。
    pub fn record_probe_failure(&mut self, now: Instant) {
        self.last_probe_at = Some(now);
    }
}

/// 计算建连失败后的指数退避时间:
/// `base = 500ms * 2^(failures - 1)`, 上限 60s, 加 ±20% 抖动 (fastrand)。
/// failures = 0 时返回 Duration::ZERO。
pub fn builder_backoff(failures: u32) -> Duration {
    if failures == 0 {
        return Duration::ZERO;
    }
    let shift = (failures - 1).min(10);
    let base_ms = (500u64.saturating_mul(1u64 << shift)).min(60_000);
    let jitter_min = base_ms * 80 / 100;
    let jitter_max = base_ms * 120 / 100;
    Duration::from_millis(fastrand::u64(jitter_min..=jitter_max))
}

/// 连续建连失败日志限频 (对齐上游 v0.16.1):
/// 第 1 次 ERROR, 2 的幂次 (2/4/8/16...) WARN, 其余 DEBUG。
pub(crate) fn failure_log_level(consecutive_failures: u32) -> tracing::Level {
    if consecutive_failures <= 1 {
        tracing::Level::ERROR
    } else if consecutive_failures.is_power_of_two() {
        tracing::Level::WARN
    } else {
        tracing::Level::DEBUG
    }
}

#[derive(Debug)]
pub struct PoolStats {
    pub latency_samples: VecDeque<u64>,
    pub consecutive_failures: u32,
    pub consecutive_auth_failures: u32,
    pub auth_tracker: AuthPauseTracker,
    pub last_sample_time: Option<Instant>,
    pub last_failure_time: Option<Instant>,
    /// 本会话是否曾成功建连过 (凭据已验证)。
    /// 从未成功过的冷池保留 5 次触发 auth_pause 的错误凭据保护;
    /// 曾成功的活池偶发解密失败按普通网络失败处理, 不冻结补池。
    pub has_ever_succeeded: bool,
}

impl Default for PoolStats {
    fn default() -> Self {
        Self::new()
    }
}

impl PoolStats {
    pub fn new() -> Self {
        Self {
            latency_samples: VecDeque::with_capacity(10),
            consecutive_failures: 0,
            consecutive_auth_failures: 0,
            auth_tracker: AuthPauseTracker::new(),
            last_sample_time: None,
            last_failure_time: None,
            has_ever_succeeded: false,
        }
    }

    pub fn record_latency(&mut self, ms: u64) -> bool {
        if self.latency_samples.len() == 10 {
            self.latency_samples.pop_front();
        }
        self.latency_samples.push_back(ms);
        self.last_sample_time = Some(Instant::now());
        self.last_failure_time = None;
        self.has_ever_succeeded = true;
        self.consecutive_failures = 0;
        let unpaused = self.auth_tracker.record_success();
        self.consecutive_auth_failures = self.auth_tracker.consecutive_auth_failures;
        unpaused
    }

    pub fn record_failure(&mut self) {
        self.record_failure_typed(false);
    }

    pub fn record_failure_typed(&mut self, is_auth: bool) -> bool {
        self.consecutive_failures += 1;
        self.last_failure_time = Some(Instant::now());
        // 仅认证类失败且本池从未成功过 (冷池) 才计入 auth_tracker:
        // 已验证凭据的活池偶发解密失败多为 5G 分段/丢包触发服务端回落伪装站,
        // 走普通失败路径 (递增 consecutive_failures → 普通退避 + 需求唤醒),
        // 绝不冻结补池 ([A4]: 熔断已收敛至 90s + 30s 自愈探针)。
        let just_paused = if is_auth && !self.has_ever_succeeded {
            self.auth_tracker.record_auth_failure(Instant::now())
        } else {
            self.auth_tracker.record_non_auth_failure();
            false
        };
        self.consecutive_auth_failures = self.auth_tracker.consecutive_auth_failures;
        just_paused
    }

    pub fn purge_auth_pause(&mut self) -> bool {
        let unpaused = self.auth_tracker.purge();
        self.consecutive_auth_failures = self.auth_tracker.consecutive_auth_failures;
        unpaused
    }

    pub fn check_auth_pause(&mut self, now: Instant) -> (bool, bool) {
        let (paused, expired) = self.auth_tracker.check_paused(now);
        self.consecutive_auth_failures = self.auth_tracker.consecutive_auth_failures;
        (paused, expired)
    }

    pub fn is_auth_paused(&self, now: Instant) -> bool {
        self.auth_tracker.is_paused(now)
    }

    pub fn latency_ms(&self) -> Option<u64> {
        if self.latency_samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<u64> = self.latency_samples.iter().copied().collect();
        sorted.sort_unstable();
        Some(sorted[sorted.len() / 2])
    }

    pub fn is_healthy(&self) -> bool {
        self.consecutive_failures < 3
    }
}

/// WarmPool 反馈式弹性算法的运行时指标 (v0.4.2+).
///
/// 替代旧的 `RPS * 3 + 2` 开环算法. 每 5 秒由 Manager task 读取并归零,
/// 根据 (wait_ratio, expired/total_gets) 做 AIAD 调节. 详见 decide_new_target.
pub struct PoolMetrics {
    /// pool.get() 等待 > 50ms 才拿到 tunnel 的次数. 反映"供给不足"压力.
    pub wait_events: AtomicU64,
    /// pool.get() 总调用数 (周期内).
    pub total_gets: AtomicU64,
    /// Sweeper 在 max_age 到期前没被 get 用过的 tunnel 数. 反映"建多了没人用".
    pub expired_unused: AtomicU64,
}

impl PoolMetrics {
    fn new() -> Self {
        Self {
            wait_events: AtomicU64::new(0),
            total_gets: AtomicU64::new(0),
            expired_unused: AtomicU64::new(0),
        }
    }
}

/// 反馈式 target 决策 — 纯函数, 便于单元测试.
///
/// AIAD (additive increase, additive decrease) 控制:
/// - 上一周期有 > 20% 的 get 经历过 50ms+ 等待 → target 加 20% (最少 +1)
/// - 上一周期 0 个 wait_event AND 过期未用 ≥ 一半使用数 → target 减 1
/// - 否则维持
///
/// 不做硬裁剪 (旧版 q.len() > target+2 那段已删), target 只控制 builder 建货
/// 节奏, queue 自然在 max_age 到期被 sweeper 收掉.
/// WarmPool 缩容底线. 突发 N 并发请求时 pool 至少要有 N 条常温 tunnel,
/// 否则 N-target 条会 wait build (770-2000ms 每条), 用户感受"卡顿".
///
/// alpha.10 之前是 2, 实测浏览器 YouTube 突发经常 6 并发, 66% wait.
/// 提到 10 = 常见浏览器并发上限, 突发时立刻各分 1 条 tunnel 无 wait.
///
/// [C1] 起 floor 不再写死 `(max_size/2).max(2)`: 低流量/空闲周期
/// (`wait_events == 0 && total_gets < 4`) 动态降到 [`LOW_TRAFFIC_FLOOR`],
/// 允许 idle 隧道逐周期缩容 (每周期 -1) 降低整晚握手耗电;
/// 活跃流量/突发 (有等待或 `total_gets >= 4`) 保持原有弹性 floor,
/// `wait_ratio > 0.2` 高水位立即抬升逻辑不变。
pub(crate) fn decide_new_target(
    cur_target: usize,
    wait_events: u64,
    total_gets: u64,
    expired_unused: u64,
    max_size: usize,
) -> usize {
    let wait_ratio = if total_gets == 0 {
        0.0
    } else {
        wait_events as f64 / total_gets as f64
    };
    // [C1] 动态 floor: 低流量/空闲 → 2 (pool_size 不足时自动降为 max_size,
    // 避免池子永远缩不动); 活跃流量/突发 → 原有弹性 floor。
    let floor = if wait_events == 0 && total_gets < LOW_TRAFFIC_GETS {
        LOW_TRAFFIC_FLOOR.min(max_size)
    } else {
        (max_size / 2).max(2).min(max_size)
    };

    if wait_ratio > 0.2 && cur_target < max_size {
        let increment = (cur_target / 5).max(1);
        (cur_target + increment).min(max_size)
    } else if wait_ratio == 0.0 && expired_unused >= total_gets / 2 && cur_target > floor {
        cur_target - 1
    } else {
        cur_target.max(floor).min(max_size)
    }
}

/// [C1] 停建判定 (纯函数, 便于单测): 距最近一次 `get()` 活跃达到
/// [`POOL_IDLE_PAUSE_SECS`] 返回 true, builder 进入停建态
/// (只监听 shutdown/demand 唤醒与 5s 低频复查, 不发起新握手)。
/// `last_active_ms` / `now_ms` 均为相对 `WarmPool::created_at` 的毫秒数。
pub(crate) fn is_pool_idle_paused(last_active_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_active_ms) >= POOL_IDLE_PAUSE_SECS.saturating_mul(1_000)
}

#[cfg(test)]
mod stale_handle_tests {
    use super::*;

    /// 为什么「在 RunState 里留 Arc<Engine> 快照」是致命的 (2026-11-05 真机实测):
    /// `WarmPool::shutdown` 只置 shutdown 标志并清空空闲队列, **不动 stats**。
    /// 而健康判据是 `consecutive_failures < 3`, 唯一的归零路径是 `record_latency`
    /// (一次成功建连)。已关停的池不会再有任何成功 → 计数永久冻结在 >= 3 →
    /// 任何持有旧引擎快照的调用方 (`isHealthy()` / 看门狗) 从此恒读 false,
    /// 节点热切换成功后 2 个巡检周期必然误判, 多做一次无谓的整核重启。
    #[test]
    fn a_dead_pool_can_never_regain_health() {
        let mut st = PoolStats::new();
        assert!(st.is_healthy(), "新池应判健康");

        // 上游挂掉: 连续建连失败累计到阈值
        for _ in 0..3 {
            st.record_failure();
        }
        assert!(!st.is_healthy(), "连续 3 次失败后应判不健康");

        // shutdown 不碰 stats, 所以这里模拟的「关停后」状态与上面完全一致;
        // 再多失败也只是让计数继续增长, 永远回不到健康。
        st.record_failure();
        assert!(!st.is_healthy());
        assert!(
            st.consecutive_failures >= 3,
            "已关停池的失败计数不会自愈, 实际 {}",
            st.consecutive_failures
        );
    }

    /// 归零的唯一出路: 一次成功建连。活引擎能走到这里, 死引擎永远走不到。
    #[test]
    fn only_a_successful_dial_clears_the_failure_counter() {
        let mut st = PoolStats::new();
        for _ in 0..5 {
            st.record_failure();
        }
        assert!(!st.is_healthy());

        st.record_latency(42);
        assert_eq!(st.consecutive_failures, 0);
        assert!(st.is_healthy(), "一次成功建连后应恢复健康");
    }

    /// 冷池 (从未成功过) vs 活池 (凭据已验证) 的认证暂停语义:
    /// 冷池连续 5 次认证失败仍触发 90s auth_pause (保留错误凭据保护);
    /// 活池一次成功建连后, 偶发的 TIME_SYNC 解密失败 (5G 分段/丢包触发
    /// 服务端回落伪装站所致) 绝不计入 auth 暂停, 只走普通失败退避。
    #[test]
    fn validated_pool_does_not_auth_pause_on_transient_decrypt_failure() {
        // 冷池: has_ever_succeeded == false, 连续 5 次认证失败触发暂停
        let mut cold = PoolStats::new();
        assert!(!cold.has_ever_succeeded);
        for _ in 0..5 {
            cold.record_failure_typed(true);
        }
        assert!(cold.is_auth_paused(Instant::now()));

        // 活池: 一次成功建连后凭据已验证, 再连续 6 次偶发"认证"失败
        // 绝不触发 auth_pause, 仅递增普通失败计数
        let mut live = PoolStats::new();
        live.record_latency(50);
        assert!(live.has_ever_succeeded);
        for _ in 0..6 {
            live.record_failure_typed(true);
        }
        assert!(!live.is_auth_paused(Instant::now()));
        assert_eq!(live.consecutive_failures, 6);
    }
}

#[cfg(test)]
mod feedback_tests {
    use super::*;

    #[test]
    fn idle_at_floor_stays() {
        // [C1] 动态 floor: 低流量空闲 (gets=0 < 4 且无等待) 时 floor 降为 2,
        // 高 target 逐周期 -1 向 floor=2 缩容 (原 max_size/2=16 floor 下会保持 16)。
        assert_eq!(decide_new_target(16, 0, 0, 0, 32), 15);
        // 已到 floor=2: 不再缩。
        assert_eq!(decide_new_target(2, 0, 0, 0, 4), 2);
    }

    /// [C1] 低流量缩容: 窗口内 gets < 4 且无等待 → floor=2,
    /// 可缩穿原有 max_size/2 弹性 floor, 减少 idle 隧道整晚握手耗电。
    #[test]
    fn low_traffic_shrinks_to_low_floor() {
        assert_eq!(decide_new_target(10, 0, 0, 0, 50), 9);
        assert_eq!(decide_new_target(3, 0, 0, 0, 50), 2);
        assert_eq!(decide_new_target(2, 0, 0, 0, 50), 2, "已到 floor=2 不再缩");
        // pool_size 不足: floor 自动降为 max_size, 避免池子永远缩不动。
        assert_eq!(decide_new_target(2, 0, 0, 0, 1), 1);
    }

    /// [C1] 活跃流量/突发: gets >= 4 或有等待 → 非低流量,
    /// 保持原有弹性 floor 与 wait_ratio > 0.2 高水位立即抬升。
    #[test]
    fn active_traffic_keeps_elastic_floor_and_high_water() {
        // 高水位保护不变: wait_ratio > 0.2 立即向 max_size 抬升。
        assert_eq!(decide_new_target(40, 10, 20, 0, 50), 48);
        // 活跃流量无等待: 只缩到原有 floor=(max_size/2).max(2)=25, 不降到 2。
        assert_eq!(decide_new_target(30, 0, 10, 5, 50), 29);
        assert_eq!(
            decide_new_target(25, 0, 10, 5, 50),
            25,
            "已到原有 floor=25 不再缩"
        );
    }

    /// [C1] 停建闸口纯函数: 距活跃 >= 900s 停建; 刷新活跃后立即恢复。
    #[test]
    fn idle_pause_gate_threshold() {
        assert!(!is_pool_idle_paused(0, 899_999), "差 1s 到阈值不应停建");
        assert!(is_pool_idle_paused(0, 900_000), "满 900s 应停建");
        assert!(is_pool_idle_paused(1_000, 901_000));
        // 刷新活跃即解除停建 (get() 把 last_active 刷到当前时刻的语义):
        let now = 900_000;
        assert!(is_pool_idle_paused(0, now), "刷新前应处于停建态");
        assert!(
            !is_pool_idle_paused(now, now),
            "把活跃刷到当前时刻后应立即解除停建"
        );
        // 时间戳回绕/溢出保护: saturating_sub 不得下溢 panic。
        assert!(!is_pool_idle_paused(u64::MAX, 0));
    }

    #[test]
    fn pressure_scales_up() {
        assert_eq!(decide_new_target(5, 3, 10, 0, 50), 6);
        assert_eq!(decide_new_target(10, 3, 10, 0, 50), 12);
    }

    #[test]
    fn pressure_clamped_by_max() {
        assert_eq!(decide_new_target(50, 5, 10, 0, 50), 50);
        assert_eq!(decide_new_target(48, 5, 10, 0, 50), 50);
    }

    #[tokio::test]
    async fn hot_reload_pool_size() {
        let cfg = Arc::new(PoolConfig {
            server_host: "127.0.0.1".to_string(),
            server_port: 8443,
            password: "test".to_string(),
            camouflage_host: "example.com".to_string(),
            pool_size: 8,
            underlying: None,
            pfs: false,
        });
        let bs = Arc::new(BrutalState {
            configured_rate: None,
            current_rate: Arc::new(AtomicU64::new(0)),
            base_rtt: None,
            active_fds: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        });
        let pool = WarmPool::new(cfg, bs);
        assert_eq!(pool.get_pool_size(), 8);

        pool.set_pool_size(32);
        assert_eq!(pool.get_pool_size(), 32);

        pool.set_pool_size(4);
        assert_eq!(pool.get_pool_size(), 4);
    }

    #[tokio::test]
    async fn warm_pool_shutdown_stops_cleanly() {
        let cfg = Arc::new(PoolConfig {
            server_host: "127.0.0.1".to_string(),
            server_port: 8443,
            password: "test".to_string(),
            camouflage_host: "example.com".to_string(),
            pool_size: 4,
            underlying: None,
            pfs: false,
        });
        let bs = Arc::new(BrutalState {
            configured_rate: None,
            current_rate: Arc::new(AtomicU64::new(0)),
            base_rtt: None,
            active_fds: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        });
        let pool = WarmPool::new(cfg, bs);
        assert!(!pool.shutdown.load(Ordering::Relaxed));

        pool.shutdown();
        assert!(pool.shutdown.load(Ordering::Relaxed));
        assert_eq!(pool.queue.lock().await.len(), 0);
    }

    #[test]
    fn test_builder_backoff() {
        // failures = 0 为 0
        assert_eq!(builder_backoff(0), Duration::ZERO);

        // 单调性: ±20% 抖动下相邻失败等级区间严格不重叠, 故单调递增
        for _ in 0..100 {
            for f in 1..=7 {
                let d1 = builder_backoff(f);
                let d2 = builder_backoff(f + 1);
                assert!(d1 < d2, "f={f} expected {d1:?} < {d2:?}");
            }
        }

        // 上限: base 最大 60s, +20% 抖动后最大不超过 72s
        for f in [8, 10, 50, 100] {
            let d = builder_backoff(f);
            assert!(d <= Duration::from_millis(72_000), "exceeded 72s: {d:?}");
            assert!(d >= Duration::from_millis(48_000), "below 48s: {d:?}");
        }
    }

    #[test]
    fn test_auth_pause_tracker_state_machine() {
        let mut tracker = AuthPauseTracker::new();
        let t0 = Instant::now();

        // 1..4 次认证失败: 不进入暂停
        for i in 1..=4 {
            assert!(!tracker.record_auth_failure(t0));
            assert_eq!(tracker.consecutive_auth_failures, i);
            assert!(!tracker.is_paused(t0));
            let (paused, _) = tracker.check_paused(t0);
            assert!(!paused);
        }

        // 第 5 次认证失败: 触发暂停
        assert!(tracker.record_auth_failure(t0));
        assert_eq!(tracker.consecutive_auth_failures, 5);
        assert!(tracker.is_paused(t0));
        let (paused, _) = tracker.check_paused(t0);
        assert!(paused);

        // [A4] 89s 时仍处于暂停 (熔断已收敛至 90s)
        let t_89s = t0 + Duration::from_secs(89);
        assert!(tracker.is_paused(t_89s));
        let (paused, expired) = tracker.check_paused(t_89s);
        assert!(paused);
        assert!(!expired);

        // [A4] 90s 到期: 自动恢复并清零计数
        let t_90s = t0 + Duration::from_secs(90);
        assert!(!tracker.is_paused(t_90s));
        let (paused, expired) = tracker.check_paused(t_90s);
        assert!(!paused);
        assert!(expired);
        assert_eq!(tracker.consecutive_auth_failures, 0);

        // 再次触发暂停后, purge_idle 立即恢复
        for _ in 0..5 {
            tracker.record_auth_failure(t0);
        }
        assert!(tracker.is_paused(t0));
        assert!(tracker.purge());
        assert!(!tracker.is_paused(t0));
        assert_eq!(tracker.consecutive_auth_failures, 0);

        // 再次触发暂停后, 建连成功 (record_success) 立即恢复
        for _ in 0..5 {
            tracker.record_auth_failure(t0);
        }
        assert!(tracker.is_paused(t0));
        assert!(tracker.record_success());
        assert!(!tracker.is_paused(t0));
        assert_eq!(tracker.consecutive_auth_failures, 0);

        // 非认证错误中断连续认证失败计数
        for _ in 0..4 {
            tracker.record_auth_failure(t0);
        }
        assert_eq!(tracker.consecutive_auth_failures, 4);
        tracker.record_non_auth_failure();
        assert_eq!(tracker.consecutive_auth_failures, 0);
        assert!(!tracker.record_auth_failure(t0));
        assert_eq!(tracker.consecutive_auth_failures, 1);
        assert!(!tracker.is_paused(t0));
    }

    /// [A4] 熔断期低频自愈探针门控: 30s 放行与防抖、探测失败刷新时刻、
    /// 探测成功 (record_success) 立即解除熔断、未暂停/到期后不再放行。
    #[test]
    fn test_auth_pause_probe_gate() {
        let mut tracker = AuthPauseTracker::new();
        let t0 = Instant::now();

        // 未暂停: 探针门控不放行 (无需探测)
        assert!(!tracker.should_allow_probe(t0));

        // 触发熔断 (冷池 5 次认证失败)
        for _ in 0..5 {
            tracker.record_auth_failure(t0);
        }
        assert!(tracker.is_paused(t0));

        // 熔断期首次探测: 放行, 并记录探针时刻
        assert!(tracker.should_allow_probe(t0));
        // 防抖: 29s 后 (窗口内) 不再放行
        assert!(
            !tracker.should_allow_probe(t0 + Duration::from_secs(29)),
            "30s 窗口内的重复探测必须被防抖"
        );
        // 距上次探针满 30s: 再次放行
        let t30 = t0 + Duration::from_secs(30);
        assert!(tracker.should_allow_probe(t30));

        // 探测失败: 刷新 last_probe_at → 自失败时刻起再等满 30s
        tracker.record_probe_failure(t30);
        assert!(
            !tracker.should_allow_probe(t30 + Duration::from_secs(29)),
            "探测失败后 30s 内不得再次放行"
        );
        let t60 = t30 + Duration::from_secs(30);
        assert!(tracker.should_allow_probe(t60));

        // 探测成功: record_success 立即解除熔断, 门控随之关闭 (不再处于暂停)
        assert!(tracker.record_success());
        assert!(!tracker.is_paused(t60));
        assert!(
            !tracker.should_allow_probe(t60),
            "解除熔断后探针门控不应再放行"
        );

        // 到期恢复路径: 90s 到期后 check_paused 解除, 门控同样不再放行
        let mut tracker2 = AuthPauseTracker::new();
        for _ in 0..5 {
            tracker2.record_auth_failure(t0);
        }
        assert!(tracker2.should_allow_probe(t0));
        let t90 = t0 + Duration::from_secs(90);
        let (paused, expired) = tracker2.check_paused(t90);
        assert!(!paused && expired, "90s 到期必须自动解除熔断");
        assert!(
            !tracker2.should_allow_probe(t90),
            "熔断解除后探针门控不应再放行"
        );
    }

    /// [A3] 控制帧超时 (TIME_SYNC / CIPHER_ACK) 必须始终落在 8s..=12s (基准 10s ± 2s 抖动),
    /// 且带随机抖动 (消除固定放弃超时指纹)。
    #[test]
    fn control_frame_timeout_within_8_to_12s_with_jitter() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let d = control_frame_timeout();
            assert!(
                d >= Duration::from_secs(8) && d <= Duration::from_secs(12),
                "控制帧超时超出 8s..=12s 范围: {d:?}"
            );
            seen.insert(d);
        }
        assert!(
            seen.len() > 1,
            "控制帧超时必须带随机抖动 (1000 次采样均为同一值)"
        );
    }

    #[test]
    fn test_failure_log_level() {
        use tracing::Level;
        // 第 1 次失败: ERROR
        assert_eq!(failure_log_level(1), Level::ERROR);
        // 2 的幂次: WARN
        for n in [2u32, 4, 8, 16] {
            assert_eq!(failure_log_level(n), Level::WARN, "n={n} 应为 WARN");
        }
        // 其余: DEBUG
        for n in [3u32, 5, 6, 7, 9] {
            assert_eq!(failure_log_level(n), Level::DEBUG, "n={n} 应为 DEBUG");
        }
    }

    #[tokio::test]
    async fn shutdown_wakes_builder_quickly() {
        // 绑定临时端口后立即释放: builder 建连必被拒, 触发失败退避
        let port = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind ephemeral port");
            listener.local_addr().expect("local addr").port()
        };
        let cfg = Arc::new(PoolConfig {
            server_host: "127.0.0.1".to_string(),
            server_port: port,
            password: "test".to_string(),
            camouflage_host: "example.com".to_string(),
            pool_size: 4,
            underlying: None,
            pfs: false,
        });
        let bs = Arc::new(BrutalState {
            configured_rate: None,
            current_rate: Arc::new(AtomicU64::new(0)),
            base_rtt: None,
            active_fds: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        });
        let pool = WarmPool::new(cfg, bs);

        // 稍等让 builder 进入失败退避 (拒连 → consecutive_failures > 0 → 退避等待)
        tokio::time::sleep(Duration::from_millis(1200)).await;

        let start = Instant::now();
        pool.shutdown();
        assert!(pool.shutdown.load(Ordering::Relaxed), "shutdown 标志应置位");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "shutdown 应在 <1s 内返回 (builder 由 builder_shutdown_notify 唤醒)"
        );
    }
}

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

/// 客户端伪装握手产物: 会话 salt + 可选 PFS ECDH 共享秘密。
struct ClientHandshake {
    client_random: [u8; 32],
    /// ServerHello.random: v0.15 起参与会话 master 派生 (服务端新鲜性), PFS 下即服务端临时公钥。
    server_random: [u8; 32],
    /// PFS 开时 = 与服务端临时公钥 ECDH 出的共享秘密; 关时 None。
    ecdh: Option<[u8; 32]>,
}

/// 构造每服务器时间同步表键 (`host:port`, IPv6 自动加方括号)。
fn cfg_server_key(cfg: &PoolConfig) -> String {
    crate::net_util::join_host_port(&cfg.server_host, cfg.server_port)
}

// ── [A3] 加密控制帧超时 (TIME_SYNC / CIPHER_ACK), 对齐上游 v0.18.0 ──────────
// 原 3s 是 v0.4 兼容 v0.3 服务端快速降级的历史遗留 (v0.15 起已 fail-closed),
// 在移动网 4G/5G 切换 + 2~3 次 TCP RTO + 高 RTT 下极易误杀, 且短于服务端 tail
// 等待预算。中心 10s 覆盖 3 次连续 RTO (1+2+4=7s) 与移动网峰值抖动;
// ±2s 抖动 (8_000..=12_000ms) 消除固定放弃超时指纹。
const CONTROL_FRAME_TIMEOUT_MIN_MS: u64 = 8_000;
const CONTROL_FRAME_TIMEOUT_JITTER_MS: u64 = 4_000; // 8_000..=12_000ms, 基准 10s

fn control_frame_timeout() -> Duration {
    Duration::from_millis(
        CONTROL_FRAME_TIMEOUT_MIN_MS + fastrand::u64(0..=CONTROL_FRAME_TIMEOUT_JITTER_MS),
    )
}

/// 控制帧接收错误 (TIME_SYNC / CIPHER_ACK): 区分超时、reader 错误与协议格式错误,
/// 让调用方保留各自的诊断与 `AuthFailure` 分类语义。
#[derive(Debug)]
pub(crate) enum RecvControlError {
    /// 共享超时到期。
    Timeout,
    /// `recv_data` 报错 (解密失败 / 对端断开等)。
    Reader(anyhow::Error),
    /// 记录流长度与期望不符 (超长帧 = 协议违反)。
    Format(String),
}

/// 在共享 deadline 内收满 `expected_len` 字节的控制帧: `tls_padding` 开启时一帧可能被拆成
/// 多条 TLS 记录 (甚至前导 target=1 的空内容记录), 须跳过空记录、逐条累积到满为止。
/// 累积后仍不等于 expected_len (超长帧) → 协议格式错误 (fail-closed, 不解析)。
async fn recv_exact_control_frame<R: AsyncReadExt + Unpin>(
    reader: &mut CryptoReader<R>,
    expected_len: usize,
    total_timeout: Duration,
) -> Result<Vec<u8>, RecvControlError> {
    let deadline = Instant::now() + total_timeout;
    let mut buf = Vec::new();
    while buf.len() < expected_len {
        match tokio::time::timeout_at(deadline, reader.recv_data()).await {
            Ok(Ok(v)) if v.is_empty() => continue, // 空内容记录 (padding 整形), 跳过
            Ok(Ok(v)) => buf.extend_from_slice(&v),
            Ok(Err(e)) => return Err(RecvControlError::Reader(e)),
            Err(_) => return Err(RecvControlError::Timeout),
        }
    }
    if buf.len() != expected_len {
        return Err(RecvControlError::Format(format!(
            "control frame length {} != expected {}",
            buf.len(),
            expected_len
        )));
    }
    Ok(buf)
}

/// 处理接收到的 TIME_SYNC 帧数据, 返回按 proto_ver 分派的控制阶段模式。
/// 允许调用方控制是否写入 `TIME_OFFSET`: 临时探针引擎 (`Engine::new_for_probe`)
/// 传 `false`, 避免测速节点的时间帧覆盖当前活跃主连接池的时间偏移。
#[cfg(test)]
pub(crate) fn process_time_sync_frame_opt(
    data: &[u8],
    update_time_offset: bool,
) -> anyhow::Result<TimeSyncMode> {
    process_time_sync_frame_opt_for(data, update_time_offset, None)
}

/// TIME_SYNC `proto_ver` 分派出的控制阶段模式 (对齐上游 v0.19.0)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimeSyncMode {
    /// `0x01`: 无协商, 首帧直进业务 (老/默认)。
    Legacy,
    /// `0x02`: 旧 cipher_agility 协商 (CIPHER_NEGO / CIPHER_ACK)。
    CipherAgility,
    /// `>= 0x03`: Class 1 统一能力协商 (CAP_REQ / CAP_ACK, 见 crypto::cap)。
    Cap,
}

/// 同 [`process_time_sync_frame_opt`], 但把 offset 写入**指定服务器**的每服务器分区
/// (`server_key` = host:port; None = 全局 TIME_OFFSET, 保留给单测)。
/// 非法长度 / type / proto_ver (含 0x00) → Err (fail-closed, 不静默回落)。
pub(crate) fn process_time_sync_frame_opt_for(
    data: &[u8],
    update_time_offset: bool,
    server_key: Option<&str>,
) -> anyhow::Result<TimeSyncMode> {
    if data.len() == 10 && data[0] == 0x01 && data[1] != 0x00 {
        // 新客户端无条件支持 0x01 / 0x02 / >= 0x03 (零断代向后兼容)。
        let mode = match data[1] {
            crate::crypto::cipher::PROTO_VER_LEGACY => TimeSyncMode::Legacy,
            crate::crypto::cipher::PROTO_VER_AGILITY => TimeSyncMode::CipherAgility,
            v if v >= crate::crypto::cap::PROTO_VER_CAP => TimeSyncMode::Cap,
            _ => anyhow::bail!("TIME_SYNC 非法 proto_ver: {:#04x}", data[1]),
        };
        if update_time_offset {
            let server_time = u64::from_be_bytes(data[2..10].try_into().unwrap());
            match server_key {
                Some(key) => crate::time_sync::set_offset_from_server_time_for(key, server_time),
                None => crate::time_sync::set_offset_from_server_time(server_time),
            }
        }
        Ok(mode)
    } else {
        tracing::warn!(
            "TIME_SYNC: unexpected frame (len={}, type={:?})",
            data.len(),
            data.first()
        );
        Err(AuthFailure(format!(
            "TIME_SYNC 非预期帧 (len={}, type={:?})",
            data.len(),
            data.first()
        ))
        .into())
    }
}

/// Class 1 统一能力协商 (客户端, proto_ver >= 0x03): 构造 client_caps + TLVs → 发 CAP_REQ →
/// 流式读 CAP_ACK (记录边界无关) → 校验 agreed 子集 → 按确定性顺序切状态。返回协商出的
/// `max_age_sec` (IDLE_HINT 未命中或 ACK 无 reap TLV 时为 None)。任何 fail-closed 点
/// (非法哨兵/版本、超长 TLV、截断、agreed 非子集、rekey 失败) 均报错, 调用方中止建连。
async fn negotiate_cap<R: AsyncReadExt + Unpin, W: tokio::io::AsyncWrite + Unpin>(
    reader: &mut CryptoReader<R>,
    writer: &mut CryptoWriter<W>,
) -> Result<Option<u64>> {
    use crate::crypto::cap;

    // 1. client_caps: AES 需本机硬件加速; tls_padding (收端恒剥零 + 发端支持动态开启) 与
    //    IDLE_HINT 无条件置位。未知能力位不会被服务端认可 (交集铁律)。
    let mut client_caps = cap::CAP_TLS_PADDING | cap::CAP_IDLE_HINT;
    if crate::crypto::cipher::local_supports_aes() {
        client_caps |= cap::CAP_AES256GCM;
    }
    // 2. TLVs: 期望 reap 60s (与服务端旧 first_chunk deadline 对齐; Android 内核无
    //    low_end/low_memory 分档); CLIENT_VERSION = 内核 crate 版本 (仅排障展示用)。
    let mut tlvs: Vec<(u8, Vec<u8>)> = vec![
        (
            cap::TLV_IDLE_REAP_SECS,
            cap::DEFAULT_IDLE_REAP_SECS.to_be_bytes().to_vec(),
        ),
        (
            cap::TLV_CLIENT_VERSION,
            env!("CARGO_PKG_VERSION").as_bytes().to_vec(),
        ),
    ];
    // 随机填充 TLV (0x00, 预算允许时追加): 散布 CAP_REQ 密文长度, 消灭定长指纹;
    // 服务端按未知 TLV type 静默忽略 (仍校验边界)。
    if let Some(pad) =
        cap::make_padding_tlv(cap::MAX_CAP_TLV_LEN.saturating_sub(cap::encoded_tlvs_len(&tlvs)))
    {
        tlvs.push(pad);
    }
    let req = cap::encode_cap_req(client_caps, &tlvs)
        .map_err(|e| anyhow::anyhow!("cap negotiation: 构造 CAP_REQ 失败: {e}"))?;
    writer
        .send_data(&req)
        .await
        .map_err(|e| anyhow::anyhow!("cap negotiation: 发送 CAP_REQ 失败: {e}"))?;

    // 3. 流式读 CAP_ACK (记录边界无关: 无论单记录、多记录还是 1B padding 碎片均兼容):
    //    先累积至 >= 8B 解析头 (校验哨兵/ver/tlv_len ≤ 512), 再累积至精确 8 + tlv_len;
    //    与 TIME_SYNC / CIPHER_ACK 共用同一份 `control_frame_timeout()` 8–12s 抖动预算。
    let ctl_deadline = Instant::now() + control_frame_timeout();
    let (agreed_caps, ack_tlvs) = recv_cap_ack_frame(reader, ctl_deadline)
        .await
        .map_err(|e| cap_control_err("CAP_ACK", e))?;

    // 4. fail-closed: agreed_caps 必须是 client_caps 的子集。
    cap::validate_agreed_caps(client_caps, agreed_caps)
        .map_err(|e| anyhow::anyhow!("cap negotiation: {e}"))?;

    // 5. 确定性状态切换 (与服务端同序): rekey → padding → max_age。
    if agreed_caps & cap::CAP_AES256GCM != 0 {
        writer.rekey(crate::crypto::cipher::Cipher::Aes256Gcm);
        reader.rekey(crate::crypto::cipher::Cipher::Aes256Gcm);
    }
    if agreed_caps & cap::CAP_TLS_PADDING != 0 {
        // set_padding(true) 内部重置 records_sent (off → on): 后续业务帧完整享受
        // scheme 整形槽位; 收端恒剥零无需开关 (CryptoReader 无条件剥尾零)。
        writer.set_padding(true);
        debug!("cap negotiation: tls_padding enabled for subsequent data frames");
    }
    let max_age = if agreed_caps & cap::CAP_IDLE_HINT != 0 {
        ack_tlvs.idle_reap_secs.map(cap::client_max_age_from_reap)
    } else {
        None
    };
    debug!(
        "cap negotiation: agreed_caps={agreed_caps:#x} reap={:?} max_age={max_age:?}",
        ack_tlvs.idle_reap_secs
    );
    Ok(max_age)
}

/// 跨记录流式接收 `CAP_ACK` (记录边界无关):
/// - 支持服务端单次 `send_data(&ack)` 发整帧, 也支持 `tls_padding` 拆成任意 1B 碎片 + 空记录;
/// - 连续空记录上限 16 条, 帧总长硬封顶 `8 + MAX_CAP_TLV_LEN`, 多余尾字节 fail-closed。
async fn recv_cap_ack_frame<R: AsyncReadExt + Unpin>(
    reader: &mut CryptoReader<R>,
    deadline: Instant,
) -> std::result::Result<(u32, crate::crypto::cap::ParsedTlvs), RecvControlError> {
    use crate::crypto::cap;

    const MAX_CONSECUTIVE_EMPTY: usize = 16;
    let max_frame_len = cap::CAP_HEADER_LEN + cap::MAX_CAP_TLV_LEN;
    let mut buf = Vec::with_capacity(cap::CAP_HEADER_LEN + 16);
    let mut consecutive_empty = 0usize;
    let mut parsed_header: Option<(u32, usize)> = None;

    loop {
        if parsed_header.is_none() && buf.len() >= cap::CAP_HEADER_LEN {
            let hdr8: [u8; cap::CAP_HEADER_LEN] = buf[..cap::CAP_HEADER_LEN].try_into().unwrap();
            let (caps, tlv_len) = cap::parse_cap_header(&hdr8, cap::CAP_ACK_SENTINEL)
                .map_err(|e| RecvControlError::Format(e.to_string()))?;
            let expected_len = cap::CAP_HEADER_LEN + tlv_len;
            if buf.len() > expected_len {
                return Err(RecvControlError::Format(format!(
                    "CAP_ACK trailing bytes: got {}, expected {expected_len}",
                    buf.len()
                )));
            }
            parsed_header = Some((caps, expected_len));
        }

        if let Some((caps, expected_len)) = parsed_header {
            if buf.len() == expected_len {
                let tlvs = cap::parse_cap_tlvs(&buf[cap::CAP_HEADER_LEN..expected_len])
                    .map_err(|e| RecvControlError::Format(e.to_string()))?;
                return Ok((caps, tlvs));
            }
        }

        let target_limit = parsed_header.map_or(max_frame_len, |(_, exp)| exp);
        match tokio::time::timeout_at(deadline, reader.recv_data()).await {
            Ok(Ok(v)) if v.is_empty() => {
                consecutive_empty += 1;
                if consecutive_empty > MAX_CONSECUTIVE_EMPTY {
                    return Err(RecvControlError::Format(format!(
                        "too many consecutive empty padding records (>{MAX_CONSECUTIVE_EMPTY})"
                    )));
                }
            }
            Ok(Ok(v)) => {
                consecutive_empty = 0;
                if buf.len() + v.len() > target_limit {
                    return Err(RecvControlError::Format(format!(
                        "CAP_ACK oversized: got {} bytes, limit {target_limit}",
                        buf.len() + v.len()
                    )));
                }
                buf.extend_from_slice(&v);
            }
            Ok(Err(e)) => return Err(RecvControlError::Reader(e)),
            Err(_) => return Err(RecvControlError::Timeout),
        }
    }
}

/// 控制帧接收错误 → anyhow (保留超时/reader/格式各自的语义文案)。
fn cap_control_err(stage: &str, e: RecvControlError) -> anyhow::Error {
    match e {
        RecvControlError::Timeout => anyhow::anyhow!("cap negotiation: 等待 {stage} 超时"),
        RecvControlError::Reader(err) => {
            anyhow::anyhow!("cap negotiation: 接收 {stage} 失败: {err}")
        }
        RecvControlError::Format(m) => anyhow::anyhow!("cap negotiation: {stage} 格式异常: {m}"),
    }
}

/// 服务端握手返回的元数据: 包含 ServerHello.random 与协商出的 cipher_suite。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerHandshake {
    pub server_random: [u8; 32],
    pub cipher_suite: u16,
}

/// 握手记录数 / 总字节数上限 ([POOL-01]): 防恶意/故障对端周期发送空记录或超大记录
/// 把 builder 补池永久挂死 —— 只要对端持续喂数据, 单轮超时永远不会触发。
const MAX_HANDSHAKE_RECORDS: usize = 32;
const MAX_HANDSHAKE_BYTES: usize = 256 * 1024;

/// 读服务端 flight (ServerHello + CCS + 加密段), 返回捕获的 **ServerHello.random** 与 **cipher_suite**。
///
/// PFS 下 server_random = 服务端临时 X25519 公钥 (见 crypto::pfs); 非 PFS 下参与会话密钥派生。
/// 仍要求集齐 0x16+0x14+0x17 三型才成功 (见 handshake-template-completeness)。若 server_random
/// 全 0 则必须 fail-closed 报错断开。
///
/// [POOL-01] 三重防挂死上限: 总 deadline (pre+post+4s) + 记录数上限 + 总字节数上限,
/// 任一触顶立即报错, 不让故障对端用小量周期数据吊死握手。
pub async fn read_server_handshake<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
) -> Result<ServerHandshake> {
    // v0.4.5-alpha.17: 放弃超时随机化, 消除固定 12s/1.5s 阈值的客户端时序指纹.
    // GFW 若主动操纵服务端响应时序 (拦截/延迟 ServerHello) 测客户端恒定放弃时间可
    // 识别 Mirage 客户端. 每连接各随机一次 (非每轮, 保持单次握手内一致), 围绕原值
    // 抖动: pre-CCS 10~14s, post-CCS 1.2~1.8s —— 仍足够宽容真实慢链路, 但不再恒定.
    let pre_ccs_timeout = Duration::from_millis(10_000 + fastrand::u64(0..=4_000));
    let post_ccs_timeout = Duration::from_millis(1_200 + fastrand::u64(0..=600));
    // [POOL-01] 总 deadline: 即使对端每轮都少量喂数据 (单轮超时永不触发),
    // 整个握手也必须在 pre+post+4s 内结束 (抖动范围仍覆盖合法慢链路)。
    let total_deadline =
        Instant::now() + pre_ccs_timeout + post_ccs_timeout + Duration::from_secs(4);
    let mut records = 0usize;
    let mut total_bytes = 0usize;

    let mut saw_sh = false;
    let mut saw_ccs = false;
    let mut saw_enc = false;
    // ServerHello.random (record body[6..38]): PFS 下即服务端临时公钥。首个 0x16 时捕获。
    let mut server_random = [0u8; 32];
    let mut cipher_suite = 0x1301u16;

    loop {
        // [POOL-01] 总 deadline 检查: 剩余为零立即失败, 不再开新一轮读取。
        let remaining = total_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::anyhow!(
                "握手总超时 (sh={}, ccs={}, enc={})",
                saw_sh,
                saw_ccs,
                saw_enc
            ));
        }
        // [POOL-01] 记录数上限: 空记录洪水 (持续喂 5 字节空 record) 在此快速失败。
        if records >= MAX_HANDSHAKE_RECORDS {
            return Err(anyhow::anyhow!(
                "握手记录数超出上限 ({MAX_HANDSHAKE_RECORDS}), 疑似空记录洪水 (sh={}, ccs={}, enc={})",
                saw_sh,
                saw_ccs,
                saw_enc
            ));
        }
        // 单轮超时取阶段超时与总 deadline 剩余值的较小者, 保证单轮不超总预算。
        let t = if saw_ccs {
            post_ccs_timeout
        } else {
            pre_ccs_timeout
        }
        .min(remaining);
        let mut header = [0u8; 5];
        match timeout(t, stream.read_exact(&mut header)).await {
            Ok(Ok(_)) => {
                records += 1;
                let ct = header[0];
                let length = u16::from_be_bytes([header[3], header[4]]) as usize;
                // [POOL-01] 总字节数上限: 在分配 body 之前检查, 超大/累计超额记录直接拒绝。
                if total_bytes.saturating_add(5).saturating_add(length) > MAX_HANDSHAKE_BYTES {
                    return Err(anyhow::anyhow!(
                        "握手字节数超出上限 ({MAX_HANDSHAKE_BYTES} 字节), 记录 #{records}"
                    ));
                }
                total_bytes += 5 + length;
                let mut body = vec![0u8; length];
                match timeout(t, stream.read_exact(&mut body)).await {
                    Ok(Ok(_)) => {
                        if ct == 0x15 {
                            return Err(AuthFailure("Server sent TLS alert".to_string()).into());
                        } else if ct == 0x16 {
                            // 首个 ServerHello: 捕获 random (body[6..38]) 与 cipher_suite。ServerHello body 布局:
                            // [0x02 type][3B len][2B version][32B random][1B sid_len][sid][2B cipher]...
                            if !saw_sh && body.len() >= 38 {
                                server_random.copy_from_slice(&body[6..38]);
                                if body.len() >= 39 {
                                    let sid_len = body[38] as usize;
                                    if body.len() >= 39 + sid_len + 2 {
                                        cipher_suite = u16::from_be_bytes([
                                            body[39 + sid_len],
                                            body[40 + sid_len],
                                        ]);
                                    }
                                }
                            }
                            saw_sh = true;
                        } else if ct == 0x14 {
                            saw_ccs = true;
                        } else if ct == 0x17 {
                            saw_enc = true;
                        }

                        if saw_sh && saw_ccs && saw_enc {
                            if server_random == [0u8; 32] {
                                return Err(anyhow::anyhow!("未能捕获有效的 ServerHello.random (全 0), 握手失败断开 (fail-closed)"));
                            }
                            return Ok(ServerHandshake {
                                server_random,
                                cipher_suite,
                            });
                        }
                    }
                    Ok(Err(e)) => return Err(anyhow::anyhow!("Incomplete body: {}", e)),
                    Err(_) => return Err(anyhow::anyhow!("Timeout reading body")),
                }
            }
            // 两个失败分支都带上三个标志。缺了它们, "Timeout before CCS" 会把两种
            // 完全不同的故障混成同一条日志:
            //   sh=false — 服务端对我们的 ClientHello 一个字节都没回 (端口被封、
            //              中间盒丢弃、服务端没在听)；
            //   sh=true  — 服务端走了一段真 TLS 才停 (典型是认证前被回落到伪装站)。
            // 前者是链路问题, 后者是我们这端的握手被对面拒了, 排查方向相反。
            // 2026-11-09 真机: 生产节点刷屏 "Timeout before CCS", 正因为没有这三个
            // 标志而无法判断是哪一种。
            Ok(Err(e)) => {
                return Err(anyhow::anyhow!(
                    "Incomplete header: {} (sh={}, ccs={}, enc={})",
                    e,
                    saw_sh,
                    saw_ccs,
                    saw_enc
                ))
            }
            Err(_) => {
                if !saw_ccs {
                    return Err(anyhow::anyhow!(
                        "Timeout before CCS (sh={}, ccs={}, enc={})",
                        saw_sh,
                        saw_ccs,
                        saw_enc
                    ));
                }
                break; // normal exit after timeout if we saw CCS
            }
        }
    }

    if !saw_sh || !saw_ccs || !saw_enc {
        return Err(anyhow::anyhow!(
            "Incomplete flight: sh={}, ccs={}, enc={}",
            saw_sh,
            saw_ccs,
            saw_enc
        ));
    }
    if server_random == [0u8; 32] {
        return Err(anyhow::anyhow!(
            "未能捕获有效的 ServerHello.random (全 0), 握手失败断开 (fail-closed)"
        ));
    }
    Ok(ServerHandshake {
        server_random,
        cipher_suite,
    })
}

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// [弹性预热连接池 (WarmPool)]
/// Mirage 的核心性能组件，用于零延迟转发。
///
/// 工作原理：
/// 1. 后台异步维护一个处于 TLS 握手完毕状态的空闲隧道队列。
/// 2. 客户端请求到达时，直接从池中取出一个已经建好握手的 Tunnel。
/// 3. 并发不足时弹性扩容，支持高并发无缝爆发。
pub struct WarmPool {
    /// 空闲可用的隧道队列。每项附带入队时的 `purge_gen` 代次:
    /// `purge_idle()` 递增代次后, 即使 try_lock 因锁竞争失败, 下一次
    /// `pop_valid_tunnel()` / `refill_or_take()` 也会立即丢弃旧代次隧道,
    /// 不派发给业务 (修静默丢弃清理的问题, 见 [POOL-03])。
    queue: Arc<Mutex<VecDeque<(u64, Tunnel)>>>,
    /// 清理代次计数器: `purge_idle()` 无条件递增 (不论 try_lock 是否成功)。
    purge_gen: Arc<AtomicU64>,
    notify: Arc<Notify>, // 阻塞唤醒器（当没有连接时挂起请求）
    /// 需求唤醒器: get()/purge_idle() 发现池空时唤醒 builder 的退避等待 (需求驱动)
    demand_notify: Arc<Notify>,
    /// 快速停机唤醒器: shutdown() 时唤醒 builder 的退避/阶梯等待 (无需等退避期满)
    builder_shutdown_notify: Arc<Notify>,
    /// 任务完成唤醒器: builder 子任务退出时唤醒单连接试探等待 (失败期只允许一条在途)。
    /// 仅在 new() 中克隆给 builder 子任务, 字段本身不经 self 读取。
    #[allow(dead_code)]
    task_done_notify: Arc<Notify>,
    pub stats: Arc<RwLock<PoolStats>>, // 连接池的延迟统计和健康检查
    pub brutal_state: Arc<BrutalState>, // 该连接池绑定的拥塞控制状态
    metrics: Arc<PoolMetrics>,         // 反馈式弹性算法的运行时指标
    target_size: Arc<AtomicUsize>,     // 动态目标容量 (支持热重载)
    max_size: Arc<AtomicUsize>,        // 动态最大容量 (支持热重载)
    cfg: Arc<PoolConfig>,              // 节点配置 (支持饥饿时 On-Demand 即时并发拨号)
    pub shutdown: Arc<AtomicBool>,     // 安全关闭标志 (节点切换/引擎替换时终止后台协程与建连)
    /// On-Demand 并发拨号限流信号量: 防止瞬时突发 (如 20 张图片) 同时发起 20 条 TLS
    /// 握手 (thundering herd)。上限取 clamp(pool_size, 4, 16), 兼顾图片秒开与平滑。
    on_demand_sem: Arc<tokio::sync::Semaphore>,
    /// 探针模式标志: 为 true 时 (临时测速节点) 不更新全局 `TIME_OFFSET`,
    /// 避免测速链路污染当前活跃隧道的时钟同步状态。
    is_probe: Arc<AtomicBool>,
    /// 池创建时间基准 (用于 on-demand 认证失败突发去抖)。
    created_at: Instant,
    /// 上一次由 on-demand 计入 `auth_tracker` 的相对毫秒数 (+1 偏移, 0 表示从未计入):
    /// 2s 窗口内最多计 1 次, 避免冷池突发并行拨号在单次 5G 瞬态丢包中瞬间凑满 5/5 触发熔断。
    on_demand_last_auth_fail_ms: Arc<AtomicU64>,
    /// [C1] 最近一次 `get()` 活跃时刻 (相对 `created_at` 的毫秒数, 初始化为创建时刻):
    /// Arc 共享给 builder 协程做空闲停建闸口判定, 见 [`POOL_IDLE_PAUSE_SECS`]。
    last_active_ms: Arc<AtomicU64>,
}

/// 隧道 socket 重传硬上限 (毫秒): 发送队列非空时 Linux 内核会停止发送 Keepalive 探测,
/// 退回 `tcp_retries2` 指数退避重传 (最长可达 13–30 分钟)。配合 IM 长连接 900s 空闲
/// 超时, 一旦蜂窝 CGNAT 静默掉表或息屏后半开, 发送消息会一直卡在「发送中/等待」。
/// 12s 硬上限保证未确认数据在用户可感知的一拍内失败换隧道。
#[cfg(any(target_os = "linux", target_os = "android"))]
const TUNNEL_TCP_USER_TIMEOUT_MS: libc::c_int = 12_000;

/// 给隧道 TCP socket 设置 KeepAlive 与重传硬上限参数:
/// KeepAlive 15s 探测 / 5s 间隔 / 3 次重试 (击穿 30s CGNAT 静默掉表阈值) +
/// TCP_USER_TIMEOUT 12s (发送队列非空时未确认数据重传的硬上限)。
#[cfg(unix)]
fn apply_tunnel_tcp_timeouts(raw_fd: libc::c_int) {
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
            let user_timeout: libc::c_int = TUNNEL_TCP_USER_TIMEOUT_MS;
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

impl WarmPool {
    pub fn new(cfg: Arc<PoolConfig>, brutal_state: Arc<BrutalState>) -> Self {
        // [CORE-05] 入口 clamp 到 1..=64: 防异常配置/恶意 URI 透传超大 pool_size
        // 触发超大 VecDeque::with_capacity panic 或 OOM abort (与 node_uri 层 MAX_URI_POOL_SIZE 同值)。
        let initial_size = cfg.pool_size.clamp(1, 64);
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(initial_size)));
        let notify = Arc::new(Notify::new());
        let demand_notify = Arc::new(Notify::new());
        let builder_shutdown_notify = Arc::new(Notify::new());
        let task_done_notify = Arc::new(Notify::new());
        let stats = Arc::new(RwLock::new(PoolStats::new()));
        let metrics = Arc::new(PoolMetrics::new());
        let target_size = Arc::new(AtomicUsize::new(initial_size));
        let max_size = Arc::new(AtomicUsize::new(initial_size));
        let shutdown = Arc::new(AtomicBool::new(false));
        let purge_gen = Arc::new(AtomicU64::new(0));
        let is_probe = Arc::new(AtomicBool::new(false));
        let created_at = Instant::now();
        let on_demand_last_auth_fail_ms = Arc::new(AtomicU64::new(0));
        // [C1] 活跃时刻初始化为创建时刻 (0 = created_at), builder 停建闸口共用。
        let last_active_ms = Arc::new(AtomicU64::new(0));

        // 并发拨号上限: 至少 16 (图片秒开), 至多 32 (防 thundering herd)。
        // 平滑靠回流 + notify (见 refill_or_take), 而非压低并发 —— 太低的并发
        // (如 4/8) 会让 20 张图片排队成渐进延迟 (实测 1.6~8s), 违背"秒开"初衷。
        let on_demand_limit = initial_size.clamp(16, 32);
        let pool = Self {
            queue: queue.clone(),
            notify: notify.clone(),
            demand_notify: demand_notify.clone(),
            builder_shutdown_notify: builder_shutdown_notify.clone(),
            task_done_notify: task_done_notify.clone(),
            stats: stats.clone(),
            brutal_state: brutal_state.clone(),
            metrics: metrics.clone(),
            target_size: target_size.clone(),
            max_size: max_size.clone(),
            cfg: cfg.clone(),
            shutdown: shutdown.clone(),
            purge_gen: purge_gen.clone(),
            on_demand_sem: Arc::new(tokio::sync::Semaphore::new(on_demand_limit)),
            is_probe: is_probe.clone(),
            created_at,
            on_demand_last_auth_fail_ms,
            last_active_ms: last_active_ms.clone(),
        };

        let in_flight = Arc::new(AtomicUsize::new(0));

        // 弹性监控协程 (Manager Task) — 反馈式 v0.4.2+
        // 每 5s 读 metrics 决定 target 调整 + 顺手清理 max_age 过期连接.
        let metrics_clone = metrics.clone();
        let target_clone = target_size.clone();
        let max_size_mgr = max_size.clone();
        let q_clone = queue.clone();
        let in_flight_clone_mgr = in_flight.clone();
        let shutdown_mgr = shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if shutdown_mgr.load(Ordering::Relaxed) {
                    break;
                }

                // 读三个计数器并归零, 进入下一周期
                let wait = metrics_clone.wait_events.swap(0, Ordering::Relaxed);
                let gets = metrics_clone.total_gets.swap(0, Ordering::Relaxed);

                // expired_unused 在 sweeper 内累加, 这里读后归零
                let cur_target = target_clone.load(Ordering::Relaxed);
                let current_max = max_size_mgr.load(Ordering::Relaxed);

                // 清理 max_age 过期的 tunnel (顺手 close_notify), 同时统计 expired_unused
                let mut q = q_clone.lock().await;
                let mut to_drop = Vec::new();
                let mut alive = std::collections::VecDeque::with_capacity(q.len());
                for (gen, tunnel) in q.drain(..) {
                    if tunnel.created_at.elapsed().as_secs() > tunnel.max_age_sec {
                        to_drop.push(tunnel);
                    } else {
                        alive.push_back((gen, tunnel));
                    }
                }
                *q = alive;
                let expired_now = to_drop.len() as u64;
                metrics_clone
                    .expired_unused
                    .fetch_add(expired_now, Ordering::Relaxed);
                let expired_total = metrics_clone.expired_unused.swap(0, Ordering::Relaxed);

                const EXPIRING_THRESHOLD_SEC: u64 = 10;
                let idle_count = q.len();
                let expiring_soon = q
                    .iter()
                    .filter(|t| {
                        let elapsed = t.1.created_at.elapsed().as_secs();
                        let remaining = t.1.max_age_sec.saturating_sub(elapsed);
                        remaining < EXPIRING_THRESHOLD_SEC
                    })
                    .count();
                drop(q);
                let in_flight_now = in_flight_clone_mgr.load(Ordering::Relaxed);

                for mut tunnel in to_drop {
                    tokio::spawn(async move {
                        let _ = tunnel.writer.send_close_notify().await;
                        tracing::trace!("WarmPool Manager: Closed max_age-expired tunnel.");
                    });
                }

                // 反馈式 target 决策 (纯函数)
                let new_target =
                    decide_new_target(cur_target, wait, gets, expired_total, current_max);
                if new_target != cur_target {
                    target_clone.store(new_target, Ordering::Relaxed);
                }
                let wait_ratio = if gets == 0 {
                    0.0
                } else {
                    wait as f64 / gets as f64
                };
                let target_display = if new_target != cur_target {
                    format!("{}→{}", cur_target, new_target)
                } else {
                    format!("{}", cur_target)
                };
                debug!(
                    "WarmPool: target={} [idle={} inflight={} exp<{}s={}] gets={} wait={}({:.1}%) expired={}",
                    target_display,
                    idle_count,
                    in_flight_now,
                    EXPIRING_THRESHOLD_SEC,
                    expiring_soon,
                    gets,
                    wait,
                    wait_ratio * 100.0,
                    expired_total
                );
            }
        });

        // 连接补充协程 (Builder Task)
        let q_clone_builder = queue.clone();
        let n_clone_builder = notify.clone();
        let cfg_clone = cfg.clone();
        let in_flight_clone = in_flight.clone();
        let target_clone_builder = target_size.clone();
        let max_size_builder = max_size.clone();
        let stats_builder = stats.clone();
        let brutal_state_builder = brutal_state.clone();
        let shutdown_builder = shutdown.clone();
        let demand_builder = demand_notify.clone();
        let builder_shutdown_builder = builder_shutdown_notify.clone();
        let task_done_builder = task_done_notify.clone();
        let purge_gen_builder = Arc::clone(&purge_gen);
        let is_probe_builder = Arc::clone(&is_probe);
        // [C1] 空闲停建闸口共享状态: 活跃时间戳 + 池创建时刻基准。
        let last_active_builder = Arc::clone(&last_active_ms);
        let created_at_builder = created_at;

        tokio::spawn(async move {
            info!("WarmPool (Elastic) initialized. Capacity: {}", initial_size);
            let mut next_build_at = Instant::now();

            loop {
                if shutdown_builder.load(Ordering::Relaxed) {
                    break;
                }

                // [C1] 空闲停建闸口: 池内连续 POOL_IDLE_PAUSE_SECS 无 get() 流量
                // (息屏/夜间) 时暂停后台预热, 只监听 shutdown/demand 唤醒或 5s 低频复查,
                // 不发起新握手; get() 到达即 refresh_last_active + demand_notify 恢复补货。
                if is_pool_idle_paused(
                    last_active_builder.load(Ordering::Relaxed),
                    created_at_builder.elapsed().as_millis() as u64,
                ) {
                    if shutdown_builder.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::select! {
                        _ = builder_shutdown_builder.notified() => break,
                        _ = demand_builder.notified() => {},
                        _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    }
                    continue;
                }

                // 认证失败频控暂停: 连续认证失败 >= 5 次时暂停后台补池,
                // 直到 purge_idle 触发自愈或满 90s 超时恢复 ([A4])
                let is_paused = {
                    let mut stats = stats_builder.write().unwrap_or_else(|e| e.into_inner());
                    let (paused, expired) = stats.check_auth_pause(Instant::now());
                    if expired {
                        tracing::info!(
                            "WarmPool: 连续认证失败暂停已满 {}s, 自动恢复后台预热",
                            AUTH_PAUSE_DURATION.as_secs()
                        );
                    }
                    paused
                };
                if is_paused {
                    // 等待前检查: 防丢失唤醒 (shutdown 先置标志再 notify)
                    if shutdown_builder.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::select! {
                        _ = builder_shutdown_builder.notified() => break,
                        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    }
                    continue;
                }

                let current_target = target_clone_builder.load(Ordering::Relaxed);
                let current_max = max_size_builder.load(Ordering::Relaxed);
                let current_idle = q_clone_builder.lock().await.len();
                let current_in_flight = in_flight_clone.load(Ordering::Relaxed);

                // 判断是否需要补充连接：闲置 + 正在建连的 < 目标，且没有触碰动态上限
                if current_idle + current_in_flight >= current_target
                    || current_idle + current_in_flight >= current_max
                {
                    // 等待消费者拿走连接，或者Manager提升目标值；
                    // 需求唤醒: get()/purge_idle() 池空时可立即唤醒补货。
                    // [C1] 池满等待周期 50ms → 200ms: 已带 demand/shutdown 事件唤醒,
                    // 不影响突发响应速度, 只降低空闲期无谓轮询唤醒。
                    if shutdown_builder.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::select! {
                        _ = builder_shutdown_builder.notified() => break,
                        _ = demand_builder.notified() => {},
                        _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                    }
                    continue;
                }

                // 失败自适应退避: 若近期发生网络中断或握手连续失败，主循环主动退避，防止高频空转耗尽 FD 与 CPU
                let (failures, last_failure_time) = {
                    let stats = stats_builder.read().unwrap_or_else(|e| e.into_inner());
                    (stats.consecutive_failures, stats.last_failure_time)
                };
                if failures > 0 {
                    if current_in_flight > 0 {
                        // 只允许单连接试探: 先注册 waiter (enable) 再复核标志与在途计数,
                        // 彻底消除「读取 in_flight>0 后任务即结束并 notify_waiters」的丢失唤醒死锁。
                        let shutdown_fut = builder_shutdown_builder.notified();
                        let done_fut = task_done_builder.notified();
                        tokio::pin!(shutdown_fut);
                        tokio::pin!(done_fut);
                        shutdown_fut.as_mut().enable();
                        done_fut.as_mut().enable();
                        if shutdown_builder.load(Ordering::SeqCst) {
                            break;
                        }
                        if in_flight_clone.load(Ordering::SeqCst) == 0 {
                            continue;
                        }
                        tokio::select! {
                            _ = &mut shutdown_fut => break,
                            _ = &mut done_fut => {}
                        }
                        continue;
                    }
                    let backoff = builder_backoff(failures);
                    let mut woken_by_demand = false;
                    tokio::select! {
                        _ = builder_shutdown_builder.notified() => break,
                        _ = tokio::time::sleep(backoff) => {}
                        _ = demand_builder.notified() => { woken_by_demand = true; }
                    }
                    // 醒来后检查: 防丢失唤醒
                    if shutdown_builder.load(Ordering::Relaxed) {
                        break;
                    }
                    // 被需求唤醒但距上次失败不足 2s: 补足至 min_interval (以 backoff 为上限),
                    // 避免需求风暴反复捶打已失败的上游
                    if woken_by_demand {
                        if let Some(fail_time) = last_failure_time {
                            let min_interval = Duration::from_secs(2);
                            let elapsed = fail_time.elapsed();
                            if elapsed < min_interval {
                                let capped = (min_interval - elapsed).min(backoff);
                                if !capped.is_zero() {
                                    tokio::select! {
                                        _ = builder_shutdown_builder.notified() => break,
                                        _ = tokio::time::sleep(capped) => {}
                                    }
                                    if shutdown_builder.load(Ordering::Relaxed) {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }

                // 突发并发补货 (Burst Refill):
                // consecutive_failures > 0 时 burst 恒为 1 (不再并发补多条);
                // 成功后恢复原 burst 逻辑：若池子处于饥饿状态 (current_idle == 0)，立即取消平稳期阶梯等待，一次性并发补充多条连接；
                // 若池子处于平稳补货期 (current_idle > 0)，施加 150ms 阶梯延迟平滑 SYN 抖动。
                let burst_count = if failures > 0 {
                    1
                } else if current_idle == 0 {
                    let needed = current_target.saturating_sub(current_idle + current_in_flight);
                    needed.clamp(1, 8)
                } else {
                    let now = Instant::now();
                    if next_build_at > now {
                        tokio::select! {
                            _ = builder_shutdown_builder.notified() => break,
                            _ = tokio::time::sleep_until(next_build_at) => {}
                        }
                    }
                    next_build_at =
                        Instant::now() + Duration::from_millis(150 + fastrand::u64(0..=150));
                    1
                };

                for _ in 0..burst_count {
                    let cfg_task = cfg_clone.clone();
                    let q_task = q_clone_builder.clone();
                    let n_task = n_clone_builder.clone();
                    let in_flight_task = in_flight_clone.clone();
                    let stats_task = stats_builder.clone();
                    let brutal_state_builder = brutal_state_builder.clone();
                    let shutdown_task = shutdown_builder.clone();
                    let task_done_task = task_done_builder.clone();
                    let purge_gen_task = purge_gen_builder.clone();
                    let is_probe_task = is_probe_builder.clone();

                    in_flight_clone.fetch_add(1, Ordering::Relaxed);

                    tokio::spawn(async move {
                        if shutdown_task.load(Ordering::Relaxed) {
                            in_flight_task.fetch_sub(1, Ordering::SeqCst);
                            task_done_task.notify_waiters();
                            return;
                        }
                        let start = Instant::now();
                        // 建连时刻的代次快照 ([POOL-03]): 跨越 purge_idle 代次
                        // (含 try_lock 失败未清理) 的旧代次隧道在派发时被立即丢弃。
                        let build_gen = purge_gen_task.load(Ordering::SeqCst);
                        let update_time_offset = !is_probe_task.load(Ordering::Acquire);
                        match Self::connect_upstream(
                            &cfg_task,
                            &brutal_state_builder,
                            update_time_offset,
                        )
                        .await
                        {
                            Ok(tunnel) => {
                                let elapsed = start.elapsed().as_millis() as u64;
                                let unpaused = stats_task
                                    .write()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .record_latency(elapsed);
                                if unpaused {
                                    tracing::info!(
                                        "WarmPool: 建连成功, 恢复后台预热并重置认证失败计数"
                                    );
                                }

                                let mut q = q_task.lock().await;
                                if shutdown_task.load(Ordering::SeqCst)
                                    || build_gen < purge_gen_task.load(Ordering::SeqCst)
                                {
                                    drop(q);
                                    tokio::spawn(async move {
                                        let mut t = tunnel;
                                        let _ = t.writer.send_close_notify().await;
                                    });
                                    in_flight_task.fetch_sub(1, Ordering::SeqCst);
                                    task_done_task.notify_waiters();
                                    return;
                                }
                                q.push_back((build_gen, tunnel));
                                drop(q);
                                n_task.notify_one();
                                in_flight_task.fetch_sub(1, Ordering::SeqCst);
                                task_done_task.notify_waiters();
                                tracing::trace!("WarmPool: 预热连接就绪 ({}ms)", elapsed);
                            }
                            Err(e) => {
                                let is_auth = e.downcast_ref::<AuthFailure>().is_some();
                                let (just_paused, failures) = {
                                    let mut stats =
                                        stats_task.write().unwrap_or_else(|e| e.into_inner());
                                    let just_paused = stats.record_failure_typed(is_auth);
                                    (just_paused, stats.consecutive_failures)
                                };
                                if just_paused {
                                    tracing::warn!(
                                        "WarmPool: 连续认证失败达到 {} 次, 暂停后台预热 {}s (等待 purge_idle 或超时恢复)",
                                        AUTH_FAILURES_THRESHOLD,
                                        AUTH_PAUSE_DURATION.as_secs()
                                    );
                                }
                                in_flight_task.fetch_sub(1, Ordering::SeqCst);
                                // 失败日志限频 (对齐上游 v0.16.1): 2 的幂次才打一条, 避免连续失败刷屏
                                match failure_log_level(failures) {
                                    tracing::Level::ERROR => {
                                        error!("WarmPool: 上游连接失败: {:?}", e)
                                    }
                                    tracing::Level::WARN => {
                                        tracing::warn!("WarmPool: 上游连接失败: {:?}", e)
                                    }
                                    _ => {
                                        debug!("WarmPool: 上游连接失败: {:?}", e)
                                    }
                                }
                                task_done_task.notify_waiters();
                            }
                        }
                    });
                }
            }
        });

        pool
    }

    /// 安全终止连接池后台协程并清空所有未使用的预热连接 (防 FD 泄漏)
    pub fn shutdown(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        // 清理该池对应的 MuxSet 注册表项 ([NEW-01]): 防止已 shutdown 的池
        // 继续经 UDP-Mux 注册表被复用。
        crate::proxy::udp_mux::unregister_pool(self);
        // 同步递增清理代次: 即使下方 try_lock 竞争失败, 任何滞后入队/弹出的旧隧道
        // 也会被立即作废丢弃。
        self.purge_gen.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut q) = self.queue.try_lock() {
            let n = q.len();
            q.clear();
            tracing::info!("WarmPool: 已安全终止后台建连并清空 {n} 条预热连接");
        }
        self.notify.notify_waiters();
        // 快速停机: 唤醒 builder 的退避/阶梯/试探等待 (无需等退避期满)
        self.builder_shutdown_notify.notify_waiters();
    }

    /// 标记/取消探针模式: 探针连接池不会将收到的 `TIME_SYNC` 写入全局 `TIME_OFFSET`。
    pub fn set_probe_mode(&self, probe: bool) {
        self.is_probe.store(probe, Ordering::Release);
    }

    /// 移动端网络切换或亮屏唤醒时，立即清空空闲队列中的所有旧连接，
    /// 避免向已失效网卡/NAT超时的坏死 Socket 发包导致 RST 崩溃。
    /// 零 Runtime 异步上下文依赖，可在任何 JNI / Binder 系统回调线程安全调用。
    pub fn purge_idle(&self) {
        if let Ok(mut stats) = self.stats.write() {
            if stats.purge_auth_pause() {
                tracing::info!("WarmPool: purge_idle 触发, 恢复后台预热并重置认证失败计数");
            }
        }
        // 无条件递增代次 ([POOL-03]): 即使下方 try_lock 因锁竞争失败,
        // 下一次 pop_valid_tunnel() / refill_or_take() 也会立即丢弃旧代次隧道,
        // 不派发给业务 (修锁竞争静默丢弃清理的问题)。
        self.purge_gen.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut q) = self.queue.try_lock() {
            let n = q.len();
            q.clear();
            self.notify.notify_waiters();
            tracing::info!("WarmPool: 已冲刷 {n} 条空闲预热连接 (网络切换/自愈)");
        }
        // 需求唤醒: 池已清空, builder 可立即恢复补货 (唤醒退避/需求等待)
        self.demand_notify.notify_one();
    }

    /// 是否已停机 ([POOL-03]): shutdown 后 `get()` 必须立即返回 Err,
    /// 不得发起 on-demand 拨号, 也不得苦等 10s 后台补货。
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// 查询当前是否处于认证失败暂停状态
    pub fn is_auth_paused(&self) -> bool {
        let mut stats = self.stats.write().unwrap_or_else(|e| e.into_inner());
        let (paused, expired) = stats.check_auth_pause(Instant::now());
        if expired {
            tracing::info!(
                "WarmPool: 连续认证失败暂停已满 {}s, 自动恢复后台预热",
                AUTH_PAUSE_DURATION.as_secs()
            );
        }
        paused
    }

    /// [C1] 刷新活跃时间戳: `get()` 入口调用,
    /// 使停建闸口 ([`POOL_IDLE_PAUSE_SECS`]) 感知到流量恢复。
    pub(crate) fn refresh_last_active(&self) {
        self.last_active_ms.store(
            self.created_at.elapsed().as_millis() as u64,
            Ordering::Relaxed,
        );
    }

    /// 核心握手逻辑：建立 TCP 并包装 AEAD Crypto 层
    async fn connect_upstream(
        cfg: &PoolConfig,
        brutal_state: &BrutalState,
        update_time_offset: bool,
    ) -> Result<Tunnel> {
        // 建连 + 伪装握手 + 派生密钥: 默认物理 TCP; 配了 underlying 则经该出站拨号 (Mirage-over-X)。
        let (mut crypto_reader, mut crypto_writer) = match &cfg.underlying {
            Some(u) => Self::handshake_over_underlying(cfg, u).await?,
            None => Self::handshake_over_tcp(cfg, brutal_state).await?,
        };

        // 5. v0.4+ 协议: 收 server 主动下发的 TIME_SYNC 帧, 写入对应节点的每服务器 TIME_OFFSET.
        //    帧格式: [0x01 type][proto_ver][8B u64 BE server unix sec] = 10 字节
        //    v0.15 改为 fail-closed: v0.15 服务端恒发 TIME_SYNC, 超时 / 解密失败 / 非预期帧
        //    均直接返回错误放弃该连接。v0.17.13 起按流累积收满 10 字节 (兼容 tls_padding 拆包与前导空记录)。
        // proto_ver 0x02 = 服务端开了 cipher agility; >= 0x03 = 服务端开了 Class 1 统一能力协商。
        let server_key = cfg_server_key(cfg);
        // [A3] 控制帧超时对齐上游 v0.18.0: 基准 10s ± 2s 抖动 (8–12s), 不再硬编码 3s。
        let time_sync_timeout = control_frame_timeout();
        let time_sync_mode =
            match recv_exact_control_frame(&mut crypto_reader, 10, time_sync_timeout).await {
                Ok(data) => {
                    process_time_sync_frame_opt_for(&data, update_time_offset, Some(&server_key))?
                }
                Err(RecvControlError::Reader(e)) => {
                    // 解密失败 = 服务端很可能拒了本次认证、把连接转发到了伪装站, 我们却在用
                    // 密码派生的会话密钥去解伪装站的 TLS 流量 → 解不开。这是"认证没过"的信号。
                    // 池子每次补货都会撞到, 故只详细提示一次 (避免刷屏)。
                    static HINTED: std::sync::atomic::AtomicBool =
                        std::sync::atomic::AtomicBool::new(false);
                    if !HINTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        // 统一诊断文案 (与服务端 control.rs 共用, 见 hello_auth::session_decrypt_failure_hint)。
                        tracing::warn!(
                            "隧道认证疑似失败 (TIME_SYNC 解密失败: {:?})。{}",
                            e,
                            crate::crypto::hello_auth::session_decrypt_failure_hint()
                        );
                    } else {
                        tracing::debug!("TIME_SYNC: recv failed: {:?}", e);
                    }
                    return Err(AuthFailure(format!("TIME_SYNC 接收/解密失败: {:?}", e)).into());
                }
                Err(RecvControlError::Format(msg)) => {
                    tracing::warn!("TIME_SYNC: unexpected frame ({msg})");
                    return Err(AuthFailure(format!("TIME_SYNC 非预期帧 ({msg})")).into());
                }
                Err(RecvControlError::Timeout) => {
                    tracing::warn!(
                        "TIME_SYNC: 等待服务端时间帧超时 ({}ms), 放弃建连 (fail-closed)",
                        time_sync_timeout.as_millis()
                    );
                    // 网络超时不是认证失败, 不得计入 auth_tracker 的认证失败计数
                    anyhow::bail!("TIME_SYNC 等待超时 ({}ms)", time_sync_timeout.as_millis());
                }
            };

        // 6. 控制阶段按 proto_ver 分派: Legacy 无协商; CipherAgility 走旧 CIPHER_NEGO/CIPHER_ACK;
        //    Cap (>= 0x03) 走单轮 CAP_REQ/CAP_ACK 统一协商 (客户端无条件支持, 无需开关)。
        //    协商均在加密 ChaCha20 信道内完成, ClientHello 未动 (指纹不变)。
        //    v0.15 fail-closed: 已发协商帧后, ACK 超时 / 格式异常 / recv 错误 / agreed 非子集
        //    均直接报错断开, 避免两端密钥或密码套件状态不同步导致死隧道入池。
        let mut negotiated_max_age: Option<u64> = None;
        match time_sync_mode {
            TimeSyncMode::Legacy => {}
            TimeSyncMode::CipherAgility => {
                // 仅服务端广播 0x02 时: 发 CIPHER_NEGO(本机AES), 读 CIPHER_ACK, 两端 rekey。
                let nego = crate::crypto::cipher::build_cipher_nego(
                    crate::crypto::cipher::local_supports_aes(),
                );
                crypto_writer
                    .send_data(&nego)
                    .await
                    .map_err(|e| anyhow::anyhow!("cipher agility: 发送 CIPHER_NEGO 失败: {e}"))?;
                let cipher_ack_timeout = control_frame_timeout();
                let ack = match recv_exact_control_frame(&mut crypto_reader, 2, cipher_ack_timeout)
                    .await
                {
                    Ok(ack) => ack,
                    Err(RecvControlError::Reader(e)) => {
                        tracing::warn!("cipher agility: 接收 CIPHER_ACK 失败: {e}");
                        anyhow::bail!("cipher agility: 接收 CIPHER_ACK 失败: {e}");
                    }
                    Err(RecvControlError::Format(msg)) => {
                        tracing::warn!("cipher agility: CIPHER_ACK 格式异常 ({msg})");
                        anyhow::bail!("cipher agility: CIPHER_ACK 格式异常 ({msg})");
                    }
                    Err(RecvControlError::Timeout) => {
                        tracing::warn!(
                            "cipher agility: 等待 CIPHER_ACK 超时 ({}ms)",
                            cipher_ack_timeout.as_millis()
                        );
                        anyhow::bail!(
                            "cipher agility: 等待 CIPHER_ACK 超时 ({}ms)",
                            cipher_ack_timeout.as_millis()
                        );
                    }
                };
                if let Some(final_cipher) = crate::crypto::cipher::parse_cipher_ack(&ack) {
                    if final_cipher != crypto_writer.cipher() {
                        crypto_writer.rekey(final_cipher);
                        crypto_reader.rekey(final_cipher);
                    }
                    tracing::debug!("cipher agility 协商为 {:?}", final_cipher);
                } else {
                    tracing::warn!("cipher agility: CIPHER_ACK 格式异常");
                    anyhow::bail!("cipher agility: CIPHER_ACK 格式异常");
                }
            }
            TimeSyncMode::Cap => {
                negotiated_max_age = negotiate_cap(&mut crypto_reader, &mut crypto_writer).await?;
            }
        }

        let mut tunnel = Tunnel::new(crypto_reader, crypto_writer);
        if let Some(age) = negotiated_max_age {
            // CAP_IDLE_HINT 命中: 按服务端生效 reap 覆盖空闲回收寿命 (严格小于 reap)。
            tunnel.set_max_age_sec(age);
        }
        Ok(tunnel)
    }

    /// 物理 TCP 建连 + 伪装握手 + 派生密钥 (默认路径; 带 brutal/nodelay/裸 fd 快路径, Tcp 变体)。
    ///
    /// 手动建 socket 并 **connect 之前** 调用 protect hook (Android VPNService 必须
    /// protect 隧道 socket, 否则 SYN 走 0.0.0.0/0→tun0 路由形成环路: 隧道连接触发新
    /// 隧道连接, 无限递归, 全部连接失败)。
    async fn handshake_over_tcp(
        cfg: &PoolConfig,
        brutal_state: &BrutalState,
    ) -> Result<(CryptoReader<TunnelRead>, CryptoWriter<TunnelWrite>)> {
        let addr = crate::net_util::join_host_port(&cfg.server_host, cfg.server_port);
        use std::net::SocketAddr;
        use std::os::unix::io::AsRawFd;

        // 解析服务器地址 (v4 优先, 与上游 connect_smart 一致的策略)。
        let mut addrs: Vec<SocketAddr> = tokio::net::lookup_host(&addr).await?.collect();
        addrs.sort_by_key(|a| if a.is_ipv4() { 0 } else { 1 });

        let mut last_err: Option<anyhow::Error> = None;
        let mut stream: Option<tokio::net::TcpStream> = None;
        for a in addrs {
            let sock = match a {
                SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
                SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
            }?;
            let raw_fd = sock.as_raw_fd();
            // 启用 TCP KeepAlive 并显式指定移动蜂窝网 NAT 活跃参数 (15s 探测, 5s 间隔, 3次重试, 击穿 30s CGNAT 阈值)
            // + TCP_USER_TIMEOUT 12s 重传硬上限 (详见 apply_tunnel_tcp_timeouts)
            let _ = sock.set_keepalive(true);
            #[cfg(unix)]
            {
                apply_tunnel_tcp_timeouts(raw_fd);
                // TCP MSS Clamping: 限制隧道 Socket 的 MSS，杜绝蜂窝网络 PMTU 黑洞
                let mss: libc::c_int = if a.is_ipv4() { 1360 } else { 1340 };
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
            // ⚠️ protect 必须在 connect 之前 (SO_MARK 影响路由选择)
            crate::protect::protect(raw_fd);
            // Brutal 拥塞控制 (仅 config 配了 brutal_rate_mbps 时): 直接对裸 fd 设置。
            if brutal_state.configured_rate.is_some() {
                let current_rate = brutal_state
                    .current_rate
                    .load(std::sync::atomic::Ordering::Relaxed);
                crate::proxy::brutal::apply_brutal(sock.as_raw_fd(), current_rate);
            }
            // 8s 超时: 黑洞路由 (丢 SYN 不回 RST) 下 connect 会挂到内核 tcp_syn_retries (~127s)。
            match timeout(Duration::from_secs(8), sock.connect(a)).await {
                Ok(Ok(s)) => {
                    stream = Some(s);
                    break;
                }
                Ok(Err(e)) => {
                    last_err = Some(anyhow::anyhow!("connect {addr}: {e}"));
                    continue;
                }
                Err(_) => {
                    last_err = Some(anyhow::anyhow!(
                        "connect to {addr} timed out (8s, 黑洞路由?)"
                    ));
                    continue;
                }
            }
        }
        let stream = stream.ok_or_else(|| {
            last_err.unwrap_or_else(|| anyhow::anyhow!("connect to {addr} failed"))
        })?;
        stream.set_nodelay(true)?; // 关 Nagle, 降首包延迟
                                   // [B3] 对齐上游 v0.18.0: 限制内核未发送队列 16KB, 防发送缓冲膨胀恶化弱网交互延迟 (best-effort)。
        crate::net_util::set_tcp_notsent_lowat(
            stream.as_raw_fd(),
            crate::net_util::TUNNEL_TCP_NOTSENT_LOWAT,
        );

        let (mut read_half, mut write_half) = stream.into_split();
        let hs = Self::do_fake_tls(&mut read_half, &mut write_half, cfg).await?;
        // 恒 Tcp 变体 (保留 try_read 探活 + 裸 fd 调 brutal)。PFS 开时走 ecdh 派生。
        Ok(match hs.ecdh {
            Some(ecdh) => create_crypto_pair_pfs(
                TunnelRead::Tcp(read_half),
                TunnelWrite::Tcp(write_half),
                &cfg.password,
                &hs.client_random,
                &hs.server_random,
                &ecdh,
                true,
            ),
            None => create_crypto_pair(
                TunnelRead::Tcp(read_half),
                TunnelWrite::Tcp(write_half),
                &cfg.password,
                &hs.client_random,
                &hs.server_random,
                true,
            ),
        })
    }

    /// 经 underlying 出站拨号 server:port (Mirage-over-X 链式): 无裸 fd → 无 brutal/nodelay,
    /// 底层拥塞控制由 underlying 出站负责。返回 Boxed 变体隧道。
    async fn handshake_over_underlying(
        cfg: &PoolConfig,
        underlying: &Arc<OutboundNode>,
    ) -> Result<(CryptoReader<TunnelRead>, CryptoWriter<TunnelWrite>)> {
        let target = Address::Domain(cfg.server_host.clone(), cfg.server_port);
        let out = timeout(Duration::from_secs(15), underlying.connect(&target))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "经 underlying 连 {}:{} 超时 (15s)",
                    cfg.server_host,
                    cfg.server_port
                )
            })??;
        let (mut read_half, mut write_half) = tokio::io::split(out);
        let hs = Self::do_fake_tls(&mut read_half, &mut write_half, cfg).await?;
        Ok(match hs.ecdh {
            Some(ecdh) => create_crypto_pair_pfs(
                TunnelRead::Boxed(Box::new(read_half)),
                TunnelWrite::Boxed(Box::new(write_half)),
                &cfg.password,
                &hs.client_random,
                &hs.server_random,
                &ecdh,
                true,
            ),
            None => create_crypto_pair(
                TunnelRead::Boxed(Box::new(read_half)),
                TunnelWrite::Boxed(Box::new(write_half)),
                &cfg.password,
                &hs.client_random,
                &hs.server_random,
                true,
            ),
        })
    }

    /// 伪装 TLS 握手 (发带 token 的 ClientHello / 读 server flight / 发假 Finished tail)。
    /// 返回 client_random (会话密钥派生的 salt) + 可选 ecdh (PFS 开时)。
    /// 对任意字节流生效 (物理 TCP / underlying 流)。
    async fn do_fake_tls<Rd, Wr>(
        rh: &mut Rd,
        wh: &mut Wr,
        cfg: &PoolConfig,
    ) -> Result<ClientHandshake>
    where
        Rd: tokio::io::AsyncRead + Unpin,
        Wr: tokio::io::AsyncWrite + Unpin,
    {
        // v0.15 协议新鲜性: 先定 ClientHello.random (PFS 时 = 客户端临时公钥的 Elligator2 表示),
        // 再以它为 bind 生成 token (与上游 mirage-rs pool::do_fake_tls 一致)。
        let (ephemeral, client_random) = if cfg.pfs {
            let e = crate::crypto::pfs::Ephemeral::generate()?;
            let pk = e.public;
            (Some(e), pk)
        } else {
            let mut r = [0u8; 32];
            rand::fill(&mut r);
            (None, r)
        };
        let server_key = cfg_server_key(cfg);
        let token = crate::crypto::hello_auth::make_session_token_for(
            &cfg.password,
            &client_random,
            Some(&server_key),
        );
        let hello_bytes = crate::crypto::tls_raw::build_client_hello_with_random(
            &cfg.camouflage_host,
            &token,
            &client_random,
        );
        wh.write_all(&hello_bytes).await?;
        wh.flush().await?;
        // read_server_handshake 在 server_random 全 0 时已 fail-closed 报错。
        let handshake = read_server_handshake(rh).await?;
        // 伪造 Client Finished 长度随协商套件 (0x1302 → 69B 体, 其余 53B), 与服务端结构化校验一致。
        let tail_bytes = crate::crypto::tls_raw::build_fake_client_tail(handshake.cipher_suite);
        wh.write_all(&tail_bytes).await?;
        wh.flush().await?;
        let server_random = handshake.server_random;
        // PFS: 与服务端临时公钥 (= server_random 的 Elligator2 表示) 做 ECDH 得共享秘密。
        let ecdh = match ephemeral {
            Some(e) => Some(e.agree(&server_random)?),
            None => None,
        };
        Ok(ClientHandshake {
            client_random,
            server_random,
            ecdh,
        })
    }

    /// O(1) 复杂度提取连接.
    ///
    /// 如果队列有现成连接, 0 延迟返回. 队列空时挂起等待 `notify` 唤醒.
    ///
    /// ★ 10s 超时硬上限 (修 bug: 雪崩) — 之前签名是 `-> Tunnel` infallible,
    /// builder 上游死后只 log + sleep 重试, 永不调 notify_one. 每个 pool.get()
    /// 死等, 浏览器请求堆积成百上千 → FD 耗尽 OOM. 现在返回 `Result<Tunnel>`,
    /// 10s 还拿不到就报错让调用方放弃这次请求, 不堆积.
    ///
    /// 反馈式弹性 (v0.4.2+) 仪表化: 入口记录开始时间, 拿到 tunnel 后若总耗时
    /// \> 50ms 计一次 wait_event. Manager task 用此比率决定下周期 target 调整.
    /// 从空闲队列中弹出一个未过期且健康的隧道 (0 延迟)。
    async fn pop_valid_tunnel(&self) -> Option<Tunnel> {
        let mut q = self.queue.lock().await;
        if self.is_shutdown() {
            q.clear();
            return None;
        }
        // 在持有队列锁后读取最新 purge_gen, 避免「读旧 gen → 并发 purge_idle 递增 gen →
        // 拿到队列锁后仍放行旧代次隧道」的窗口竞态。
        let cur_gen = self.purge_gen.load(Ordering::SeqCst);
        // LIFO (pop_back): 优先派发最新鲜 (最近入队) 的隧道。队列最老一条已接近
        // max_age (20–30s) 过期边缘, 易被蜂窝 CGNAT 静默掉表; 新隧道预期可用寿命
        // 更长、派发给活跃业务的价值更高, 老隧道留给 sweeper 按 max_age 回收。
        while let Some((gen, tunnel)) = q.pop_back() {
            // 旧代次隧道 (purge_idle 递增代次前入队, 含 try_lock 失败未及清理的):
            // 立即丢弃并关闭, 不派发给业务 ([POOL-03])。
            if gen < cur_gen {
                tracing::debug!("WarmPool: 丢弃旧代次空闲隧道 (已冲刷, 不派发业务)");
                tokio::spawn(async move {
                    let mut t = tunnel;
                    let _ = t.writer.send_close_notify().await;
                });
                continue;
            }
            if tunnel.created_at.elapsed().as_secs() > tunnel.max_age_sec {
                tracing::debug!(
                    "Tunnel reached max age ({}s), gracefully closing",
                    tunnel.created_at.elapsed().as_secs()
                );
                tokio::spawn(async move {
                    let mut t = tunnel;
                    let _ = t.writer.send_close_notify().await;
                });
                continue;
            }
            if tunnel.is_stale() {
                tracing::debug!("WarmPool: discarded stale tunnel (FIN/RST before dispatch)");
                tokio::spawn(async move {
                    let mut t = tunnel;
                    let _ = t.writer.send_close_notify().await;
                });
                continue;
            }
            return Some(tunnel);
        }
        None
    }

    /// 阻塞等待空闲队列就绪。
    async fn wait_for_queue(&self) -> Result<Tunnel> {
        loop {
            // 停机检查 ([POOL-03]): shutdown 后立即返回 Err, 不苦等 10s。
            if self.is_shutdown() {
                return Err(anyhow::anyhow!("pool is shutdown"));
            }
            // 先注册并 enable waiter, 再复核 shutdown 与队列: 彻底消除
            // 「检查空队列后、首次 poll notified 前发生 shutdown()/notify_waiters()」的丢失唤醒。
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_shutdown() {
                return Err(anyhow::anyhow!("pool is shutdown"));
            }
            if let Some(tunnel) = self.pop_valid_tunnel().await {
                return Ok(tunnel);
            }
            notified.await;
            // 唤醒后立即复查: shutdown() 会 notify_waiters, 挂起请求必须立即退出。
            if self.is_shutdown() {
                return Err(anyhow::anyhow!("pool is shutdown"));
            }
        }
    }

    /// O(1) 复杂度提取连接.
    ///
    /// 1. 队列有现成连接时 0 延迟直接返回。
    /// 2. 突发高并发 (例如社交 App 同时加载 10-20 张图片) 导致预热池瞬间耗尽时:
    ///    立即发起并行的即时拨号 (On-Demand Dial)，同时与后台补货队列竞争 (Select Race)！
    ///    彻底消除单协程阶梯排队导致的"图片逐个断断续续加载"卡顿。
    pub async fn get(&self) -> Result<Tunnel> {
        // 停机检查 ([POOL-03]): shutdown 后立即返回 Err,
        // 不发起 on-demand 拨号, 也不苦等 10s。
        if self.is_shutdown() {
            return Err(anyhow::anyhow!("pool is shutdown"));
        }
        // [C1] get() 入口立即刷新活跃时间戳并唤醒 builder:
        // 空闲停建闸口暂停预热后, 首波请求即刻恢复补货;
        // 下方 on-demand 即时拨号继续以 0 阻塞承接首波请求。
        self.refresh_last_active();
        self.demand_notify.notify_one();
        self.metrics.total_gets.fetch_add(1, Ordering::Relaxed);
        let wait_start = Instant::now();

        // 路径 1: 0ms 直接命中预热就绪隧道
        if let Some(tunnel) = self.pop_valid_tunnel().await {
            return Ok(tunnel);
        }
        // 池空: 立即通知 builder 需求 (唤醒其退避等待), 尽快开始补货
        self.demand_notify.notify_one();

        // [POOL-02] 冷池认证失败熔断: auth_pause 生效期间不得绕过熔断发起 on-demand
        // 并行重拨 (否则错误凭据被并行拨号高频捶打, 熔断形同虚设)。
        // [A4] 但为避免熔断把冷池锁死成 90s 死区, 每 30s 放行 1 次低频自愈探测
        // (单并发: 门控先消费再放行); 探测成功经 record_latency → record_success
        // 立即解除熔断, 失败则刷新 last_probe_at 继续熔断。
        let mut recovery_probe = false;
        if self.is_auth_paused() {
            let allow_probe = {
                let mut stats = self.stats.write().unwrap_or_else(|e| e.into_inner());
                stats.auth_tracker.should_allow_probe(Instant::now())
            };
            if !allow_probe {
                return Err(anyhow::anyhow!("pool is auth paused"));
            }
            recovery_probe = true;
            tracing::info!(
                "WarmPool: 认证熔断期内放行 1 次低频自愈探测 ({}s 限频, 单并发)",
                AUTH_PAUSE_PROBE_INTERVAL.as_secs()
            );
        }

        // 路径 2: 预热池耗尽 → 即时并行拨号 (信号量限流) + 与后台补货竞争
        //
        // 并发拨号限流: 用信号量把瞬时同时进行的 On-Demand 握手限制在
        // clamp(pool_size, 4, 16) 条内, 避免 20 张图片瞬间喷 20 条 TLS 握手
        // (thundering herd: 客户端 CPU/带宽冲击 + 服务端 accept 压力)。
        // 信号量满(已有 16 条在拨号)时, 本条请求不再新起拨号, 只等后台补货。
        let cfg = self.cfg.clone();
        let brutal = self.brutal_state.clone();
        let stats = self.stats.clone();
        let is_probe = self.is_probe.clone();
        let created_at = self.created_at;
        let last_auth_fail_ms = self.on_demand_last_auth_fail_ms.clone();
        let permit = self.on_demand_sem.clone().try_acquire_owned().ok();
        // on-demand 建连时刻的代次快照 ([POOL-03]): 回流时若已跨越 purge 代次,
        // 该隧道会在派发时被丢弃。
        let build_gen = self.purge_gen.load(Ordering::SeqCst);

        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let Some(permit) = permit else {
                // 并发拨号已满: 不新起 on-demand, 等后台补货队列
                return self.wait_for_queue().await;
            };

            let on_demand = async move {
                // permit 在此持有: block 结束 drop → 信号量释放 (允许下一条 on-demand)
                let _permit = permit;
                let start = Instant::now();
                let update_time_offset = !is_probe.load(Ordering::Acquire);
                let res = Box::pin(Self::connect_upstream(&cfg, &brutal, update_time_offset)).await;
                match &res {
                    Ok(_) => {
                        let elapsed = start.elapsed().as_millis() as u64;
                        let unpaused = stats
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .record_latency(elapsed);
                        if unpaused {
                            tracing::info!(
                                "WarmPool: on-demand 建连成功, 解除认证暂停并重置失败计数"
                            );
                        }
                        debug!("WarmPool: On-Demand 即时建连就绪 ({}ms)", elapsed);
                    }
                    Err(e) => {
                        // [POOL-02] on-demand 重拨失败同样计入失败/认证熔断统计,
                        // 与 builder 同口径 (AuthFailure downcast); 但对认证失败做 2s 突发去抖,
                        // 防止冷池并发 16 条拨号在单次瞬态丢包中瞬间凑满 5/5 触发熔断。
                        let is_auth = e.downcast_ref::<AuthFailure>().is_some();
                        let should_record = if is_auth {
                            const AUTH_FAIL_DEBOUNCE_MS: u64 = 2_000;
                            let now_ms =
                                (created_at.elapsed().as_millis() as u64).saturating_add(1);
                            let mut prev = last_auth_fail_ms.load(Ordering::Acquire);
                            loop {
                                if prev != 0 && now_ms.saturating_sub(prev) < AUTH_FAIL_DEBOUNCE_MS
                                {
                                    break false;
                                }
                                match last_auth_fail_ms.compare_exchange_weak(
                                    prev,
                                    now_ms,
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                ) {
                                    Ok(_) => break true,
                                    Err(actual) => prev = actual,
                                }
                            }
                        } else {
                            true
                        };
                        if should_record {
                            let just_paused = {
                                let mut stats = stats.write().unwrap_or_else(|e| e.into_inner());
                                stats.record_failure_typed(is_auth)
                            };
                            if just_paused {
                                tracing::warn!(
                                    "WarmPool: on-demand 重拨连续认证失败达阈值, 进入熔断暂停"
                                );
                            }
                        }
                        if recovery_probe {
                            // [A4] 自愈探测失败: 刷新探测时刻, 下次探测再等满 30s (限频防抖)。
                            let mut stats = stats.write().unwrap_or_else(|e| e.into_inner());
                            stats.auth_tracker.record_probe_failure(Instant::now());
                        }
                    }
                }
                res
            };

            tokio::select! {
                res_demand = on_demand => {
                    match res_demand {
                        Ok(tunnel) => {
                            if wait_start.elapsed() > Duration::from_millis(50) {
                                self.metrics.wait_events.fetch_add(1, Ordering::Relaxed);
                            }
                            // 回流策略: 队列未达目标水位时, on-demand 连接先沉淀进池
                            // (后续请求复用, 平滑对外流量形态), 再从池取一条返回
                            self.refill_or_take(tunnel, build_gen).await
                        }
                        Err(e) => {
                            debug!("WarmPool: On-demand 建连失败, 回落等待池: {e}");
                            self.wait_for_queue().await
                        }
                    }
                }
                res_pool = self.wait_for_queue() => {
                    if wait_start.elapsed() > Duration::from_millis(50) {
                        self.metrics.wait_events.fetch_add(1, Ordering::Relaxed);
                    }
                    res_pool
                }
            }
        })
        .await;

        match result {
            Ok(Ok(tunnel)) => Ok(tunnel),
            Ok(Err(e)) => {
                self.metrics.wait_events.fetch_add(1, Ordering::Relaxed);
                Err(e)
            }
            Err(_) => {
                self.metrics.wait_events.fetch_add(1, Ordering::Relaxed);
                anyhow::bail!("pool.get() timed out after 10s — upstream likely unreachable")
            }
        }
    }

    /// On-Demand 建连成功后的回流策略:
    /// - 队列未达目标水位 → 连接沉淀进池 (后续请求复用, 避免每波突发都全新建握手),
    ///   再从池取一条**健康**连接返回 (pop_valid_tunnel 跳过 stale);
    /// - 池已满 → 直接使用本连接。
    async fn refill_or_take(&self, tunnel: Tunnel, build_gen: u64) -> Result<Tunnel> {
        if self.is_shutdown() {
            return Err(anyhow::anyhow!("pool is shutdown"));
        }
        let should_refill = {
            let q = self.queue.lock().await;
            q.len() < self.target_size.load(Ordering::Relaxed)
        };
        if should_refill {
            {
                let mut q = self.queue.lock().await;
                q.push_back((build_gen, tunnel));
            }
            // ⚠️ 回流必须 notify: 否则 wait_for_queue 里挂起的请求不被唤醒,
            //    池子补充了也拿不到 (实测 20 请求渐进到 8s 的根因之一)
            self.notify.notify_one();
            // 从池取一条健康连接 (可能取到刚回流的新连接, 也可能取到后台补货的;
            // 刚回流的是健康的, 因此池里至少一条可用)
            if let Some(t) = self.pop_valid_tunnel().await {
                return Ok(t);
            }
            // pop_valid_tunnel 只在队列全 stale 时返回 None —— 刚回流一条健康连接,
            // 理论不可能; 兜底退化为直接拨号等待 (极罕见)
            return self.wait_for_queue().await;
        }
        Ok(tunnel)
    }

    pub async fn update_brutal_rate(&self, new_rate: u64) {
        self.brutal_state
            .current_rate
            .store(new_rate, std::sync::atomic::Ordering::Relaxed);

        // ⚠️ 修 F2 (fd 复用竞态): 旧实现先把裸 fd 收集进 Vec、出锁后再 spawn_blocking
        // setsockopt。快照与 syscall 之间, idle tunnel 可能被 get() 弹出并 Drop(关 fd)、
        // 或 active tunnel 的 ActiveFdGuard Drop 移除 → fd 号被内核回收给**另一条**连接,
        // setsockopt 把 brutal CC 误套到无关 socket 上。
        //
        // 修法: 持锁期间直接 setsockopt。①持 queue 锁时 idle tunnel 无法被 get() 弹出关闭;
        // ②持 active_fds 锁时 ActiveFdGuard::drop (同锁 remove) 被阻塞 → handler 卡在
        // drop(_guard) 无法继续 drop tunnel → fd 保持存活。setsockopt 是 µs 级非阻塞
        // syscall, update_brutal_rate 仅 RTT 反馈循环 >5% 变化时触发 (秒级, 且 brutal
        // 默认关), 持锁批量执行开销可忽略, 无跨 .await 持锁。
        let mut total = 0usize;
        {
            let q = self.queue.lock().await;
            for (_gen, t) in q.iter() {
                // 物理 TCP 隧道 → Some(fd) 调 brutal。嵌套 (Mirage-over-X, Boxed) 隧道也在池里但
                // 无裸 fd → None → 跳过 brutal (其拥塞控制由 underlying 出站的物理层负责)。
                if let Some(fd) = t.get_raw_fd() {
                    crate::proxy::brutal::set_brutal_rate(fd, new_rate, 0); // 客户端出站不分组
                }
                total += 1;
            }
        }
        if let Ok(actives) = self.brutal_state.active_fds.lock() {
            for &fd in actives.iter() {
                crate::proxy::brutal::set_brutal_rate(fd, new_rate, 0); // 客户端出站不分组
                total += 1;
            }
        }
        tracing::debug!(
            "Updated Brutal rate to {} bps for {} tunnels (idle + active)",
            new_rate,
            total
        );
    }

    pub fn active_fd_guard(&self, fd: i32) -> ActiveFdGuard {
        if let Ok(mut lock) = self.brutal_state.active_fds.lock() {
            lock.insert(fd);
        }
        ActiveFdGuard {
            state: self.brutal_state.clone(),
            fd,
        }
    }

    /// 采样连接池当前可用连接的 TCP 平滑 RTT (微秒)。
    /// 同时扫描活跃传输套接字 (active_fds) 与空闲预热连接 (queue)，优先选用最近有
    /// ACK 交互的 ESTABLISHED 连接（最小 `last_ack_recv` 的 5s 窗口内），避免长期静默的
    /// push / UDP-Mux 长连接冻结 RTT 读数。基于内核 getsockopt(TCP_INFO)，无需 root 或 eBPF。
    pub fn sample_tcp_rtt_us(&self) -> Option<u32> {
        const TCP_ESTABLISHED: u8 = 1;
        let mut samples: Vec<(u32, u32)> = Vec::new();
        let mut collect_fd = |fd: i32| {
            if let Ok(info) = crate::proxy::brutal::get_tcp_info(fd) {
                if info.state == TCP_ESTABLISHED && info.rtt > 0 {
                    samples.push((info.rtt, info.last_ack_recv));
                }
            }
        };

        if let Ok(actives) = self.brutal_state.active_fds.lock() {
            for &fd in actives.iter() {
                collect_fd(fd);
            }
        }
        if let Ok(q) = self.queue.try_lock() {
            for (_gen, t) in q.iter() {
                if let Some(fd) = t.get_raw_fd() {
                    collect_fd(fd);
                }
            }
        }
        select_freshest_rtt_us(&samples)
    }

    /// 动态热更新连接池目标与最大容量 (零停机、无需重建底层引擎与销毁已有 Fake-IP/连接)
    pub fn set_pool_size(&self, new_size: usize) {
        let size = new_size.max(1);
        let old_max = self.max_size.swap(size, Ordering::Relaxed);
        let cur = self.target_size.load(Ordering::Relaxed);
        let new_target = if size > old_max {
            // 容量上限上调（如亮屏/突发高并发）：迅速抬升初始水位至至少 size / 2，缩短冷启动爬坡延迟
            cur.max(size / 2).min(size).max(1)
        } else {
            // 容量上限下调（如息屏低功耗模式）：平滑收敛至新上限
            cur.min(size).max(1)
        };
        self.target_size.store(new_target, Ordering::Relaxed);
        self.notify.notify_waiters();
        // 扩容/抬升水位 (如息屏缩容后亮屏扩回目标容量): 立即唤醒 builder 补池,
        // 不干等 50ms 轮询或失败退避期满。
        if size > old_max || new_target > cur {
            self.demand_notify.notify_one();
        }
        tracing::info!("[WarmPool] 动态调整连接池容量上限: {size} (原上限: {old_max}, 当前目标水位: {new_target})");
    }

    pub fn get_pool_size(&self) -> usize {
        self.max_size.load(Ordering::Relaxed)
    }
}

impl Drop for WarmPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 从 `(rtt_us, last_ack_recv_ms)` 样本中选出最近活跃窗口（最小 `last_ack_recv` + 5s）内
/// 套接字的平均平滑 RTT（微秒），避免静默长连接阻塞更新。
pub(crate) fn select_freshest_rtt_us(samples: &[(u32, u32)]) -> Option<u32> {
    const FRESH_WINDOW_MS: u32 = 5_000;
    let min_ack = samples.iter().map(|&(_, ack)| ack).min()?;
    let cutoff = min_ack.saturating_add(FRESH_WINDOW_MS);
    let mut sum = 0u64;
    let mut count = 0u64;
    for &(rtt, ack) in samples {
        if ack <= cutoff {
            sum += rtt as u64;
            count += 1;
        }
    }
    (count > 0).then(|| (sum / count) as u32)
}

#[cfg(test)]
mod rtt_sampling_tests {
    use super::select_freshest_rtt_us;

    #[test]
    fn empty_samples_returns_none() {
        assert_eq!(select_freshest_rtt_us(&[]), None);
    }

    #[test]
    fn dormant_mux_or_push_socket_does_not_poison_fresh_sample() {
        // 静默 6 分钟的 UDP-Mux/Push 长连接 (12ms) vs 刚建连/传输的套接字 (130ms)
        let samples = [(12_000, 360_000), (130_000, 2_000)];
        assert_eq!(select_freshest_rtt_us(&samples), Some(130_000));
    }

    #[test]
    fn averages_samples_within_fresh_window() {
        let samples = [(100_000, 100), (120_000, 2_500), (12_000, 20_000)];
        assert_eq!(select_freshest_rtt_us(&samples), Some(110_000));
    }
}

#[cfg(test)]
mod warm_pool_dispatch_tests {
    use super::*;

    /// 建一对 loopback TCP 并包成 Tunnel (服务端静默不发数据 = 健康;
    /// is_stale 只读裸 socket 就绪态, 不需真握手)。
    async fn make_loopback_tunnel() -> (Tunnel, tokio::net::TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (cr, cw) = client.into_split();
        let (reader, writer) = create_crypto_pair(
            TunnelRead::Tcp(cr),
            TunnelWrite::Tcp(cw),
            "pw",
            &[0u8; 32],
            &[1u8; 32],
            true,
        );
        (Tunnel::new(reader, writer), server)
    }

    fn test_pool() -> WarmPool {
        let cfg = Arc::new(PoolConfig {
            server_host: "127.0.0.1".to_string(),
            server_port: 8443,
            password: "test".to_string(),
            camouflage_host: "example.com".to_string(),
            pool_size: 4,
            underlying: None,
            pfs: false,
        });
        let bs = Arc::new(BrutalState {
            configured_rate: None,
            current_rate: Arc::new(AtomicU64::new(0)),
            base_rtt: None,
            active_fds: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        });
        WarmPool::new(cfg, bs)
    }

    /// LIFO 派发语义: 先入队的旧隧道与后入队的新隧道同在池中时,
    /// pop_valid_tunnel 必须先弹出后入队的新隧道 (最新鲜、离 max_age 过期边缘最远),
    /// 老隧道留在队列交 sweeper 回收。
    #[tokio::test]
    async fn pop_valid_tunnel_dispatches_freshest_first() {
        let pool = test_pool();

        // 先入队较旧隧道, 间隔 20ms 再入队较新隧道 (区分 created_at)。
        let (old_tunnel, _old_server) = make_loopback_tunnel().await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let (new_tunnel, _new_server) = make_loopback_tunnel().await;
        let new_created_at = new_tunnel.created_at;

        let mut q = pool.queue.lock().await;
        q.push_back((0, old_tunnel));
        q.push_back((0, new_tunnel));
        drop(q);

        let popped = pool
            .pop_valid_tunnel()
            .await
            .expect("池中应有健康隧道可弹出");
        assert_eq!(
            popped.created_at, new_created_at,
            "LIFO: 应优先派发最后入队 (最新鲜) 的隧道"
        );

        pool.shutdown();
    }

    /// Linux 下给真实 TcpSocket 设置隧道超时参数后,
    /// getsockopt 读回 TCP_USER_TIMEOUT 等于 12_000ms。
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn tunnel_user_timeout_roundtrip_on_real_socket() {
        use std::os::unix::io::AsRawFd;
        let sock = tokio::net::TcpSocket::new_v4().unwrap();
        apply_tunnel_tcp_timeouts(sock.as_raw_fd());

        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: sock 持有有效 socket fd。
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_USER_TIMEOUT,
                &mut val as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt(TCP_USER_TIMEOUT) 应成功");
        assert_eq!(val, TUNNEL_TCP_USER_TIMEOUT_MS);
        assert_eq!(TUNNEL_TCP_USER_TIMEOUT_MS, 12_000);
    }

    /// 回归 [POOL-03]: `shutdown()` 后 `get()` 必须立即返回 Err ——
    /// 不发起 on-demand 拨号, 也不苦等 10s 后台补货。
    #[tokio::test]
    async fn get_after_shutdown_returns_err_immediately() {
        let pool = test_pool();
        assert!(!pool.is_shutdown());
        pool.shutdown();
        assert!(pool.is_shutdown());

        let start = Instant::now();
        let res = tokio::time::timeout(Duration::from_secs(3), pool.get()).await;
        match res {
            Ok(Err(e)) => assert!(e.to_string().contains("shutdown"), "错误信息: {e}"),
            Ok(Ok(_)) => panic!("已停机的池不得派发隧道"),
            Err(_) => panic!("停机后的 get() 应立即返回, 不得苦等 10s"),
        }
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    /// 回归 [POOL-03]: 空池上已在 `wait_for_queue` 挂起的 `get()`, 在 `shutdown()`
    /// 后必须立即被唤醒并以 Err 退出 (notify_waiters 唤醒 + 停机标志复查),
    /// 不得苦等 10s。
    #[tokio::test]
    async fn waiting_get_wakes_and_errors_on_shutdown() {
        let pool = Arc::new(test_pool());
        let pool2 = Arc::clone(&pool);
        let handle = tokio::spawn(async move { pool2.get().await });
        // 等待 get() 进入 wait_for_queue (空池 + on-demand 拨 127.0.0.1:8443 必被拒)。
        tokio::time::sleep(Duration::from_millis(300)).await;

        let start = Instant::now();
        pool.shutdown();
        let res = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("shutdown 后挂起的 get() 必须被唤醒退出")
            .expect("任务不应 panic");
        assert!(res.is_err(), "停机后的 get() 应返回 Err");
        assert!(start.elapsed() < Duration::from_millis(1_000));
    }

    /// 回归 [POOL-03]: `purge_idle()` 的 try_lock 因锁竞争失败 (队列锁被别人持有)
    /// 时, 代次计数器仍必须递增; 下一次 `pop_valid_tunnel()` 立即丢弃旧代次隧道,
    /// 不派发给业务 (修锁竞争静默丢弃清理的问题)。
    #[tokio::test]
    async fn purge_idle_bumps_gen_even_when_lock_contended() {
        let pool = test_pool();
        let (tunnel, _server) = make_loopback_tunnel().await;
        let old_gen = pool.purge_gen.load(Ordering::SeqCst);

        // 持有队列锁, 强制 purge_idle 的 try_lock 失败。
        let mut q = pool.queue.lock().await;
        q.push_back((old_gen, tunnel));
        pool.purge_idle();
        assert_eq!(
            pool.purge_gen.load(Ordering::SeqCst),
            old_gen + 1,
            "try_lock 失败时代次仍必须递增"
        );
        assert_eq!(
            q.len(),
            1,
            "try_lock 失败: 旧隧道仍在队列, 等待下次派发时清理"
        );
        drop(q);

        // 下一次派发: 旧代次隧道必须被立即丢弃, 不得返回给业务。
        assert!(pool.pop_valid_tunnel().await.is_none());
        pool.shutdown();
    }

    /// 无限重复同一条 5 字节空 TLS record (0x16 + version + len=0) 的流:
    /// 模拟恶意/故障对端持续喂空记录吊死握手 —— 每轮读取都成功, 单轮超时
    /// 永不触发, 只有记录数/字节数/总 deadline 上限能救。
    struct EmptyRecordStream;

    impl tokio::io::AsyncRead for EmptyRecordStream {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            const RECORD: [u8; 5] = [0x16, 0x03, 0x03, 0x00, 0x00];
            let unfilled = buf.initialize_unfilled();
            let n = unfilled.len();
            for (i, b) in unfilled.iter_mut().enumerate() {
                *b = RECORD[i % RECORD.len()];
            }
            buf.advance(n);
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// 回归 [POOL-01]: read_server_handshake 面对持续发送空 TLS record 的对端
    /// 必须在记录数上限处快速失败退出, 不得永久挂死 (挂死会卡住 builder 补池)。
    #[tokio::test]
    async fn handshake_fails_fast_on_empty_record_flood() {
        let mut stream = EmptyRecordStream;
        // 记录数上限 32: 若无上限, 此循环将永远读不完 (每次 poll 都成功喂 5 字节)。
        let res =
            tokio::time::timeout(Duration::from_secs(5), read_server_handshake(&mut stream)).await;
        match res {
            Ok(Err(e)) => assert!(
                e.to_string().contains("记录数"),
                "错误应指向记录数上限触顶, 实际: {e}"
            ),
            Ok(Ok(_)) => panic!("空记录流不得完成握手"),
            Err(_) => panic!("read_server_handshake 被空记录流挂死 (记录数上限未生效)"),
        }
    }

    /// 回归 [POOL-02]: 冷池触发 auth_pause 后, get() 的 on-demand 路径必须立即
    /// 返回 Err —— 不得绕过熔断并行重拨 (否则错误凭据被高频捶打且熔断失效)。
    /// [A4] 30s 自愈探测门控存在: 本测试预消费探针名额, 聚焦验证「无探针名额时
    /// get() 立即返回 Err」; 探针门控自身的放行/防抖由 `test_auth_pause_probe_gate` 覆盖。
    #[tokio::test]
    async fn get_returns_err_immediately_when_auth_paused() {
        let pool = test_pool();
        // 模拟冷池连续 5 次认证失败 (has_ever_succeeded=false) → 触发 90s 熔断暂停。
        {
            let mut stats = pool.stats.write().unwrap_or_else(|e| e.into_inner());
            for _ in 0..5 {
                stats.record_failure_typed(true);
            }
        }
        assert!(pool.is_auth_paused(), "前置条件: 池应处于认证熔断暂停");
        // 预消费 30s 低频自愈探测名额 → 后续 get() 必须立即返回 Err。
        {
            let mut stats = pool.stats.write().unwrap_or_else(|e| e.into_inner());
            stats.auth_tracker.record_probe_failure(Instant::now());
        }

        let start = Instant::now();
        let res = tokio::time::timeout(Duration::from_secs(3), pool.get()).await;
        match res {
            Ok(Err(e)) => assert!(
                e.to_string().contains("auth paused"),
                "错误信息应指向熔断: {e}"
            ),
            Ok(Ok(_)) => panic!("auth_pause 期间不得派发隧道"),
            Err(_) => panic!("auth_pause 期间的 get() 应立即返回 Err, 不得苦等后台补货"),
        }
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "熔断暂停中的 get() 不得拖延, 实测 {:?}",
            start.elapsed()
        );
        pool.shutdown();
    }

    /// [C1] WarmPool 集成: get() 入口必须刷新活跃时间戳 (停建闸口靠它感知
    /// 流量恢复、builder 被 demand_notify 唤醒后据此恢复补货)。
    /// 用认证熔断 + 预消费探针名额保证 get() 快速返回 Err (避免 on-demand
    /// 失败后回落 wait_for_queue 苦等 10s), 只验证入口刷新副作用。
    #[tokio::test]
    async fn get_refreshes_activity_timestamp() {
        let pool = test_pool();
        // 前置: 冷池连续 5 次认证失败 → 熔断暂停; 预消费 30s 自愈探针名额。
        {
            let mut stats = pool.stats.write().unwrap_or_else(|e| e.into_inner());
            for _ in 0..5 {
                stats.record_failure_typed(true);
            }
            stats.auth_tracker.record_probe_failure(Instant::now());
        }
        // 保证 created_at.elapsed() > 0, 以便观察刷新 (新池初始 last_active=0)。
        tokio::time::sleep(Duration::from_millis(2)).await;
        let before = pool.last_active_ms.load(Ordering::Relaxed);
        assert_eq!(before, 0, "新池活跃时刻初始应为 0 (创建时刻)");

        // get() 入口 (在熔断返回之前) 必须刷新 last_active_ms 到当前时刻。
        let res = tokio::time::timeout(Duration::from_secs(3), pool.get()).await;
        match res {
            Ok(Err(_)) => {}
            Ok(Ok(_)) => panic!("熔断暂停期间不得派发隧道"),
            Err(_) => panic!("熔断暂停期间的 get() 应立即返回 Err, 不得苦等后台补货"),
        }
        let after = pool.last_active_ms.load(Ordering::Relaxed);
        let now_ms = pool.created_at.elapsed().as_millis() as u64;
        assert!(
            after > before && after <= now_ms,
            "get() 入口应已把活跃时刻刷新到当前: before={before} after={after} now={now_ms}"
        );
        pool.shutdown();
    }

    /// 探针模式 TIME_SYNC 隔离: `update_time_offset = false` 时正常解析 cipher agility
    /// 标志, 但不得覆写全局 `TIME_OFFSET` (防止节点测速干扰活跃主连接的时钟偏移)。
    #[test]
    fn probe_time_sync_does_not_mutate_global_time_offset() {
        let _g = crate::time_sync::tests::TEST_LOCK.lock().unwrap();
        let _restore = crate::time_sync::tests::OffsetGuard;
        crate::time_sync::tests::reset_offset();

        // 选 +120s 偏移 (在 86400s 合法范围内, 非探针模式必然会写入 TIME_OFFSET)
        let drifted_server_time = crate::time_sync::local_now_sec() + 120;
        let mut frame = [0u8; 10];
        frame[0] = 0x01;
        frame[1] = crate::crypto::cipher::PROTO_VER_AGILITY;
        frame[2..10].copy_from_slice(&drifted_server_time.to_be_bytes());
        let mode = process_time_sync_frame_opt(&frame, false).expect("探针帧解析应成功");
        assert_eq!(
            mode,
            TimeSyncMode::CipherAgility,
            "PROTO_VER_AGILITY 应分派 CipherAgility"
        );
        let delta =
            (crate::time_sync::now_sec() as i64 - crate::time_sync::local_now_sec() as i64).abs();
        assert!(
            delta <= 1,
            "探针模式不得修改全局 TIME_OFFSET, 实际偏差 {delta}s"
        );
    }

    /// shutdown() 锁竞争时仍递增 purge_gen, 且 pop_valid_tunnel() 在停机后拒绝派发并清空队列。
    #[tokio::test]
    async fn shutdown_bumps_gen_and_pop_clears_when_lock_was_contended() {
        let pool = test_pool();
        let (tunnel, _server) = make_loopback_tunnel().await;
        let old_gen = pool.purge_gen.load(Ordering::SeqCst);

        let mut q = pool.queue.lock().await;
        q.push_back((old_gen, tunnel));
        pool.shutdown();
        assert_eq!(
            pool.purge_gen.load(Ordering::SeqCst),
            old_gen + 1,
            "shutdown 锁竞争时仍必须递增 purge_gen"
        );
        drop(q);

        assert!(
            pool.pop_valid_tunnel().await.is_none(),
            "shutdown 后的 pop_valid_tunnel 不得派发任何隧道"
        );
        assert!(pool.queue.lock().await.is_empty());
    }
}

#[cfg(test)]
mod control_frame_tests {
    use super::*;
    use tokio::io::duplex;

    fn padded_writer<W: tokio::io::AsyncWrite + Unpin>(
        w: W,
        master: &[u8; 32],
        scheme: Vec<(usize, usize)>,
    ) -> CryptoWriter<W> {
        let _g = crate::crypto::cipher::PAD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::crypto::cipher::set_padding_scheme(scheme);
        let mut writer = CryptoWriter::new(w, master, true);
        crate::crypto::cipher::set_padding_scheme(vec![]);
        writer.set_padding(true);
        writer
    }

    #[tokio::test]
    async fn time_sync_split_across_records_reassembles() {
        let master = [31u8; 32];
        let (a, b) = duplex(64 * 1024);
        let mut writer = padded_writer(a, &master, vec![(1, 1), (5, 5), (7, 7)]);
        let mut reader = CryptoReader::new(b, &master, false);

        let mut frame = [0u8; 10];
        frame[0] = 0x01;
        frame[1] = crate::crypto::cipher::PROTO_VER_LEGACY;
        frame[2..10].copy_from_slice(&1_700_000_000u64.to_be_bytes());
        writer.send_data(&frame).await.unwrap();

        let got = recv_exact_control_frame(&mut reader, 10, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(got, frame);
        let _g = crate::time_sync::tests::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = crate::time_sync::tests::OffsetGuard;
        crate::time_sync::tests::reset_offset();
        assert!(process_time_sync_frame_opt(&got, true).is_ok());
    }

    #[tokio::test]
    async fn cipher_ack_split_across_records_reassembles() {
        let master = [32u8; 32];
        let (a, b) = duplex(64 * 1024);
        let mut writer = padded_writer(a, &master, vec![(1, 1), (2, 2), (2, 2)]);
        let mut reader = CryptoReader::new(b, &master, false);

        let ack = crate::crypto::cipher::build_cipher_ack(
            crate::crypto::cipher::Cipher::ChaCha20Poly1305,
        );
        writer.send_data(&ack).await.unwrap();

        let got = recv_exact_control_frame(&mut reader, 2, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(
            crate::crypto::cipher::parse_cipher_ack(&got),
            Some(crate::crypto::cipher::Cipher::ChaCha20Poly1305)
        );
    }

    #[tokio::test]
    async fn oversized_frame_and_timeout_fail_closed() {
        let master = [33u8; 32];
        let (a, b) = duplex(64 * 1024);
        let mut writer = CryptoWriter::new(a, &master, true);
        let mut reader = CryptoReader::new(b, &master, false);
        writer.send_data(&[0u8; 12]).await.unwrap();
        let err = recv_exact_control_frame(&mut reader, 10, Duration::from_secs(3))
            .await
            .unwrap_err();
        assert!(
            matches!(err, RecvControlError::Format(_)),
            "超长帧必须报 Format 错误, 实际: {err:?}"
        );

        let (a, b) = duplex(64 * 1024);
        let _writer = CryptoWriter::new(a, &master, true);
        let mut reader = CryptoReader::new(b, &master, false);
        let err = recv_exact_control_frame(&mut reader, 10, Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(
            matches!(err, RecvControlError::Timeout),
            "必须报 Timeout 错误, 实际: {err:?}"
        );
    }

    /// [B1] TIME_SYNC proto_ver 分派: 0x01/0x02/0x03/0x04/0xFF 无条件接受 (零断代兼容),
    /// 0x00 与非法帧 fail-closed。
    #[test]
    fn time_sync_proto_ver_dispatch_and_fail_closed() {
        let _g = crate::time_sync::tests::TEST_LOCK.lock().unwrap();
        let _restore = crate::time_sync::tests::OffsetGuard;
        crate::time_sync::tests::reset_offset();

        let now = crate::time_sync::local_now_sec();
        let make_frame = |ver: u8, ts: u64| -> [u8; 10] {
            let mut f = [0u8; 10];
            f[0] = 0x01;
            f[1] = ver;
            f[2..10].copy_from_slice(&ts.to_be_bytes());
            f
        };

        // update_time_offset = false: 不写全局 TIME_OFFSET (无副作用)。
        let res = process_time_sync_frame_opt(
            &make_frame(crate::crypto::cipher::PROTO_VER_LEGACY, now + 10),
            false,
        )
        .expect("解析应成功");
        assert_eq!(res, TimeSyncMode::Legacy, "Legacy proto_ver 0x01");
        let res = process_time_sync_frame_opt(
            &make_frame(crate::crypto::cipher::PROTO_VER_AGILITY, now + 20),
            false,
        )
        .expect("解析应成功");
        assert_eq!(
            res,
            TimeSyncMode::CipherAgility,
            "CipherAgility proto_ver 0x02"
        );
        // Cap (0x03) 及未来版本 (0x04+): 新客户端无条件支持。
        for ver in [crate::crypto::cap::PROTO_VER_CAP, 0x04, 0xFF] {
            let res = process_time_sync_frame_opt(&make_frame(ver, now + 30), false);
            assert!(res.is_ok(), "proto_ver {ver:#04x} 必须被接受");
            assert_eq!(
                res.unwrap(),
                TimeSyncMode::Cap,
                "proto_ver >= 0x03 必须分派 Cap"
            );
        }

        // fail-closed: 非法 proto_ver 0x00 / 长度异常 / 帧类型异常。
        let mut bad_ver = [0x01u8; 10];
        bad_ver[1] = 0x00;
        assert!(
            process_time_sync_frame_opt(&bad_ver, false).is_err(),
            "proto_ver 0x00 必须 fail-closed"
        );
        assert!(process_time_sync_frame_opt(&[0x01, 0x01], false).is_err());
        assert!(process_time_sync_frame_opt(&[0x01; 11], false).is_err());
        let mut bad_type = [0x01u8; 10];
        bad_type[0] = 0x02;
        assert!(process_time_sync_frame_opt(&bad_type, false).is_err());
    }

    /// 模拟服务端: 流式读完客户端 CAP_REQ (记录边界无关), 返回 TLV 区。
    async fn drain_cap_req<R: AsyncReadExt + Unpin>(reader: &mut CryptoReader<R>) -> Vec<u8> {
        use crate::crypto::cap;
        let mut buf = Vec::new();
        let tlv_len = loop {
            if buf.len() >= cap::CAP_HEADER_LEN {
                let hdr8: [u8; cap::CAP_HEADER_LEN] =
                    buf[..cap::CAP_HEADER_LEN].try_into().unwrap();
                let (_, tl) =
                    cap::parse_cap_header(&hdr8, cap::CAP_REQ_SENTINEL).expect("CAP_REQ 头应合法");
                break tl;
            }
            let v = reader.recv_data().await.unwrap();
            if !v.is_empty() {
                buf.extend_from_slice(&v);
            }
        };
        while buf.len() < cap::CAP_HEADER_LEN + tlv_len {
            let v = reader.recv_data().await.unwrap();
            if !v.is_empty() {
                buf.extend_from_slice(&v);
            }
        }
        buf[cap::CAP_HEADER_LEN..].to_vec()
    }

    /// [B1] CAP_ACK 跨记录拆包重组: 服务端 send_data 发整帧, 被 tls_padding 方案切成
    /// 前导空记录 + 多条小记录; recv_cap_ack_frame 必须记录边界无关地重组并正确解析。
    #[tokio::test]
    async fn cap_ack_split_across_records_reassembles() {
        use crate::crypto::cap;
        let master = [34u8; 32];
        let (a, b) = duplex(64 * 1024);
        // 方案: 首条空记录 + 多条 4B 内容记录, 把 ACK 切成碎片。
        let mut writer = padded_writer(a, &master, vec![(1, 1), (5, 5), (5, 5), (5, 5), (5, 5)]);
        let mut reader = CryptoReader::new(b, &master, false);

        let tlvs = vec![
            (cap::TLV_IDLE_REAP_SECS, 120u16.to_be_bytes().to_vec()),
            (cap::TLV_CLIENT_VERSION, b"test-client".to_vec()),
        ];
        let agreed = cap::CAP_TLS_PADDING | cap::CAP_IDLE_HINT;
        let ack = cap::encode_cap_ack(agreed, &tlvs).unwrap();
        writer.send_data(&ack).await.unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let (caps, parsed) = recv_cap_ack_frame(&mut reader, deadline)
            .await
            .expect("CAP_ACK 重组应成功");
        assert_eq!(caps, agreed);
        assert_eq!(parsed.idle_reap_secs, Some(120));
        assert_eq!(parsed.client_version.as_deref(), Some("test-client"));
    }

    /// [B1] negotiate_cap fail-closed: 服务端强塞客户端未请求的能力 bit
    /// (agreed ⊄ client_caps) 必须报错中止建连。
    #[tokio::test]
    async fn cap_negotiation_rejects_non_subset_ack() {
        use crate::crypto::cap;
        let master = [35u8; 32];
        // 双向 duplex: client_tx → server_rx (CAP_REQ), server_tx → client_rx (CAP_ACK)。
        // 方向密钥: 客户端 writer(init=true)="c2s" ↔ 服务端 reader(init=false);
        //           服务端 writer(init=false)="s2c" ↔ 客户端 reader(init=true)。
        let (client_tx, server_rx) = duplex(64 * 1024);
        let (server_tx, client_rx) = duplex(64 * 1024);
        let mut writer = CryptoWriter::new(client_tx, &master, true);
        let mut reader = CryptoReader::new(client_rx, &master, true);

        let server = tokio::spawn(async move {
            let mut s_reader = CryptoReader::new(server_rx, &master, false);
            let mut s_writer = CryptoWriter::new(server_tx, &master, false);
            let _req_tlvs = drain_cap_req(&mut s_reader).await;
            // 强塞客户端永远不会请求的高位 bit → 子集违规。
            let bad_agreed = cap::CAP_TLS_PADDING | (1 << 31);
            let ack = cap::encode_cap_ack(bad_agreed, &[]).unwrap();
            s_writer.send_data(&ack).await.unwrap();
        });

        let err = negotiate_cap(&mut reader, &mut writer)
            .await
            .expect_err("agreed 非子集必须 fail-closed");
        assert!(
            err.to_string().contains("not a subset"),
            "错误应指向子集违规: {err}"
        );
        server.await.unwrap();
    }

    /// [B1] negotiate_cap 正常路径: ACK 同意 TLS_PADDING + IDLE_HINT 并回传生效 reap 120s
    /// → max_age = client_max_age_from_reap(120) ∈ [90, 109] (严格小于 120)。
    #[tokio::test]
    async fn cap_negotiation_idle_hint_updates_max_age() {
        use crate::crypto::cap;
        let master = [36u8; 32];
        let (client_tx, server_rx) = duplex(64 * 1024);
        let (server_tx, client_rx) = duplex(64 * 1024);
        let mut writer = CryptoWriter::new(client_tx, &master, true);
        let mut reader = CryptoReader::new(client_rx, &master, true);

        let server = tokio::spawn(async move {
            let mut s_reader = CryptoReader::new(server_rx, &master, false);
            let mut s_writer = CryptoWriter::new(server_tx, &master, false);
            let _req_tlvs = drain_cap_req(&mut s_reader).await;
            let ack = cap::encode_cap_ack(
                cap::CAP_TLS_PADDING | cap::CAP_IDLE_HINT,
                &[(cap::TLV_IDLE_REAP_SECS, 120u16.to_be_bytes().to_vec())],
            )
            .unwrap();
            s_writer.send_data(&ack).await.unwrap();
        });

        let max_age = negotiate_cap(&mut reader, &mut writer)
            .await
            .expect("协商应成功");
        let age = max_age.expect("IDLE_HINT 命中应返回 max_age");
        assert!(
            (90..=109).contains(&age),
            "reap=120 → max_age ∈ [90,109], 实际 {age}"
        );
        assert!(age < 120, "max_age 必须严格小于生效 reap");
        server.await.unwrap();
    }
}
