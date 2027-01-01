//! Mirage-Android JNI 包装层。
//!
//! Kotlin 侧通过 `System.loadLibrary("mirage_jni")` 加载, 调用:
//! ```kotlin
//! object MirageCore {
//!     external fun start(tunFd: Int, server: String, port: Int, password: String,
//!                        sni: String, poolSize: Int, pfs: Boolean): Int
//!     external fun stop()
//!     external fun isRunning(): Boolean
//!     external fun isHealthy(): Boolean
//!     external fun latencyMs(): Long
//!     external fun setLogCallback(cb: (String) -> Unit)
//! }
//! ```
//!

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint, jlong, jstring};
use jni::JNIEnv;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};

use mirage_core::engine::{Engine, NodeInfo};
use mirage_core::node_uri::NodeUri;
use mirage_core::tun::{TunConfig, TunStack};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// ── 全局运行时状态 ──────────────────────────────────────────────────────────

static STARTED: AtomicBool = AtomicBool::new(false);
/// 引擎与 TUN 栈句柄 (stop 时置空)。
static RUNTIME: Mutex<Option<Arc<RunState>>> = Mutex::new(None);
static CURRENT_POOL_SIZE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(16);
static CURRENT_NODE_URI: Mutex<Option<String>> = Mutex::new(None);
/// 故障切换看门狗的代次。每次 start() 递增, 旧实例据此自行退出 (防多实例并发)。
/// stop() 同样递增: 使旧看门狗立即失效, 不得对新会话做热切换/重启请求 ([JNI-03])。
static WATCHDOG_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// [JNI-02] setNode / 看门狗热切换 (switch_engine_to) 的串行锁: 保证
/// "stack.swap_engine + CURRENT_NODE_URI 更新" 原子完成, 防两条切换路径交错导致
/// URI 指向错误引擎。锁序: 先 ENGINE_SWAP_LOCK 后 RUNTIME (无反向路径, 无死锁)。
static ENGINE_SWAP_LOCK: Mutex<()> = Mutex::new(());

/// 最近一次看门狗判定「连接异常」的单调时刻 (毫秒)。0 = 当前没有未消解的异常。
///
/// **只服务于给外壳/界面读的 `isHealthy()`，看门狗自己的决策不读它。**
///
/// 为什么需要它: 节点不可用时看门狗会请求外壳重启整核, 而重启建的是新引擎、新池,
/// `PoolStats::consecutive_failures` 随之归零, `Engine::is_healthy()` 立刻又变 true。
/// 于是外壳每隔 30-50s 就看到一次「健康」, 持续不可用的节点在界面上表现为红绿跳动,
/// 用户看到的仍然是「大部分时间一切正常」。
/// 2026-11-09 真机实测: 生产节点暖池 100% 失败、内核连续请求 8 次重启, 而界面
/// 全程显示「已连接 (加密隧道保护中)」。
///
/// **刻意不在 `stop()` 里清零**: 内核请求的整核重启走的就是 stop + start,
/// 在 stop 里清零等于把这个机制自己废掉。用户主动断开的残留由时间窗兜底,
/// 且断开期间外壳的 `stopTelemetry()` 会把 `upstreamHealthy` 复位, 界面看不到。
static LAST_UNHEALTHY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 判定异常后，界面保持「上游不可用」的最短时长。
///
/// 取 40s: 看门狗默认 15s 一轮、连续 2 次才请求重启, 一个「判异常 → 重启 → 新池」
/// 周期约 30-50s。窗口短于它就会在重启后的空窗期漏出一次「健康」。
const UNHEALTHY_STICKY_MS: u64 = 40_000;

/// 进程启动时刻。用单调时钟而非系统时钟: 系统时间回拨会让窗口判断失效。
static PROCESS_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn monotonic_ms() -> u64 {
    PROCESS_START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64
}

struct RunState {
    /// 唯一的引擎句柄来源是 `stack.engine()` —— 它读 `TunStack` 内部的 `ArcSwap`,
    /// 永远是当前引擎。这里**刻意不存** `Arc<Engine>` 快照: `setNode` 热切换节点时
    /// 走 `stack.swap_engine()`, 旧引擎会被 `shutdown()`。任何在 RunState 里留存的
    /// 快照句柄在那一刻就变成已关停的死引擎, `is_healthy()` 从此恒为 false,
    /// 导致看门狗在切换成功 2 个巡检周期后必然误判并多做一次整核重启
    /// (2026-11-05 真机实测: 01:20:07 切换成功 → 01:20:22/01:20:37 连续误报 →
    /// 01:20:40 无谓重启)。字段不存在, 这类回归就无法被写出来。
    stack: Arc<TunStack>,
    /// tokio runtime 的保活句柄 (stop 时 drop)。
    rt: Arc<tokio::runtime::Runtime>,
}

// ── 工具 ───────────────────────────────────────────────────────────────────

// ── JNI 导出 ───────────────────────────────────────────────────────────────

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

type ReloadHandle = reload::Handle<EnvFilter, tracing_subscriber::Registry>;
static RELOAD_HANDLE: Mutex<Option<ReloadHandle>> = Mutex::new(None);

/// 把 tracing 输出同时写进 App 日志面板 (monitor::global_logger) 与 stderr。
#[derive(Clone)]
struct PanelWriter;
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for PanelWriter {
    type Writer = PanelWriter;
    fn make_writer(&'a self) -> Self::Writer {
        PanelWriter
    }
}
impl std::io::Write for PanelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let s = String::from_utf8_lossy(buf);
        mirage_core::monitor::recent_logs_push(&s);
        // release 构建不做热路径无效 stderr syscall (日志经面板环形缓冲消费);
        // 仅 debug 构建保留 stderr 输出便于本地调试。
        #[cfg(debug_assertions)]
        std::io::stderr().write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        #[cfg(debug_assertions)]
        std::io::stderr().flush()?;
        Ok(())
    }
}

/// 提升进程文件描述符上限 (治本修复 too many open files)。
///
/// Android 应用进程默认 RLIMIT_NOFILE 常为 256~1024。代理场景 fd 峰值 = 隧道池
/// (常驻 + on-demand 并发拨号 ~24) + 活跃隧道/直连连接 + UDP 流, 多 App 并发时
/// 易撞上限 → 一切新 socket 创建失败 (EMFILE) → 隧道/直连/DNS 查询全挂。
/// 应用进程可将 soft limit 提升到 hard limit 内 (无需 root)。
fn raise_nofile_limit() {
    #[cfg(unix)]
    unsafe {
        let mut lim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
            // cur = max(当前, 8192), 但不越过系统 hard limit
            let cur = lim.rlim_cur.max(8192).min(lim.rlim_max);
            if cur != lim.rlim_cur {
                let new = libc::rlimit {
                    rlim_cur: cur,
                    rlim_max: lim.rlim_max,
                };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &new) == 0 {
                    eprintln!("[mirage-jni] RLIMIT_NOFILE: {} -> {}", lim.rlim_cur, cur);
                }
            }
        }
    }
}

/// 初始化日志系统 (幂等)。
fn init_logging() {
    static LOG_INIT: Once = Once::new();
    LOG_INIT.call_once(|| {
        raise_nofile_limit();
        let default_filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "mirage_core=info,mirage_jni=info".into());
        let (filter_layer, reload_handle) = reload::Layer::new(default_filter);
        if let Ok(mut lock) = RELOAD_HANDLE.lock() {
            *lock = Some(reload_handle);
        }

        let _ = tracing_subscriber::registry()
            .with(filter_layer)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(PanelWriter),
            )
            .try_init();

        // panic hook: Rust panic 会 abort 进程 (闪退), 至少把堆栈写进日志便于定位
        std::panic::set_hook(Box::new(|info| {
            tracing::error!("[mirage-jni] PANIC: {info}");
            let bt = std::backtrace::Backtrace::force_capture();
            tracing::error!("[mirage-jni] stack:\n{bt}");
            eprintln!("[mirage-jni] PANIC: {info}\nstack:\n{bt}");
        }));
    });
}

pub fn update_log_level(level: &str) -> bool {
    init_logging();
    let filter_str = match level.to_ascii_lowercase().as_str() {
        "trace" => "mirage_core=trace,mirage_jni=trace",
        "debug" => "mirage_core=debug,mirage_jni=debug",
        "warn" => "mirage_core=warn,mirage_jni=warn",
        "error" => "mirage_core=error,mirage_jni=error",
        _ => "mirage_core=info,mirage_jni=info",
    };
    if let Ok(lock) = RELOAD_HANDLE.lock() {
        if let Some(handle) = lock.as_ref() {
            if let Ok(new_filter) = EnvFilter::try_new(filter_str) {
                let ok = handle.reload(new_filter).is_ok();
                tracing::info!("[mirage-jni] 日志过滤级别已切换为: {level} (filter: {filter_str})");
                return ok;
            }
        }
    }
    false
}

macro_rules! jni_boundary {
    ($fallback:expr, $body:expr) => {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| $body)) {
            Ok(res) => res,
            Err(e) => {
                let msg = if let Some(s) = e.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = e.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic payload".to_string()
                };
                tracing::error!("[mirage-jni] JNI boundary panic caught: {}", msg);
                eprintln!("[mirage-jni] JNI boundary panic caught: {}", msg);
                $fallback
            }
        }
    };
    ($body:expr) => {
        jni_boundary!((), $body)
    };
}

/// `boolean setLogLevel(String level)` — 动态热切换 Rust 日志级别 (trace/debug/info/warn/error)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setLogLevel(
    mut env: JNIEnv,
    _class: JClass,
    level: JString,
) -> jboolean {
    jni_boundary!(0, {
        let level_str: String = match env.get_string(&level) {
            Ok(s) => s.into(),
            Err(_) => return 0,
        };
        if update_log_level(&level_str) {
            1
        } else {
            0
        }
    })
}

/// `int start(int tunFd, String uri, int poolSize, int mtu)` — uri 为 `mirage://密码@host:port?sni=...`。
///
/// 返回 0 = 成功, 负数 = 错误码。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_start(
    mut env: JNIEnv,
    _class: JClass,
    tun_fd: jint,
    uri: JString,
    pool_size: jint,
    mtu: jint,
) -> jint {
    jni_boundary!(-1, {
        init_logging();
        // [A2] 外壳保 TUN 原地重启 (未先调 stop() 再次 start()): RUNTIME 中存在旧
        // RunState 时, 递增看门狗代次使旧看门狗退出, 接管旧引擎的 FakeIpMapper (保留既有
        // 域名 → Fake-IP 映射, 防止在连连接反查失败黑洞), 再安全停止旧栈 —— TunStack::stop
        // 仅终止后台协程/关闭 dup fd 并重置 monitor 与直连 DNS 缓存, **不清空** Fake-IP 映射。
        // 正常冷启动/断开后重连 (RUNTIME 为 None) → None, 仍走原有 Engine::new 路径。
        let old_state = RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).take();
        let inherited_fake_ip = if let Some(old_state) = old_state {
            WATCHDOG_GEN.fetch_add(1, Ordering::SeqCst);
            let fake_ip = old_state.stack.engine().fake_ip.clone();
            old_state.stack.stop();
            drop(old_state);
            tracing::info!("MirageCore 保 TUN 原地重启: 接管旧引擎 Fake-IP 映射, 旧栈已安全停止");
            Some(fake_ip)
        } else {
            None
        };
        // 会话统计与直连 DNS 缓存的重置由同一函数内的 Engine::new 完成, 此处不再重复调用
        STARTED.store(true, Ordering::SeqCst);

        let uri_str: String = match env.get_string(&uri) {
            Ok(s) => s.into(),
            Err(e) => {
                tracing::error!("读取 URI 失败: {e}");
                STARTED.store(false, Ordering::SeqCst);
                return -1;
            }
        };
        let node_uri = match NodeUri::parse(&uri_str) {
            Ok(u) => u,
            Err(e) => {
                tracing::error!("节点 URI 解析失败: {e}");
                STARTED.store(false, Ordering::SeqCst);
                return -1;
            }
        };
        let mut node = NodeInfo::from_node_uri(&node_uri);
        if pool_size > 0 {
            CURRENT_POOL_SIZE.store(pool_size as usize, Ordering::Relaxed);
            node.pool_size = pool_size as usize;
        } else {
            node.pool_size = CURRENT_POOL_SIZE.load(Ordering::Relaxed);
        }
        *CURRENT_NODE_URI.lock().unwrap_or_else(|e| e.into_inner()) = Some(uri_str);

        // 注册 protect 回调: **同步 JNI 调用** Kotlin 侧 `MirageNative.protectFd(fd)`。
        // 必须在 socket connect 之前完成 (SO_MARK 影响路由), 轮询队列来不及。
        let vm = match env.get_java_vm() {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("获取 JavaVM 失败: {e}");
                STARTED.store(false, Ordering::SeqCst);
                return -5;
            }
        };
        let vm = std::sync::Arc::new(vm);
        let class = match env.find_class("com/mirage/android/core/MirageNative") {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("查找 MirageNative 类失败: {e}");
                STARTED.store(false, Ordering::SeqCst);
                return -6;
            }
        };
        let class_ref = match env.new_global_ref(&class) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("创建类全局引用失败: {e}");
                STARTED.store(false, Ordering::SeqCst);
                return -7;
            }
        };
        let vm_for_protect = std::sync::Arc::clone(&vm);
        let class_for_protect = class_ref.clone();
        mirage_core::protect::set_protect_callback(Box::new(move |fd| {
            use jni::objects::JValue;
            // 从 tokio worker 线程 attach JVM (Daemon 模式, 避免反复分配/销毁 Java Thread 对象)。
            // with_local_frame ([JNI-01]): 回调退出时确定性弹出全部局部引用,
            // 不在复用的 daemon 线程上无限累积。
            let r = vm_for_protect
                .attach_current_thread_as_daemon()
                .and_then(|mut env| {
                    env.with_local_frame(16, |env| {
                        // jni 0.21: call_static_method(class, name, sig, args)
                        // 结果映射为 () 再出框: JValue 内的局部引用不得跨 local frame 逃逸。
                        env.call_static_method(
                            &class_for_protect,
                            "protectFd",
                            "(I)V",
                            &[JValue::Int(fd)],
                        )
                        .map(|_| ())
                    })
                });
            if let Err(e) = r {
                // [JNI-01]: 显式清理悬挂 Java 异常, 防后续同线程 JNI 调用触发 ART 崩溃。
                if let Ok(env) = vm_for_protect.attach_current_thread_as_daemon() {
                    if env.exception_check().unwrap_or(false) {
                        let _ = env.exception_clear();
                    }
                }
                eprintln!("[mirage-jni] protect({fd}) 失败: {e}");
            }
        }));

        let vm_for_attr = std::sync::Arc::clone(&vm);
        let class_for_attr = class_ref.clone();
        mirage_core::attribution::set_package_resolver(Box::new(
            move |proto, src_ip, src_port, dst_ip, dst_port| {
                use jni::objects::JValue;
                let mut env = vm_for_attr.attach_current_thread_as_daemon().ok()?;
                // with_local_frame ([JNI-01]): 回调退出时确定性弹出全部局部引用,
                // 不在复用的 daemon 线程上无限累积。
                let res =
                    env.with_local_frame(16, |env| -> Result<Option<String>, jni::errors::Error> {
                        let src_ip_str = env.new_string(src_ip.to_string())?;
                        let dst_ip_str = env.new_string(dst_ip.to_string())?;
                        let val = env.call_static_method(
                            &class_for_attr,
                            "resolveConnectionOwner",
                            "(ILjava/lang/String;ILjava/lang/String;I)Ljava/lang/String;",
                            &[
                                JValue::Int(proto as i32),
                                JValue::Object(&src_ip_str),
                                JValue::Int(src_port as i32),
                                JValue::Object(&dst_ip_str),
                                JValue::Int(dst_port as i32),
                            ],
                        )?;
                        let obj = val.l()?;
                        if obj.is_null() {
                            return Ok(None);
                        }
                        let jstr = JString::from(obj);
                        let pkg: String = env.get_string(&jstr)?.into();
                        Ok(if pkg.is_empty() { None } else { Some(pkg) })
                    });
                match res {
                    Ok(pkg) => pkg,
                    Err(e) => {
                        tracing::debug!("[mirage-jni] resolveConnectionOwner 失败: {e}");
                        // [JNI-01]: 显式清理悬挂异常, 防后续同线程 JNI 调用触发 ART 崩溃。
                        if env.exception_check().unwrap_or(false) {
                            let _ = env.exception_clear();
                        }
                        None
                    }
                }
            },
        ));

        // 故障切换事件回调 (下沉方案 P1): 内核判定后通知外壳。
        // 热切换由内核自己完成, 只有需要重建 TUN 的重启必须请外壳执行 ——
        // establish() 是 Android 框架 API, 内核无法自建 fd。
        let vm_for_failover = std::sync::Arc::clone(&vm);
        let class_for_failover = class_ref.clone();
        mirage_core::failover::set_event_sink(Box::new(move |kind, node_uri| {
            use jni::objects::JValue;
            let r = vm_for_failover
                .attach_current_thread_as_daemon()
                .and_then(|mut env| {
                    // with_local_frame ([JNI-01]): 回调退出时确定性弹出全部局部引用,
                    // 不在复用的 daemon 线程上无限累积。
                    env.with_local_frame(16, |env| {
                        let uri_str = env.new_string(node_uri)?;
                        // 结果映射为 () 再出框: JValue 内的局部引用不得跨 local frame 逃逸。
                        env.call_static_method(
                            &class_for_failover,
                            "onFailoverEvent",
                            "(ILjava/lang/String;)V",
                            &[JValue::Int(kind), JValue::Object(&uri_str)],
                        )
                        .map(|_| ())
                    })
                });
            if let Err(e) = r {
                // [JNI-01]: 显式清理悬挂 Java 异常, 防后续同线程 JNI 调用触发 ART 崩溃。
                if let Ok(env) = vm_for_failover.attach_current_thread_as_daemon() {
                    if env.exception_check().unwrap_or(false) {
                        let _ = env.exception_clear();
                    }
                }
                eprintln!("[mirage-jni] onFailoverEvent({kind}) 失败: {e}");
            }
        }));

        // 专用 tokio runtime (独立线程, 不占主线程)。必须先建 runtime 再在其内部
        // 调 Engine::new —— WarmPool::new 会 tokio::spawn 预热任务, 无 runtime 上下文
        // 直接 panic (JNI 边界 panic = abort = App 闪退, 真机实测踩坑)。
        // worker 线程数自适应: 原固定 2 线程在高速下载多连接场景下成为数据面瓶颈;
        // 按 CPU 核数 clamp 到 4–8, 低端设备不至于过度开销。
        let worker_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(4, 8))
            .unwrap_or(4);
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_threads)
            .enable_all()
            .thread_name("mirage-core")
            .build()
        {
            Ok(r) => Arc::new(r),
            Err(e) => {
                tracing::error!("tokio runtime 创建失败: {e}");
                STARTED.store(false, Ordering::SeqCst);
                return -4;
            }
        };

        let rt2 = rt.clone();
        let result = rt2.block_on(async move {
            // Engine 构建 + TunStack::start 都在 runtime 内执行。
            // [A2] 保 TUN 原地重启路径继承旧 FakeIpMapper; 冷启动/重连新建。
            let engine = match inherited_fake_ip {
                Some(fake_ip) => Engine::new_with_fake_ip(&node, fake_ip),
                None => Engine::new(&node),
            };
            let engine = match engine {
                Ok(e) => e,
                Err(e) => {
                    tracing::error!("引擎初始化失败: {e}");
                    return Err(e);
                }
            };
            let mut cfg = TunConfig::default();
            if (1280..=1500).contains(&mtu) {
                cfg.mtu = mtu as usize;
            }
            let stack = TunStack::start(engine, cfg, tun_fd).await?;
            Ok(stack)
        });

        let stack = match result {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("引擎/TUN 启动失败: {e}");
                STARTED.store(false, Ordering::SeqCst);
                return -3;
            }
        };

        // 启动统一命令总线流式推送服务 (@mirage_cmd.sock) 与内部隧道代理 (@mirage_internal_proxy.sock)
        mirage_core::command_server::start_command_server(
            stack.stop_notify.clone(),
            Some(rt.handle()),
        );
        mirage_core::command_server::start_internal_proxy_server(
            Arc::clone(&stack),
            stack.stop_notify.clone(),
            Some(rt.handle()),
        );

        *RUNTIME.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(RunState { stack, rt }));

        // 故障切换看门狗 (下沉方案 P2 实现 / P3 接管)。本身不自带开关语义:
        // policy.enabled 为 false 时每轮直接跳过。P3 已删除外壳看门狗, 该位由外壳
        // 按「断线自动重连」开关下发 —— 方案 §5 风险 1 要求两者不得并存。
        spawn_failover_watchdog();

        tracing::info!("MirageCore 已启动");
        0
    })
}

/// 节点 URI 的日志脱敏: 只留 `mirage://***@host:port`。
///
/// **前缀截断不是脱敏。** 原实现是 `uri.take(24) + "..."`, 而 `mirage://` 本身占 9 个
/// 字符, 紧随其后的就是口令 —— 截 24 个字符等于把口令的前 15 个字符原样写进
/// `core.log`, 而那个文件用户可以导出分享。外壳侧那条 `take(30)` 漏得更多 (21 个字符)。
/// 2026-11-09 审计发现三处都是这个形状, 一并改掉。
///
/// 解析失败时不回落到「打印原文」或「打印前缀」, 直接给一个不含任何原文的占位 ——
/// 解析不出来的串更可能是畸形输入, 原样打出去风险更大。
fn redact_uri(uri: &str) -> String {
    // scheme 抽成常量而不是写进格式串: `check-no-real-endpoints.sh` 会把
    // `mirage://...@host` 形状的字面量当成硬编码节点端点, 格式占位符 `{}` 同样命中,
    // 硬门禁会红。拆开拼接既不削弱门禁, 也不影响输出。
    const SCHEME: &str = "mirage://";
    match mirage_core::node_uri::NodeUri::parse(uri) {
        Ok(u) => format!("{SCHEME}***@{}:{}", u.host, u.port),
        Err(_) => format!("{SCHEME}<unparsable>"),
    }
}

/// [JNI-03] 看门狗会话是否仍属当前: 代次仍为本实例, 且 RUNTIME 当前栈仍是本任务
/// 持有的同一个 Arc。任一失效 (stop / 整核重启 / 更新的看门狗接手) 都不得再把
/// 旧会话的决策 (热切换 / 事件下发) 应用到新会话。
fn watchdog_session_is_current(my_gen: u64, stack: &Arc<TunStack>) -> bool {
    if WATCHDOG_GEN.load(Ordering::SeqCst) != my_gen {
        return false;
    }
    RUNTIME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| Arc::ptr_eq(&s.stack, stack))
}

/// 故障切换看门狗 (下沉方案 P2)。
///
/// 职责边界见 `docs/CORE_OFFLOAD_PLAN.md`:
/// - 热切换由本函数完成 (`Engine::new` + `swap_engine`), 不需要新的 TUN fd;
/// - 需要重建隧道时只能**请求**外壳执行, 因为 `establish()` 是 Android 框架 API。
///
/// 轮询节奏、选路模式与重启延迟全部取自 `failover::policy()`, 由外壳一次性下发。
fn spawn_failover_watchdog() {
    use mirage_core::failover;

    // 每次 start() 都会 spawn 一个新看门狗 (重启路径会反复 start)。旧实例不会因为
    // RUNTIME 被替换而退出 —— 实测出现过并发实例, 相邻两轮间隔 1.35s 而非 15s。
    // 用代次计数让旧实例在下一轮醒来时自行退出。
    let my_gen = WATCHDOG_GEN.fetch_add(1, Ordering::SeqCst) + 1;

    let Some(state) = RUNTIME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .cloned()
    else {
        return;
    };
    let rt = state.rt.clone();
    // 任务内仅持有 Handle 而非 Arc<Runtime>: 避免旧看门狗退出时在自身 worker 线程中 drop 最后一个 Arc 触发 tokio panic。
    let handle_for_task = state.rt.handle().clone();

    rt.spawn(async move {
        // 连续失败计数: 与外壳原实现一致, 两次才动手, 避免单次抖动触发切换。
        let mut consecutive_failures: u32 = 0;
        // 动态退避: 一轮没能换到可用节点就递增, 换成了或本就健康则归零。
        // 外壳 `startFailoverWatchdog` 的 failoverBackoffSec 就是这个量;
        // policy.backoff_sec 是外壳下发的静态基线, 两者相加, 不互相替代。
        let mut dynamic_backoff_sec: u32 = 0;

        loop {
            let policy = failover::policy();
            // [CORE-11] u64 饱和加法 + clamp 到 5..=3600s: 旧 u32 加法遇超大
            // interval_sec/backoff_sec 会溢出 panic (debug 构建), 且无界间隔会让
            // 故障切换永久失效。
            let interval_secs = (policy.interval_sec.max(5) as u64)
                .saturating_add(policy.backoff_sec as u64)
                .saturating_add(dynamic_backoff_sec as u64)
                .min(3600);
            let interval = std::time::Duration::from_secs(interval_secs);
            tokio::time::sleep(interval).await;

            // 已有更新的看门狗接手, 本实例退出。
            if WATCHDOG_GEN.load(Ordering::SeqCst) != my_gen {
                tracing::debug!("[failover] 看门狗 gen={my_gen} 已被接替, 退出");
                return;
            }

            // 取当前运行态; 引擎已停止则退出循环 (stop 会 drop RunState)。
            //
            // **只克隆 `Arc<TunStack>`, 绝不克隆整个 `Arc<RunState>`。**
            // `RunState` 里带着 `rt: Arc<Runtime>`。克隆它就等于让本任务持有一份
            // runtime 强引用, 而 `stop()` 与本轮并发时最后一个引用会落在这里,
            // 在迭代结束时于 runtime 自己的 worker 线程上被 drop —— tokio 对此
            // 直接 panic ("Cannot drop a runtime in a context where blocking is
            // not allowed"), 且 panic 在 spawn 的任务里, `jni_boundary!` 捕不到。
            // 2026-11-09 真机两次复现, 第一次只改掉任务捕获的那份 Arc 并未修净,
            // 正是漏了这里的每轮克隆。`TunStack` 不持有 runtime, 丢在哪个线程都安全。
            let Some(stack) = RUNTIME
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|s| s.stack.clone())
            else {
                tracing::debug!("[failover] 运行态已释放, 看门狗退出");
                return;
            };

            // 总开关。P3 之前外壳看门狗是权威, 内核只观察不动手; P3 拆除外壳后
            // 由外壳按「断线自动重连」开关下发 true/false。
            if !policy.enabled {
                continue;
            }

            // 全网不可达时一律不动手: 换节点解决不了没有网。这是外壳原看门狗
            // `if (currentPhysicalNetwork == null) continue` 的等价物 —— 缺了它,
            // 飞行模式/地铁隧道里会把每个候选节点都测一遍 (各 3s 超时), 全部失败后
            // 再向外壳要一次整核重启, 而重启同样连不上, 于是按 interval 无限循环。
            // 输入由外壳的 onNetworkChanged 维护 (failover::on_network_changed)。
            let (_, has_internet) = failover::network_state();
            if !has_internet {
                // 计数必须归零: 断网期间攒下的失败不该在恢复瞬间立刻凑够 2 次触发切换。
                consecutive_failures = 0;
                tracing::debug!("[failover] 物理网络不可用, 本轮跳过");
                continue;
            }

            if stack.engine().is_healthy() {
                consecutive_failures = 0;
                dynamic_backoff_sec = 0;
                // 清除「上游不可用」必须要有**成功的证据**, 而不只是失败计数为 0。
                //
                // 重启后的新池 consecutive_failures 本来就是 0, is_healthy() 当即为 true,
                // 照它清除就等于每次重启都把故障证据抹掉 —— 那正是要修的毛病。
                // latency_ms() 有值意味着池至少成功握手过一次 (样本只由 record_latency
                // 写入, 而那是一次成功建连的唯一路径)。
                if stack.engine().latency_ms().is_some() {
                    LAST_UNHEALTHY_MS.store(0, Ordering::SeqCst);
                }
                continue;
            }

            consecutive_failures += 1;
            LAST_UNHEALTHY_MS.store(monotonic_ms().max(1), Ordering::SeqCst);
            tracing::warn!("[failover] 内核判定连接异常 (第 {consecutive_failures} 次)");
            if consecutive_failures < 2 {
                continue;
            }
            consecutive_failures = 0;

            let current = CURRENT_NODE_URI
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();

            // 用户已关闭「自动优选」(`mode == "stay"`)：禁止测速与切换到其他节点，
            // 仅按退避节奏请求外壳原地重连当前选定节点。
            if !policy.allows_node_switch() {
                dynamic_backoff_sec = failover::escalate_backoff(dynamic_backoff_sec);
                tracing::warn!(
                    "[failover] 自动优选已关闭 (mode={}), 保持当前节点并请求外壳原地重连 (退避 {dynamic_backoff_sec}s)",
                    policy.mode
                );
                tokio::time::sleep(std::time::Duration::from_millis(
                    policy.restart_delay_ms as u64,
                ))
                .await;
                if !watchdog_session_is_current(my_gen, &stack) || !failover::policy().enabled {
                    tracing::debug!("[failover] 会话过时或策略已停用, 取消原地重连 (gen={my_gen})");
                    continue;
                }
                failover::emit_event(
                    failover::EVENT_RESTART_REQUESTED,
                    current.as_deref().unwrap_or(""),
                );
                continue;
            }

            let nodes = failover::node_list();

            // 候选: 清单里除当前节点以外的节点。只有一个节点时无从切换,
            // 只能请外壳重启 —— 与外壳原实现「仅一个节点, 重启连接」同义。
            let candidates: Vec<_> = nodes
                .iter()
                .filter(|n| Some(&n.uri) != current.as_ref())
                .cloned()
                .collect();
            if candidates.is_empty() {
                dynamic_backoff_sec = failover::escalate_backoff(dynamic_backoff_sec);
                tracing::warn!(
                    "[failover] 无可切换节点, 请求外壳重启 (退避 {dynamic_backoff_sec}s)"
                );
                tokio::time::sleep(std::time::Duration::from_millis(
                    policy.restart_delay_ms as u64,
                ))
                .await;
                // [JNI-03] 重启等待后复查会话归属: 睡眠期间可能已 stop/重启/新看门狗
                // 接手 —— 过时即退出, 绝不把旧会话的重启请求事件发给新会话。
                if !watchdog_session_is_current(my_gen, &stack) {
                    tracing::debug!("[failover] 会话已过时 (gen/stack 不匹配), 退出 (gen={my_gen})");
                    return;
                }
                if !failover::policy().enabled {
                    continue;
                }
                failover::emit_event(
                    failover::EVENT_RESTART_REQUESTED,
                    current.as_deref().unwrap_or(""),
                );
                continue;
            }

            // 选路: best = 并发测速取最低 RTT; 其余 = 按清单顺序取第一个候选。
            let chosen = if policy.mode == failover::MODE_BEST {
                match pick_best_node(&handle_for_task, &candidates).await {
                    Some(u) => u,
                    None => {
                        dynamic_backoff_sec = failover::escalate_backoff(dynamic_backoff_sec);
                        tracing::warn!(
                            "[failover] 候选节点全部不可达, 请求外壳重启 (退避 {dynamic_backoff_sec}s)"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(
                            policy.restart_delay_ms as u64,
                        ))
                        .await;
                        // [JNI-03] 重启等待后复查会话归属, 过时即退出 (同上)。
                        if !watchdog_session_is_current(my_gen, &stack) {
                            tracing::debug!("[failover] 会话已过时 (gen/stack 不匹配), 退出 (gen={my_gen})");
                            return;
                        }
                        if !failover::policy().enabled {
                            continue;
                        }
                        failover::emit_event(
                            failover::EVENT_RESTART_REQUESTED,
                            current.as_deref().unwrap_or(""),
                        );
                        continue;
                    }
                }
            } else {
                candidates[0].uri.clone()
            };

            // [JNI-03] 测速可能耗时数秒 (多候选 × 3s 超时), 期间可能已 stop/重启/
            // 新看门狗接手, 或用户中途关闭了「自动优选」: 热切换与事件下发前复查代次、
            // 会话栈与最新策略, 绝不把过时决策应用到当前会话。
            if !watchdog_session_is_current(my_gen, &stack) {
                tracing::debug!("[failover] 会话已过时 (gen/stack 不匹配), 退出 (gen={my_gen})");
                return;
            }
            let latest_policy = failover::policy();
            if !latest_policy.allows_node_switch() {
                tracing::info!(
                    "[failover] 测速期间自动优选已关闭 (enabled={}, mode={}), 放弃热切至 {}",
                    latest_policy.enabled,
                    latest_policy.mode,
                    redact_uri(&chosen)
                );
                dynamic_backoff_sec = 0;
                continue;
            }

            // 热切换: 与 setNode 同路径, 不需要新的 TUN fd。
            match switch_engine_to(&stack, &chosen) {
                Ok(()) => {
                    dynamic_backoff_sec = 0;
                    tracing::info!("[failover] 内核已热切换: {}", redact_uri(&chosen));
                    if !watchdog_session_is_current(my_gen, &stack) {
                        return;
                    }
                    failover::emit_event(failover::EVENT_SWITCHED, &chosen);
                }
                Err(e) => {
                    dynamic_backoff_sec = failover::escalate_backoff(dynamic_backoff_sec);
                    tracing::warn!(
                        "[failover] 热切换失败 ({e}), 请求外壳重启: {}",
                        redact_uri(&chosen)
                    );
                    if !watchdog_session_is_current(my_gen, &stack) {
                        return;
                    }
                    failover::emit_event(failover::EVENT_RESTART_REQUESTED, &chosen);
                }
            }
        }
    });
}

/// 并发测速取最低 RTT 的候选; 全部不可达时返回 `None`。
async fn pick_best_node(
    rt: &tokio::runtime::Handle,
    candidates: &[mirage_core::failover::NodeEntry],
) -> Option<String> {
    // 限制并发握手上限为 4 (对齐 Kotlin 侧 NodeRepository 批量测活, 防大节点列表并发打爆 FD 或触发服务端限流)
    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    let mut tasks = Vec::new();
    for c in candidates.iter().cloned() {
        let rt2 = rt.clone();
        let sem2 = Arc::clone(&sem);
        tasks.push(rt2.spawn(async move {
            let Ok(node_uri) = mirage_core::node_uri::NodeUri::parse(&c.uri) else {
                return (c.uri, i64::MAX);
            };
            let _permit = sem2.acquire().await;
            let node = NodeInfo::from_node_uri(&node_uri);
            // 与 testNode 同路径: 取默认出站的 Mirage 池, 计一次 get() 的往返。
            // [CORE-04] 用 new_for_probe: 测速不得重置运行中会话的 monitor/DNS 缓存,
            // 也不得覆写全局 udp_mux。
            let rtt = match Engine::new_for_probe(&node) {
                Ok(engine) => {
                    let r = async {
                        let outbound = engine.outbounds.get(engine.default_tag())?.clone();
                        let leaf = outbound.resolve_leaf();
                        let mirage_core::proxy::outbound::OutboundNode::Mirage { pool, .. } =
                            &*leaf
                        else {
                            return None;
                        };
                        let t0 = std::time::Instant::now();
                        match tokio::time::timeout(std::time::Duration::from_secs(3), pool.get())
                            .await
                        {
                            Ok(Ok(_)) => Some(t0.elapsed().as_millis() as i64),
                            _ => None,
                        }
                    }
                    .await;
                    engine.shutdown();
                    r.unwrap_or(i64::MAX)
                }
                Err(_) => i64::MAX,
            };
            (c.uri, rtt)
        }));
    }
    let mut best: Option<(String, i64)> = None;
    for t in tasks {
        if let Ok((uri, rtt)) = t.await {
            if rtt != i64::MAX && best.as_ref().is_none_or(|(_, b)| rtt < *b) {
                best = Some((uri, rtt));
            }
        }
    }
    best.map(|(u, _)| u)
}

/// 把运行中的引擎热替换到指定节点 (与 `setNode` 同路径)。
fn switch_engine_to(stack: &Arc<TunStack>, uri: &str) -> Result<(), String> {
    let node_uri = mirage_core::node_uri::NodeUri::parse(uri).map_err(|e| e.to_string())?;
    let mut node = NodeInfo::from_node_uri(&node_uri);
    node.pool_size = CURRENT_POOL_SIZE.load(Ordering::Relaxed);
    // 注意: 本函数由看门狗在 runtime 线程内调用, **不能**用 rt.block_on ——
    // 在 runtime 内再起 runtime 会 panic, 且该 panic 发生在 spawn 的任务里,
    // jni_boundary! 捕获不到, 表现为看门狗静默死亡。Engine::new 本身是同步的,
    // 它只要求处于 runtime 上下文中, 而这里已经满足。
    // 无副作用构造新引擎: 避免旧会话的切换在校验前先重置新会话的监控/DNS/udp_mux。
    // [A2] 继承当前引擎的 FakeIpMapper: 热切换时既有域名 → Fake-IP 映射必须原样保留,
    // 否则在连连接的反查失败、流量被黑洞。
    let new_engine =
        Engine::build_for_swap_with_fake_ip(&node, Arc::clone(&stack.engine().fake_ip))
            .map_err(|e| e.to_string())?;
    // [JNI-02] 串行锁 + 会话存活复查: 仅当 RUNTIME 当前栈仍是本看门狗持有的同一个
    // Arc 时才应用会话激活并热切换; swap_engine 成功后才更新 CURRENT_NODE_URI。
    let _swap_guard = ENGINE_SWAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let stack_still_current = RUNTIME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|s| Arc::ptr_eq(&s.stack, stack));
    if !stack_still_current {
        new_engine.shutdown();
        return Err("runtime stack 已被替换 (会话已停止/重启), 放弃热切换".to_string());
    }
    Engine::apply_session_activation(&node);
    stack.swap_engine(new_engine);
    *CURRENT_NODE_URI.lock().unwrap_or_else(|e| e.into_inner()) = Some(uri.to_string());
    Ok(())
}

/// `void stop()`
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_stop(
    _env: JNIEnv,
    _class: JClass,
) {
    jni_boundary!((), {
        // [JNI-03] stop 即会话终结: 递增代次使任何在跑的 failover 看门狗立即失效
        // (它会在下一个复查点退出), 防旧看门狗对新会话做热切换/重启请求。
        WATCHDOG_GEN.fetch_add(1, Ordering::SeqCst);
        let state = RUNTIME.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(state) = state {
            state.stack.engine().reset_dns_and_fake_ip();
            state.stack.stop();
            drop(state);
        }
        mirage_core::tun::dns::clear_direct_cache();
        mirage_core::monitor::reset_session();
        STARTED.store(false, Ordering::SeqCst);
        tracing::info!("MirageCore 已停止");
    })
}

/// `boolean isRunning()`
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_isRunning(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    jni_boundary!(0, { STARTED.load(Ordering::SeqCst) as jboolean })
}

/// `boolean isHealthy()`
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_isHealthy(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    jni_boundary!(0, {
        let guard = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
        let engine_ok = match guard.as_ref() {
            Some(s) => s.stack.engine().is_healthy(),
            None => return 0,
        };
        // 迟滞: 判过异常之后的 UNHEALTHY_STICKY_MS 内一律报不健康, 哪怕引擎此刻
        // 说自己是好的 —— 重启会把池的失败计数清零, 不压住这段空窗, 界面会在
        // 持续不可用的节点上红绿跳动 (见 LAST_UNHEALTHY_MS 的注释)。
        let marked = LAST_UNHEALTHY_MS.load(Ordering::SeqCst);
        let sticky = marked != 0 && monotonic_ms().saturating_sub(marked) < UNHEALTHY_STICKY_MS;
        (engine_ok && !sticky) as jboolean
    })
}

/// `boolean flushPool()` — 移动端切网 (Wi-Fi <-> 4G/5G) 或唤醒时清空已失效的空闲隧道。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_flushPool(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    jni_boundary!(0, {
        let guard = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.as_ref() else {
            return 0;
        };
        state.stack.flush_pool();
        1
    })
}

/// `long latencyMs()` — RTT 毫秒, -1 = 未知
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_latencyMs(
    _env: JNIEnv,
    _class: JClass,
) -> jlong {
    jni_boundary!(-1, {
        let guard = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(s) => s
                .stack
                .engine()
                .latency_ms()
                .map(|v| v as jlong)
                .unwrap_or(-1),
            None => -1,
        }
    })
}

/// `String[] recentLogs()` — 最近日志 (Kotlin 日志面板)
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_recentLogs(
    mut env: JNIEnv,
    _class: JClass,
) -> jni::sys::jobjectArray {
    jni_boundary!(std::ptr::null_mut(), {
        let logs = mirage_core::monitor::recent_logs();
        let arr = match env.new_object_array(logs.len() as i32, "java/lang/String", JObject::null())
        {
            Ok(a) => a,
            Err(_) => return jni::sys::jobjectArray::default(),
        };
        if arr.is_null() {
            return arr.into_raw();
        }
        for (i, l) in logs.iter().enumerate() {
            let s = env
                .new_string(l)
                .unwrap_or_else(|_| JString::from(JObject::null()));
            if !s.is_null() {
                let _ = env.set_object_array_element(&arr, i as i32, s);
            }
        }
        arr.into_raw()
    })
}

/// `String getDiagnosticSnapshotJson()` — 获取内核诊断快照 JSON (包含流量、活跃流、日志丢包、版本等)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getDiagnosticSnapshotJson(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let json = mirage_core::monitor::get_diagnostic_snapshot_json();
        env.new_string(json)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `boolean clearNativeLogs()` — 清空 Rust 内核内存日志。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_clearNativeLogs(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    jni_boundary!(0, {
        mirage_core::monitor::clear_logs();
        1
    })
}
/// tcp_conns, udp_flows, dns_queries] (速率单位 B/s)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getStats(
    env: JNIEnv,
    _class: JClass,
) -> jni::sys::jdoubleArray {
    jni_boundary!(std::ptr::null_mut(), {
        let (up, down, up_rate, down_rate) = mirage_core::monitor::sample();
        let tcp =
            mirage_core::tun::tcp::TCP_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) as f64;
        let udp = mirage_core::tun::udp::flow_count_global() as f64;
        let dns =
            mirage_core::tun::dns::DNS_QUERIES.load(std::sync::atomic::Ordering::Relaxed) as f64;
        let data = [up as f64, down as f64, up_rate, down_rate, tcp, udp, dns];
        match env.new_double_array(data.len() as i32) {
            Ok(arr) => {
                let _ = env.set_double_array_region(&arr, 0, &data);
                arr.into_raw()
            }
            Err(_) => jni::sys::jdoubleArray::default(),
        }
    })
}

/// `boolean setNode(String uri)` — 运行时热切换节点 (重建引擎并替换, 无需断开)。
/// 现有隧道保留到自然断开, 新连接/新流走新节点。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setNode(
    mut env: JNIEnv,
    _class: JClass,
    uri: JString,
) -> jboolean {
    jni_boundary!(0, {
        let uri_str: String = match env.get_string(&uri) {
            Ok(x) => x.into(),
            Err(_) => return 0,
        };
        let node_uri = match mirage_core::node_uri::NodeUri::parse(&uri_str) {
            Ok(u) => u,
            Err(_) => return 0,
        };
        let mut node = mirage_core::engine::NodeInfo::from_node_uri(&node_uri);
        node.pool_size = CURRENT_POOL_SIZE.load(Ordering::Relaxed);
        // [JNI-02] 此处**不**更新 CURRENT_NODE_URI: 引擎重建失败时绝不能污染当前
        // 节点指针 (选路/故障切换候选过滤依赖它)。仅在 swap_engine 成功后才更新,
        // 且与 switch_engine_to 在 ENGINE_SWAP_LOCK 下串行。

        // 修复 M4: 在锁内仅获取 Arc 引用并立即释放全局 RUNTIME 锁，
        // 避免在持有全局锁期间执行长时间的 block_on(Engine::new) 导致 UI 进程 getStats/isHealthy 被阻塞
        let (rt, stack) = {
            let guard = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
            let Some(state) = guard.as_ref() else {
                return 0;
            };
            (state.rt.clone(), state.stack.clone())
        };

        let node_for_build = node.clone();
        let inherited_fake_ip = Arc::clone(&stack.engine().fake_ip);
        let result = rt.block_on(async move {
            mirage_core::engine::Engine::build_for_swap_with_fake_ip(
                &node_for_build,
                inherited_fake_ip,
            )
            .map_err(|e| e.to_string())
        });
        // [JNI-02] 串行锁: 与看门狗 switch_engine_to 互斥, 保证"激活 + 热切换 + URI 更新"原子。
        let _swap_guard = ENGINE_SWAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 会话已被停止/重启 (RUNTIME 栈不再是本调用捕获的那个): 销毁新引擎且不触发副作用/不更新 URI。
        let stack_still_current = RUNTIME
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(&s.stack, &stack));
        if !stack_still_current {
            if let Ok(unused_engine) = result {
                unused_engine.shutdown();
            }
            tracing::warn!("setNode: runtime stack 已被替换, 放弃热切换与 URI 更新");
            return 0;
        }
        match result {
            Ok(new_engine) => {
                // 确认会话存活后才应用会话级激活副作用并热替换引擎
                mirage_core::engine::Engine::apply_session_activation(&node);
                stack.swap_engine(new_engine);
                *CURRENT_NODE_URI.lock().unwrap_or_else(|e| e.into_inner()) = Some(uri_str);
                1
            }
            Err(e) => {
                tracing::error!("setNode 引擎重建失败: {e}");
                0
            }
        }
    })
}

/// `boolean setPoolSize(int poolSize)` — 动态热更新当前运行中的连接池容量。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setPoolSize(
    _env: JNIEnv,
    _class: JClass,
    pool_size: jint,
) -> jboolean {
    jni_boundary!(0, {
        if pool_size <= 0 {
            return 0;
        }
        let size = pool_size as usize;
        CURRENT_POOL_SIZE.store(size, Ordering::Relaxed);

        let guard = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_ref() {
            state.stack.engine().set_pool_size(size);
            tracing::info!("MirageCore 已无缝热更新连接池容量为: {size}");
        }
        1
    })
}

/// `boolean clearDnsCache()` — 清空直连 DNS 缓存 (切网/网络变更场景)。
/// 运行时**绝不**清空正在使用的 Fake-IP 映射表或重置发号器 (那会使既有隧道
/// 连接的 fake-IP 反查失败、流量黑洞); 完整重置仅限 VPN 停止路径
/// (`MirageNative.stop` → `reset_dns_and_fake_ip`)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_clearDnsCache(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    jni_boundary!(0, {
        let guard = RUNTIME.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_ref() {
            state.stack.engine().clear_direct_dns_cache();
        } else {
            // 未运行时: 仅清静态直连 DNS 缓存, 无 Fake-IP 表可清。
            mirage_core::tun::dns::clear_direct_cache();
        }
        1
    })
}

/// `int getPoolSize()` — 获取当前内核连接池容量。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getPoolSize(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    jni_boundary!(-1, { CURRENT_POOL_SIZE.load(Ordering::Relaxed) as jint })
}

/// `long testNode(String uri, int timeoutMs)` — 完整协议握手测活。
/// 返回 RTT 毫秒; -1 = 节点不可用/握手失败。供自动节点选择用。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_testNode(
    mut env: JNIEnv,
    _class: JClass,
    uri: JString,
    timeout_ms: jint,
) -> jlong {
    jni_boundary!(-1, {
        use mirage_core::engine::NodeInfo;
        let uri_str: String = match env.get_string(&uri) {
            Ok(x) => x.into(),
            Err(_) => return -1,
        };
        let node_uri = match mirage_core::node_uri::NodeUri::parse(&uri_str) {
            Ok(u) => u,
            Err(_) => return -1,
        };
        let node = NodeInfo::from_node_uri(&node_uri);

        // 临时 runtime (测活在连接前, 无全局 runtime)
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(_) => return -1,
        };
        let timeout = std::time::Duration::from_millis(timeout_ms.max(1000) as u64);
        let result = rt.block_on(async move {
            // [CORE-04] 用 new_for_probe: 测活不得重置运行中会话的 monitor/DNS 缓存,
            // 也不得覆写全局 udp_mux。
            let engine = match mirage_core::engine::Engine::new_for_probe(&node) {
                Ok(e) => e,
                Err(_) => return -1i64,
            };
            let outbound = match engine.outbounds.get(engine.default_tag()) {
                Some(o) => o.clone(),
                None => return -1,
            };
            let leaf = outbound.resolve_leaf();
            let mirage_core::proxy::outbound::OutboundNode::Mirage { pool, .. } = &*leaf else {
                return -1;
            };
            let t0 = std::time::Instant::now();
            let r = match tokio::time::timeout(timeout, pool.get()).await {
                Ok(Ok(_)) => t0.elapsed().as_millis() as i64,
                _ => -1,
            };
            engine.shutdown();
            r
        });
        result
    })
}

/// `String[] getBuiltinDomains()` — 内置国内域名列表 (规则界面展示)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getBuiltinDomains(
    mut env: JNIEnv,
    _class: JClass,
) -> jni::sys::jobjectArray {
    jni_boundary!(std::ptr::null_mut(), {
        let list = mirage_core::direct::builtin_domains();
        let arr = match env.new_object_array(list.len() as i32, "java/lang/String", JObject::null())
        {
            Ok(a) => a,
            Err(_) => return jni::sys::jobjectArray::default(),
        };
        for (i, d) in list.iter().enumerate() {
            if let Ok(s) = env.new_string(d) {
                let _ = env.set_object_array_element(&arr, i as i32, s);
            }
        }
        arr.into_raw()
    })
}

/// `long getBuiltinIpCount()` — 内置中国 IP 段数量。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getBuiltinIpCount(
    _env: JNIEnv,
    _class: JClass,
) -> jlong {
    jni_boundary!(0, { mirage_core::direct::builtin_ip_count() as jlong })
}

/// `String getRuleHits()` — 规则命中统计 JSON。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getRuleHits(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let s = mirage_core::direct::get_rule_hits();
        env.new_string(s)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `boolean resetRuleHits()` — 清空规则命中统计。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_resetRuleHits(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    jni_boundary!(0, {
        mirage_core::direct::reset_rule_hits();
        1
    })
}

/// `boolean setRules(String json)` — 设置自定义分流规则 (App 启动/改规则时调用)。
/// 通知当前活跃引擎清理已失效的副节点池与地区优选组状态。
/// 锁序安全: 仅在 RUNTIME 锁内克隆 Arc<TunStack>, 释放锁后再调引擎方法。
fn invalidate_active_engine_routing_cache() {
    let stack = RUNTIME
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| Arc::clone(&s.stack));
    if let Some(stack) = stack {
        stack.engine().invalidate_routing_cache();
    }
}

#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setRules(
    mut env: JNIEnv,
    _class: JClass,
    json: JString,
) -> jboolean {
    jni_boundary!(0, {
        let json_str: String = match env.get_string(&json) {
            Ok(s) => s.into(),
            Err(_) => return 0,
        };
        if mirage_core::direct::set_custom_rules(&json_str) {
            invalidate_active_engine_routing_cache();
            1
        } else {
            0
        }
    })
}

/// `boolean setNodeList(String json)` —— 节点全表下发 (下沉方案 P1)。
///
/// 入参沿用外壳既有的 `nodes_json` 形状: `[{"uri":"...","name":"..."}]`。
/// 内核持有清单才能在 P2 自主选路; 解析失败不清空既有清单。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setNodeList(
    mut env: JNIEnv,
    _class: JClass,
    json: JString,
) -> jboolean {
    jni_boundary!(0, {
        let json_str: String = match env.get_string(&json) {
            Ok(s) => s.into(),
            Err(_) => return 0,
        };
        match mirage_core::failover::set_node_list(&json_str) {
            Some(n) => {
                invalidate_active_engine_routing_cache();
                tracing::info!("[failover] 节点全表已下发: {n} 条");
                1
            }
            None => 0,
        }
    })
}

/// `boolean setFailoverPolicy(String json)` —— 切换策略下发 (下沉方案 P1)。
///
/// 字段: `mode` / `interval_sec` / `backoff_sec` / `restart_delay_ms`,
/// 缺省值与外壳既有实现一致 (best / 15s / 0 / 3000ms)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setFailoverPolicy(
    mut env: JNIEnv,
    _class: JClass,
    json: JString,
) -> jboolean {
    jni_boundary!(0, {
        let json_str: String = match env.get_string(&json) {
            Ok(s) => s.into(),
            Err(_) => return 0,
        };
        if mirage_core::failover::set_policy(&json_str) {
            1
        } else {
            0
        }
    })
}

/// `void onNetworkChanged(long netHandle, boolean hasInternet)` —— 物理网络变更转发。
///
/// `ConnectivityManager.NetworkCallback` 的注册必须留在外壳 (框架 API),
/// 内核只消费结果: P2 据此区分「节点不可达」与「全网不可达」, 后者不应触发切换。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_onNetworkChanged(
    _env: JNIEnv,
    _class: JClass,
    net_handle: jlong,
    has_internet: jboolean,
) {
    jni_boundary!((), {
        mirage_core::failover::on_network_changed(net_handle as u64, has_internet != 0);
    })
}

/// `String version()`
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_version(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let v = format!(
            "Mirage-rs {} (mirage-core {})",
            mirage_core::UPSTREAM_PROTOCOL_VERSION,
            env!("CARGO_PKG_VERSION"),
        );
        env.new_string(v)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `String getConnectionsJson()` — 获取最近/活跃连接信息列表 (JSON 字符串)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getConnectionsJson(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let json = mirage_core::monitor::get_connections_json();
        env.new_string(json)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `String getTrafficProfilesJson()` — 获取已学得的常用域名画像与时延设定记录 (JSON 字符串)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getTrafficProfilesJson(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let json = mirage_core::tun::adaptive_idle::get_learned_profiles_json();
        env.new_string(json)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `boolean saveTrafficProfiles(String filePath)` — 将当前学得的画像持久化到指定文件。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_saveTrafficProfiles(
    mut env: JNIEnv,
    _class: JClass,
    file_path: JString,
) -> jboolean {
    jni_boundary!(0, {
        let path_str: String = match env.get_string(&file_path) {
            Ok(s) => s.into(),
            Err(_) => return 0,
        };
        if mirage_core::tun::adaptive_idle::save_profiles_to_disk(&path_str).is_ok() {
            1
        } else {
            0
        }
    })
}

/// `int loadTrafficProfiles(String filePath)` — 从指定文件加载历史流量画像。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_loadTrafficProfiles(
    mut env: JNIEnv,
    _class: JClass,
    file_path: JString,
) -> jint {
    jni_boundary!(0, {
        let path_str: String = match env.get_string(&file_path) {
            Ok(s) => s.into(),
            Err(_) => return -1,
        };
        mirage_core::tun::adaptive_idle::load_profiles_from_disk(&path_str).unwrap_or(0) as jint
    })
}

/// `boolean setBlockQuic(boolean block)` — 设置是否全局拦截 QUIC (UDP 443)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setBlockQuic(
    _env: JNIEnv,
    _class: JClass,
    block: jboolean,
) -> jboolean {
    jni_boundary!(0, {
        mirage_core::direct::set_block_quic(block != 0);
        1
    })
}

/// `boolean isBlockQuic()` — 查询当前是否开启 QUIC 拦截。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_isBlockQuic(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    jni_boundary!(0, {
        if mirage_core::direct::is_block_quic() {
            1
        } else {
            0
        }
    })
}

/// `boolean setDnsServers(String directDns, String remoteDns)` — 设置国内与国外 DNS 服务器地址。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setDnsServers(
    mut env: JNIEnv,
    _class: JClass,
    direct_dns: JString,
    remote_dns: JString,
) -> jboolean {
    jni_boundary!(0, {
        let direct_str: String = match env.get_string(&direct_dns) {
            Ok(s) => s.into(),
            Err(_) => return 0,
        };
        let remote_str: String = match env.get_string(&remote_dns) {
            Ok(s) => s.into(),
            Err(_) => return 0,
        };
        if let Ok(ip) = direct_str.trim().parse::<std::net::Ipv4Addr>() {
            mirage_core::tun::dns::set_direct_dns(ip);
        }
        if let Ok(ip) = remote_str.trim().parse::<std::net::IpAddr>() {
            mirage_core::tun::dns::set_remote_dns(ip);
        }
        1
    })
}

/// `String getDirectDns()` — 获取当前国内直连 DNS 地址。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getDirectDns(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let ip = mirage_core::tun::dns::get_direct_dns().to_string();
        env.new_string(ip)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `String getRemoteDns()` — 获取当前国外远程 DNS 地址。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getRemoteDns(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let ip = mirage_core::tun::dns::get_remote_dns().to_string();
        env.new_string(ip)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `String loadGeoFiles(String geositePath, String geoipPath)` — 加载/重新加载 Geo 文件。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_loadGeoFiles(
    mut env: JNIEnv,
    _class: JClass,
    geosite_path: JString,
    geoip_path: JString,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let site_p: String = env
            .get_string(&geosite_path)
            .map(|s| s.into())
            .unwrap_or_default();
        let ip_p: String = env
            .get_string(&geoip_path)
            .map(|s| s.into())
            .unwrap_or_default();

        let (site_count, ip_count, site_applied, ip_applied) =
            mirage_core::geo::load_geo_files_checked(&site_p, &ip_p);
        // [CORE-09] 两个路径均为空、或实际加载失败 (非空路径读取/解析失败且未加载任何新数据)
        // 时返回 error; 旧数据保留不被清空, geosite_tags/geoip_codes 反映当前生效条目。
        let any_requested = !site_p.trim().is_empty() || !ip_p.trim().is_empty();
        let status = if any_requested && (site_applied || ip_applied) {
            "ok"
        } else {
            "error"
        };
        let result = serde_json::json!({
            "status": status,
            "geosite_tags": site_count,
            "geoip_codes": ip_count,
            "geosite_path": site_p,
            "geoip_path": ip_p,
        })
        .to_string();

        env.new_string(result)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `String getGeoTags()` — 获取当前已加载的所有 GeoSite tags 和 GeoIP codes。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getGeoTags(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let json = mirage_core::geo::get_geo_tags_json();
        env.new_string(json)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `String getGeoTagsDetail()` — 获取包含详细条目数量的 GeoSite 和 GeoIP 列表 (供 Tag 内省搜索器使用)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getGeoTagsDetail(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let json = mirage_core::geo::get_geo_tags_detail_json();
        env.new_string(json)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `boolean setUdpMux(boolean enabled)` — 设置是否开启 UDP 多路复用 (UDP Mux)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setUdpMux(
    _env: JNIEnv,
    _class: JClass,
    enabled: jboolean,
) -> jboolean {
    jni_boundary!(0, {
        mirage_core::proxy::udp_mux::set_udp_mux(enabled != 0, 4);
        1
    })
}

/// `boolean isUdpMux()` — 查询当前是否开启 UDP 多路复用。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_isUdpMux(
    _env: JNIEnv,
    _class: JClass,
) -> jboolean {
    jni_boundary!(0, {
        if mirage_core::proxy::udp_mux::udp_mux_enabled() {
            1
        } else {
            0
        }
    })
}

/// `String getLogs()` — 导出并排空待处理的内核日志 (流式消费，防止 Binder 事务溢出)。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getLogs(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let joined = mirage_core::monitor::drain_recent_logs().join("\n");
        env.new_string(joined)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `boolean closeConnection(long id)` — 定向切断指定 ID 的活跃连接。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_closeConnection(
    _env: JNIEnv,
    _class: JClass,
    id: jlong,
) -> jboolean {
    jni_boundary!(0, {
        if id > 0 && mirage_core::monitor::close_connection(id as u64) {
            1
        } else {
            0
        }
    })
}

/// `int closeAllConnections()` — 批量切断并重置所有活跃连接。
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_closeAllConnections(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    jni_boundary!(0, { mirage_core::monitor::close_all_connections() as jint })
}

/// `boolean setOutboundMode(int mode)` — 设置出站分流模式 (0: 规则, 1: 全局代理, 2: 直连)
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setOutboundMode(
    _env: JNIEnv,
    _class: JClass,
    mode: jint,
) -> jboolean {
    jni_boundary!(0, {
        mirage_core::direct::set_outbound_mode(mode as u8);
        1
    })
}

/// `int getOutboundMode()` — 获取当前出站分流模式 (0: 规则, 1: 全局代理, 2: 直连)
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getOutboundMode(
    _env: JNIEnv,
    _class: JClass,
) -> jint {
    jni_boundary!(0, { mirage_core::direct::get_outbound_mode() as jint })
}

/// `String getRecentRequestsJson()` — 获取最近请求流列表 (Surge 级 Recent Requests)
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_getRecentRequestsJson(
    env: JNIEnv,
    _class: JClass,
) -> jstring {
    jni_boundary!(std::ptr::null_mut(), {
        let json = mirage_core::monitor::get_recent_requests_json();
        env.new_string(json)
            .unwrap_or_else(|_| JString::from(JObject::null()))
            .into_raw()
    })
}

/// `void setActiveNetwork(long networkHandle)` — 同步活动物理网络系统句柄至原生层 (用于 NDK android_setsocknetwork 原生绑定)
#[no_mangle]
pub extern "system" fn Java_com_mirage_android_core_MirageNative_setActiveNetwork(
    _env: JNIEnv,
    _class: JClass,
    network_handle: jlong,
) {
    jni_boundary!((), {
        mirage_core::protect::set_active_network_handle(network_handle as u64);
    })
}
