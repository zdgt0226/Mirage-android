//! 隧道 socket 保护钩子。
//!
//! Android 的 VPNService 要求: 代理软件自己的出站 socket 必须 `VpnService.protect(fd)`,
//! 否则隧道流量会重新被路由进 TUN 造成环路。iOS 的 `NEPacketTunnelProvider` 无此要求
//! (隧道 socket 默认走真实网络)。
//!
//! 各平台包装层 (mirage-jni) 在启动时注册回调; 内核 (proxy::pool) 在每建一条隧道 socket
//! 后立即调用。未注册时静默跳过 (桌面端/Linux 无此概念)。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// 保护回调: 输入原始 socket fd, 返回 ()。
pub type ProtectFn = Box<dyn Fn(i32) + Send + Sync>;

static PROTECT: OnceLock<ProtectFn> = OnceLock::new();
static ACTIVE_NET_HANDLE: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "android")]
type AndroidSetSockNetworkFn = unsafe extern "C" fn(u64, i32) -> i32;

/// android_setsocknetwork 失败 errno 是否表示**网络句柄已失效** ([CORE-12])。
///
/// 仅以下错误码说明底层网络已被系统销毁, 需要清空全局句柄自愈:
/// `ENONET` (64: Machine is not on the network) / `EINVAL` (22: 句柄非法) /
/// `ENODEV` (19: 设备已消失) / `ENOENT` (2: 无此条目)。
/// 其余错误 (如 `EBADF` 坏 fd、`EPERM` 权限不足) 是调用方/权限问题,
/// **不得**破坏全局句柄 —— 否则一个坏 fd 会毒化后续所有 socket 绑定。
pub fn should_clear_net_handle_errno(errno: i32) -> bool {
    matches!(
        errno,
        libc::ENONET | libc::EINVAL | libc::ENODEV | libc::ENOENT
    )
}

#[cfg(target_os = "android")]
static SET_SOCK_NETWORK_FN: OnceLock<Option<AndroidSetSockNetworkFn>> = OnceLock::new();

#[cfg(target_os = "android")]
fn bind_socket_to_network(net_handle: u64, fd: i32) -> bool {
    let fn_opt = SET_SOCK_NETWORK_FN.get_or_init(|| unsafe {
        let sym = libc::dlsym(
            libc::RTLD_DEFAULT,
            b"android_setsocknetwork\0".as_ptr() as *const _,
        );
        if !sym.is_null() {
            return Some(std::mem::transmute::<
                *mut libc::c_void,
                AndroidSetSockNetworkFn,
            >(sym));
        }
        let handle = libc::dlopen(b"libandroid.so\0".as_ptr() as *const _, libc::RTLD_NOW);
        if !handle.is_null() {
            let sym = libc::dlsym(handle, b"android_setsocknetwork\0".as_ptr() as *const _);
            if !sym.is_null() {
                return Some(std::mem::transmute::<
                    *mut libc::c_void,
                    AndroidSetSockNetworkFn,
                >(sym));
            }
        }
        None
    });

    if let Some(f) = fn_opt {
        let ret = unsafe { f(net_handle, fd) };
        if ret != 0 {
            let errno = std::io::Error::last_os_error();
            let errno_code = errno.raw_os_error().unwrap_or(0);
            tracing::warn!(
                "[protect] android_setsocknetwork(handle={}, fd={}) 失败: {} (errno={errno_code})",
                net_handle,
                fd,
                errno
            );
            // [CORE-12] 自愈仅对网络句柄失效类 errno (ENONET/EINVAL/ENODEV/ENOENT):
            // 这些错误码说明底层网络已被系统销毁, 立即清空 ACTIVE_NET_HANDLE, 避免
            // 后续套接字持续被死句柄毒化; EBADF/EPERM 等非网络销毁错误仅打 warn 日志,
            // 不破坏全局句柄。
            if should_clear_net_handle_errno(errno_code) {
                ACTIVE_NET_HANDLE.store(0, Ordering::Release);
            }
            return false;
        }
        true
    } else {
        false
    }
}

/// 记录当前底层活动物理网络的系统句柄 (来自 Network#getNetworkHandle)
pub fn set_active_network_handle(handle: u64) {
    ACTIVE_NET_HANDLE.store(handle, Ordering::Release);
}

/// 获取当前底层活动物理网络的系统句柄
pub fn get_active_network_handle() -> u64 {
    ACTIVE_NET_HANDLE.load(Ordering::Acquire)
}

/// 注册保护回调 (幂等, 重复注册忽略)。
pub fn set_protect_callback(f: ProtectFn) {
    let _ = PROTECT.set(f);
}

/// 保护一个 socket (未注册时无操作)。
pub fn protect(fd: i32) {
    // 1. 原生 NDK 物理网络显式绑定 (消除 Java 反射与 PFD 堆分配开销)
    #[cfg(target_os = "android")]
    {
        let handle = ACTIVE_NET_HANDLE.load(Ordering::Acquire);
        if handle != 0 {
            bind_socket_to_network(handle, fd);
        }
    }

    // 2. 调用系统 VpnService.protect(fd) 设置 SO_MARK 绕过 VPN
    if let Some(f) = PROTECT.get() {
        f(fd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_active_network_handle() {
        assert_eq!(get_active_network_handle(), 0);
        set_active_network_handle(1234567890);
        assert_eq!(get_active_network_handle(), 1234567890);
        set_active_network_handle(0);
        assert_eq!(get_active_network_handle(), 0);
    }

    /// [CORE-12] 网络句柄失效 errno 分类: 仅 ENONET/EINVAL/ENODEV/ENOENT 触发清空
    /// 全局句柄; EBADF/EPERM 等非网络销毁错误不得破坏全局句柄。
    #[test]
    fn test_should_clear_net_handle_errno() {
        // 网络句柄失效类 → 必须清空自愈
        assert!(should_clear_net_handle_errno(libc::ENONET));
        assert!(should_clear_net_handle_errno(libc::EINVAL));
        assert!(should_clear_net_handle_errno(libc::ENODEV));
        assert!(should_clear_net_handle_errno(libc::ENOENT));
        // 非网络销毁类 → 不得清空全局句柄
        assert!(!should_clear_net_handle_errno(libc::EBADF));
        assert!(!should_clear_net_handle_errno(libc::EPERM));
    }
}
