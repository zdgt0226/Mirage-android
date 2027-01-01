//! 网络地址小工具。

/// 限制内核 TCP 未发送队列下限 (16KB, 参考 hikyaku / Linux & macOS 防缓冲膨胀实践):
/// 防止大流量下载在内核发送缓冲积压过多未发送字节, 改善弱网交互延迟与丢包恢复响应。
/// 不支持的平台或内核静默忽略 (best-effort)。
pub const TUNNEL_TCP_NOTSENT_LOWAT: u32 = 16_384;

/// 设置 `TCP_NOTSENT_LOWAT` (Linux/Android best-effort, 失败忽略): 限制内核未发送队列,
/// 降低弱网下发送缓冲膨胀导致的交互延迟。其余平台静默 no-op。
pub fn set_tcp_notsent_lowat(raw_fd: libc::c_int, bytes: u32) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        // SAFETY: fd 由调用方持有的有效 TcpStream 提供; val 与长度与 setsockopt 契约一致。
        unsafe {
            let val: libc::c_int = bytes as libc::c_int;
            let _ = libc::setsockopt(
                raw_fd,
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                &val as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (raw_fd, bytes);
    }
}

/// 拼 `host:port`, **IPv6 字面量自动加方括号** —— 裸 v6 直接 `format!("{}:{}")` 会产生
/// 歧义串 (如 `2606::1:443` / `:::443`), 解析/bind/connect 都会失败。
///
/// - v6 字面量 (`2606::1`, `::`, `::1`) → `[2606::1]:443` / `[::]:443`
/// - v4 字面量 / 域名 / 已带括号 → 原样拼 (`1.2.3.4:443`, `example.com:443`)
pub fn join_host_port(host: &str, port: u16) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::join_host_port;

    #[cfg(target_os = "linux")]
    #[test]
    fn sets_tcp_notsent_lowat_on_linux_socket() {
        use std::os::fd::AsRawFd;
        let lis = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = lis.local_addr().unwrap();
        let sock = std::net::TcpStream::connect(addr).unwrap();
        super::set_tcp_notsent_lowat(sock.as_raw_fd(), super::TUNNEL_TCP_NOTSENT_LOWAT);

        let mut val: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_NOTSENT_LOWAT,
                &mut val as *mut libc::c_int as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(rc, 0, "getsockopt(TCP_NOTSENT_LOWAT) 应成功");
        assert_eq!(val as u32, super::TUNNEL_TCP_NOTSENT_LOWAT);
    }

    #[test]
    fn brackets_v6_literals() {
        assert_eq!(
            join_host_port("2606:4700:4700::1111", 443),
            "[2606:4700:4700::1111]:443"
        );
        assert_eq!(join_host_port("::1", 8443), "[::1]:8443");
        assert_eq!(
            join_host_port("::", 443),
            "[::]:443",
            "服务端 v6 全接口 bind"
        );
    }

    #[test]
    fn passes_v4_and_domain_through() {
        assert_eq!(join_host_port("1.2.3.4", 443), "1.2.3.4:443");
        assert_eq!(join_host_port("example.com", 443), "example.com:443");
        assert_eq!(join_host_port("0.0.0.0", 1080), "0.0.0.0:1080");
    }

    #[test]
    fn already_bracketed_stays_valid() {
        // 已带括号的输入 (parse::<Ipv6Addr> 失败) → 原样, 结果仍是合法 socket 串。
        assert_eq!(join_host_port("[::1]", 443), "[::1]:443");
    }

    #[test]
    fn results_parse_as_socketaddr() {
        // 端到端: 产物必须能 parse 成 SocketAddr (裸 format 的 v6 会在这里挂)。
        use std::net::SocketAddr;
        for (h, p) in [
            ("2606::1", 443u16),
            ("::1", 80),
            ("::", 443),
            ("1.2.3.4", 8443),
        ] {
            let s = join_host_port(h, p);
            assert!(
                s.parse::<SocketAddr>().is_ok(),
                "{s} 应能 parse 成 SocketAddr"
            );
        }
    }
}
