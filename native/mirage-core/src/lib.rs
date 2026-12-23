//! # mirage-core — Mirage-rs 移动端裁剪内核
//!
//! 从 [`mirage-rs`](https://github.com/zdgt0226/Mirage-rs) 裁剪出来的**平台无关**协议核心,
//! 专为 Android / iOS 移动客户端设计:
//!
//! ```text
//! App (Kotlin/Swift UI + VpnService/NEPacketTunnelProvider)
//!   │  JNI / FFI
//!   ▼
//! [本 crate] mirage-core
//!   ├── vendored 协议内核 (crypto / pool / outbound / tunnel / fake_ip / node_uri)
//!   │      └─ 与 mirage-rs 上游协议逐字节兼容 (TLS1.3 仿真握手 / ChaCha20-Poly1305 分帧 / PFS)
//!   └── tun 引擎 (smoltcp) —— TUN 接口 → smoltcp 用户态协议栈 → Mirage 隧道
//!
//! 裁剪边界见 `docs/ARCHITECTURE.md`; vendored 代码同步见 `native/vendor-sync.sh`。
//!
//! ## 平台接入
//! - Android: `native/mirage-jni` (JNI cdylib, 拿 VpnService 的 TUN fd + protect 回调)
//! - iOS:     `native/mirage-ios` (规划中, 见 `docs/IOS_PORTING.md`)

pub mod attribution;
pub mod command_server;
pub mod config;
pub mod crypto;
/// 未鉴权的本机调试 REST 接口。
///
/// Android 不隔离 App 之间的 loopback: 任何持有 INTERNET 权限的应用都能访问
/// 127.0.0.1:9090, 读取 DNS / 连接状态, 并通过 POST /debug/control 关闭全部连接。
/// 因此该模块仅在显式开启 `debug-server` feature 时才编译, 默认无论 debug 还是 release 均不编译。
#[cfg(feature = "debug-server")]
pub mod debug_server;
pub mod direct;
pub mod direct_cn_domains;
pub mod direct_cn_ipv4;
pub mod dns;
pub mod engine;
pub mod failover;
pub mod geo;
pub mod monitor;
pub mod net_util;
pub mod node_uri;
pub mod protect;
pub mod proxy;
pub mod time_sync;
pub mod tun;

/// 版本信息 (跟随 vendored 协议版本, 见 vendor/SYNC.md)。
pub const PROTOCOL_SYNC: &str = include_str!("vendor/SYNC.md");

/// 对齐的上游 Mirage-rs 协议兼容版本 (供 JNI version() 与诊断展示)。
pub const UPSTREAM_PROTOCOL_VERSION: &str = "v0.17.12";
