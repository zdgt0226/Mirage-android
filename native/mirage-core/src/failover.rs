//! 故障切换的状态与事件通道（下沉方案 P1 接口面 / P2 看门狗 / P3 外壳已拆除）。
//!
//! 职责边界见 `docs/CORE_OFFLOAD_PLAN.md`：
//! - 内核持有节点清单、切换策略与物理网络状态，自主判定与热切换；
//! - 内核**不能**创建 TUN fd（`VpnService.Builder.establish` 是 Android 框架 API），
//!   因此需要重建隧道的重启只能发事件请求外壳执行。
//!
//! 本模块只放状态与纯函数；看门狗循环在平台包装层（`mirage-jni` 的
//! `spawn_failover_watchdog`），因为事件回调与 runtime 都在那一层。

use serde::Deserialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// 事件类型：内核已自行热切换到新节点。
pub const EVENT_SWITCHED: i32 = 0;
/// 事件类型：内核判定需要重启隧道，请外壳执行（内核无法自建 TUN fd）。
pub const EVENT_RESTART_REQUESTED: i32 = 1;

/// 切换模式：全量测速取最低延迟候选节点。
pub const MODE_BEST: &str = "best";
/// 切换模式：按清单顺序轮转下一个候选节点。
pub const MODE_NEXT: &str = "next";
/// 切换模式：锁定当前节点（禁止自动优选或切换到其他节点，仅在异常时原地重连当前节点）。
pub const MODE_STAY: &str = "stay";

/// 事件回调：`(kind, node_uri)`。平台包装层在 `start()` 时注册。
pub type FailoverEventFn = Box<dyn Fn(i32, &str) + Send + Sync>;

static EVENT_SINK: OnceLock<FailoverEventFn> = OnceLock::new();

#[derive(Debug, Clone, Deserialize)]
pub struct NodeEntry {
    pub uri: String,
    #[serde(default)]
    pub name: String,
}

/// 切换策略。字段与外壳 `SettingsStore` 既有语义保持一致，不新造概念。
#[derive(Debug, Clone, Deserialize)]
pub struct FailoverPolicy {
    /// `"best"` = 全量测速取最优；其余值 = 按清单顺序轮转。
    #[serde(default = "default_mode")]
    pub mode: String,
    /// 健康检查间隔（秒）。外壳默认 15。
    #[serde(default = "default_interval")]
    pub interval_sec: u32,
    /// 连续失败时的附加退避（秒）。
    #[serde(default)]
    pub backoff_sec: u32,
    /// 请求外壳重启前的等待（毫秒）。外壳原实现为 3000。
    #[serde(default = "default_restart_delay")]
    pub restart_delay_ms: u32,
    /// 内核看门狗总开关。
    ///
    /// **默认 false**：方案 §5 风险 1 要求内核策略与外壳看门狗不得并存，
    /// 而未下发策略时无从判断外壳是哪一代，关闭是唯一安全的缺省。
    /// P3 已拆除外壳看门狗，该位由外壳按「断线自动重连」开关下发。
    #[serde(default)]
    pub enabled: bool,
}

fn default_mode() -> String {
    "best".to_string()
}
fn default_interval() -> u32 {
    15
}
fn default_restart_delay() -> u32 {
    3000
}

impl Default for FailoverPolicy {
    fn default() -> Self {
        Self {
            mode: default_mode(),
            interval_sec: default_interval(),
            backoff_sec: 0,
            restart_delay_ms: default_restart_delay(),
            enabled: false,
        }
    }
}

impl FailoverPolicy {
    /// 当前策略是否允许看门狗自动优选并切换到其他节点。
    ///
    /// - `enabled == false`：看门狗整体关闭，不切换也不重启；
    /// - `mode == "stay"`：用户已关闭「自动优选」，仅原地重连当前节点，绝不测速或切走节点。
    pub fn allows_node_switch(&self) -> bool {
        self.enabled && self.mode != MODE_STAY
    }
}

static NODES: OnceLock<Mutex<Vec<NodeEntry>>> = OnceLock::new();
static POLICY: OnceLock<Mutex<FailoverPolicy>> = OnceLock::new();

/// 当前物理网络句柄（Android `Network.getNetworkHandle()`）。0 = 未知。
static NET_HANDLE: AtomicU64 = AtomicU64::new(0);
/// 当前物理网络是否具备 Internet 能力。
static NET_HAS_INTERNET: AtomicBool = AtomicBool::new(false);

fn nodes_cell() -> &'static Mutex<Vec<NodeEntry>> {
    NODES.get_or_init(|| Mutex::new(Vec::new()))
}

fn policy_cell() -> &'static Mutex<FailoverPolicy> {
    POLICY.get_or_init(|| Mutex::new(FailoverPolicy::default()))
}

/// 注册事件回调。重复注册只有第一次生效（与 `protect` 一致）。
pub fn set_event_sink(f: FailoverEventFn) {
    let _ = EVENT_SINK.set(f);
}

/// 发事件给外壳。未注册回调时静默跳过（桌面端无外壳）。
pub fn emit_event(kind: i32, node_uri: &str) {
    if let Some(sink) = EVENT_SINK.get() {
        sink(kind, node_uri);
    }
}

/// 写入节点全表。入参为外壳既有的 `nodes_json` 形状：`[{"uri":"...","name":"..."}]`。
/// 返回写入的条目数；解析失败返回 `None`，不清空既有清单。
pub fn set_node_list(json: &str) -> Option<usize> {
    let parsed: Vec<NodeEntry> = serde_json::from_str(json).ok()?;
    let n = parsed.len();
    *nodes_cell().lock().unwrap_or_else(|e| e.into_inner()) = parsed;
    Some(n)
}

/// 读节点全表快照。
pub fn node_list() -> Vec<NodeEntry> {
    nodes_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 写入切换策略。解析失败返回 `false`，保留既有策略。
pub fn set_policy(json: &str) -> bool {
    match serde_json::from_str::<FailoverPolicy>(json) {
        Ok(p) => {
            *policy_cell().lock().unwrap_or_else(|e| e.into_inner()) = p;
            true
        }
        Err(e) => {
            tracing::warn!("[failover] 策略解析失败, 保留既有值: {e}");
            false
        }
    }
}

/// 读当前策略快照。
pub fn policy() -> FailoverPolicy {
    policy_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 外壳转发 `ConnectivityManager.NetworkCallback` 的结果。
///
/// 注册必须留在外壳（框架 API），内核只消费结果：P2 的看门狗据此区分
/// 「节点不可达」与「全网不可达」——后者不应触发切换。
pub fn on_network_changed(net_handle: u64, has_internet: bool) {
    NET_HANDLE.store(net_handle, Ordering::Relaxed);
    NET_HAS_INTERNET.store(has_internet, Ordering::Relaxed);
    tracing::info!("[failover] 物理网络变更: handle={net_handle} internet={has_internet}");
}

/// 当前物理网络句柄与 Internet 能力。
pub fn network_state() -> (u64, bool) {
    (
        NET_HANDLE.load(Ordering::Relaxed),
        NET_HAS_INTERNET.load(Ordering::Relaxed),
    )
}

/// 故障切换未能换到可用节点时的退避递增（秒）。
///
/// 节奏照抄外壳 `startFailoverWatchdog` 被 P3 删除的那段：每轮失败 `+5`，上限 `30`。
/// 这不是可调参数而是等价性约束——缺了它，全网不可达时内核会按 `interval_sec`
/// 原速空转（默认 15s 一轮全节点测速），耗电与握手压力都比外壳原实现高一个量级。
pub fn escalate_backoff(current_sec: u32) -> u32 {
    // saturating: 调用方传入值来自看门狗自己的累加, 但封死溢出比相信调用方便宜。
    current_sec.saturating_add(5).min(30)
}

/// 供本模块及跨模块测试（如 `engine::multi_outbound_tests`）串行化对进程级全局
/// `NODES` / `POLICY` / 网络状态的读写，避免多线程并行 `cargo test` 互相覆盖。
#[cfg(test)]
pub(crate) fn acquire_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> std::sync::MutexGuard<'static, ()> {
        acquire_test_guard()
    }

    #[test]
    fn node_list_roundtrip() {
        let _g = guard();
        let n = set_node_list(
            r#"[{"uri":"mirage://a@198.51.100.1:443","name":"A"},{"uri":"mirage://b@198.51.100.2:443"}]"#,
        );
        assert_eq!(n, Some(2));
        let list = node_list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].name, "", "name 缺省应为空串而非解析失败");
    }

    #[test]
    fn bad_node_json_keeps_previous() {
        let _g = guard();
        set_node_list(r#"[{"uri":"mirage://keep@198.51.100.9:443"}]"#);
        assert_eq!(set_node_list("not json"), None);
        assert_eq!(node_list().len(), 1, "解析失败不得清空既有清单");
    }

    #[test]
    fn policy_defaults_and_partial_json() {
        let _g = guard();
        assert!(set_policy(r#"{"mode":"order"}"#));
        let p = policy();
        assert_eq!(p.mode, "order");
        assert_eq!(p.interval_sec, 15, "缺省间隔应沿用外壳的 15s");
        assert_eq!(p.restart_delay_ms, 3000, "缺省重启延迟应沿用外壳的 3000ms");
    }

    #[test]
    fn bad_policy_json_keeps_previous() {
        let _g = guard();
        set_policy(r#"{"mode":"best","interval_sec":42}"#);
        assert!(!set_policy("{{{"));
        assert_eq!(policy().interval_sec, 42, "解析失败不得改写既有策略");
    }

    #[test]
    fn watchdog_disabled_by_default() {
        let _g = guard();
        set_policy("{}");
        assert!(
            !policy().enabled,
            "内核看门狗必须默认关闭, 否则 P2 合入即与外壳看门狗双重决策"
        );
        assert!(set_policy(r#"{"enabled":true}"#));
        assert!(policy().enabled);
        set_policy("{}");
        assert!(!policy().enabled, "未带 enabled 的策略应回到关闭");
    }

    #[test]
    fn backoff_escalates_by_five_and_caps_at_thirty() {
        // 外壳原实现: failoverBackoffSec = (failoverBackoffSec + 5).coerceAtMost(30)
        assert_eq!(escalate_backoff(0), 5);
        assert_eq!(escalate_backoff(5), 10);
        assert_eq!(escalate_backoff(25), 30);
        assert_eq!(escalate_backoff(30), 30, "上限必须封死, 否则间隔会无界增长");
        assert_eq!(escalate_backoff(u32::MAX - 1), 30, "不得溢出 panic");
    }

    #[test]
    fn network_state_roundtrip() {
        let _g = guard();
        on_network_changed(1234, true);
        assert_eq!(network_state(), (1234, true));
        on_network_changed(0, false);
        assert_eq!(network_state(), (0, false));
    }

    #[test]
    fn stay_mode_forbids_node_switch_while_keeping_reconnect_enabled() {
        let _g = guard();
        assert!(set_policy(r#"{"mode":"stay","enabled":true}"#));
        let p = policy();
        assert!(p.enabled);
        assert_eq!(p.mode, MODE_STAY);
        assert!(
            !p.allows_node_switch(),
            "mode=stay 时必须禁止自动优选或切换到其他节点"
        );
    }

    #[test]
    fn best_and_next_modes_allow_switch_only_when_enabled() {
        let _g = guard();
        assert!(set_policy(r#"{"mode":"best","enabled":true}"#));
        assert!(policy().allows_node_switch());

        assert!(set_policy(r#"{"mode":"next","enabled":true}"#));
        assert!(policy().allows_node_switch());

        assert!(set_policy(r#"{"mode":"best","enabled":false}"#));
        assert!(!policy().allows_node_switch());
    }
}
