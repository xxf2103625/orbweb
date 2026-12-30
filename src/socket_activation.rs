//! 监听 fd 的继承:supervisor(systemd 的 socket unit)替我们把端口开着,把 fd 递进来。
//!
//! 为什么要它:`systemctl restart` 是 stop 再 start,老进程一退,端口就没人听了 —— 新进程
//! 起来之前那段(实测约 0.7 s,含 `ExecStartPre` 的 `check`)客户端只会吃到
//! `ConnectionRefused`。socket 由 supervisor 持有的时候,这段连接落在内核的 accept 队列里,
//! 新进程一开始 accept 就全接上,端口从头到尾没关过。
//!
//! 对上号的方式是**比本地地址**,不是比 `LISTEN_FDNAMES`:一个 socket unit 里多条
//! `ListenStream=` 共享同一个 fd 名字,名字对不上我们自己的 `listen[].id`。地址是
//! `validate()` 已经强制要求写成 `ip:port` 的(`src/main.rs` 里 `l.addr.parse::<SocketAddr>()`),
//! 所以两边都能解析成同一个 `SocketAddr`。
//!
//! 递进来的 fd 一律**不 CLOEXEC 关掉、不重复 bind**:pingora 拿到就直接
//! `TcpListener::from_raw_fd`(`vendor/pingora-core/src/listeners/l4.rs:362-366`),
//! 所以这里只负责挑出来、按配置里的写法登记进去,以及把没人认领的那几个关掉 ——
//! 不关的话它们会一直占着端口。

use std::net::SocketAddr;
use std::os::unix::io::RawFd;

/// systemd 约定:继承来的 fd 从 3 开始,数量在 `LISTEN_FDS` 里。
const FDS_START: RawFd = 3;

/// 一个继承来的监听 fd。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inherited {
    pub fd: RawFd,
    /// `getsockname` 读到的本地地址 —— 与配置里的 `listen[].addr` 比的就是它。
    pub addr: SocketAddr,
    /// `LISTEN_FDNAMES` 里同位置的那个名字,只为日志可读。
    pub name: Option<String>,
}

/// `LISTEN_FDS` 说要接几个 fd;没有这个环境变量就是没在用 socket activation。
///
/// 收一个取环境变量的函数而不是直接读 `std::env`,是为了让单测能喂假环境:进程环境变量是
/// 全局的,测试线程并行时会互相踩。
fn fd_range<E: Fn(&str) -> Option<String>>(env: E) -> Option<std::ops::Range<RawFd>> {
    let count: RawFd = env("LISTEN_FDS")?.trim().parse().ok()?;
    if count <= 0 {
        return None;
    }
    Some(FDS_START..FDS_START + count)
}

/// fd 名字列表,按位置对齐 fd;缺了就当没有名字。
fn fd_names<E: Fn(&str) -> Option<String>>(env: E, count: usize) -> Vec<Option<String>> {
    match env("LISTEN_FDNAMES") {
        Some(names) => {
            let mut names: Vec<Option<String>> = names
                .split(':')
                .map(|n| {
                    let n = n.trim();
                    (!n.is_empty()).then(|| n.to_string())
                })
                .collect();
            names.resize(count, None);
            names.truncate(count);
            names
        }
        None => vec![None; count],
    }
}

/// 读出 fd 的本地地址;不是 inet 套接字就返回 `None`。
fn local_addr(fd: RawFd) -> Option<SocketAddr> {
    let mut raw: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockname(
            fd,
            &mut raw as *mut libc::sockaddr_storage as *mut libc::sockaddr,
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    // `sockaddr_storage` 是按「任何套接字地址」对齐的,族也确认过了,所以可以按具体族读;
    // 不能 transmute —— 两个结构体大小不同,而 `SocketAddr::from([u8; 16])` 只会按 IPv6 解析。
    match i32::from(raw.ss_family) {
        libc::AF_INET => {
            let a =
                unsafe { &*(&raw as *const libc::sockaddr_storage as *const libc::sockaddr_in) };
            let ip =
                std::net::IpAddr::V4(std::net::Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)));
            Some(SocketAddr::new(ip, u16::from_be(a.sin_port)))
        }
        libc::AF_INET6 => {
            let a =
                unsafe { &*(&raw as *const libc::sockaddr_storage as *const libc::sockaddr_in6) };
            let ip = std::net::IpAddr::V6(std::net::Ipv6Addr::from(a.sin6_addr.s6_addr));
            Some(SocketAddr::new(ip, u16::from_be(a.sin6_port)))
        }
        _ => None,
    }
}

/// 是不是流式套接字。unix/dgram 递进来没用,而且 `SocketAddr` 也读不出来,这里挡掉。
fn is_stream(fd: RawFd) -> bool {
    let mut kind: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            &mut kind as *mut libc::c_int as *mut libc::c_void,
            &mut len,
        )
    };
    rc == 0 && kind == libc::SOCK_STREAM
}

/// 把 fd 设成非阻塞,成功返回 `true`。
///
/// 这一步是复用 fd 的前提,不是卫生问题:pingora 走的是
/// `TcpSocket::from_std_stream` + 对已在听的 socket 再 `listen()`
/// (`vendor/pingora-core/src/listeners/l4.rs:227-239`),它默认 fd 本来就带 `O_NONBLOCK` ——
/// 它自己的交接里 fd 来自 tokio 建的监听口,确实带。systemd(以及任何自己 bind 的 supervisor)
/// 递来的是**阻塞** fd,于是 accept 落在内核里阻塞,而连进来的请求被 accept 之后没人读:
/// 实测连接 `ESTAB`、`Recv-Q` 里堆着请求字节,进程活着但永远不答话。
fn set_nonblocking(fd: RawFd) -> bool {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return false;
    }
    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0 }
}

/// 把 supervisor 递来的监听 fd 收齐(返回的 fd 都已设为非阻塞,见 [`set_nonblocking`])。
pub fn collect() -> Vec<Inherited> {
    let env = |key: &str| std::env::var(key).ok();
    // 闭包不捕获任何东西,所以是 Copy:两次都按值传,不用借用。
    let range = match fd_range(env) {
        Some(range) => range,
        None => return Vec::new(),
    };
    let names = fd_names(env, range.clone().count());
    range
        .zip(names)
        .filter_map(|(fd, name)| {
            if !is_stream(fd) {
                return None;
            }
            let addr = local_addr(fd)?;
            if !set_nonblocking(fd) {
                log::warn!(
                    "socket activation: cannot set O_NONBLOCK on inherited socket {} ({}); \
                     pingora would block in accept() and never answer",
                    name.as_deref().unwrap_or("unnamed"),
                    addr
                );
            }
            Some(Inherited { fd, addr, name })
        })
        .collect()
}

/// 对上了什么、多出来什么、缺了什么。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Matched {
    /// `(配置里的 addr 原样写法, fd)` —— 原样写法就是 pingora 查表用的键。
    pub used: Vec<(String, RawFd)>,
    /// 递来了但没有任何监听口认领的 fd:调用方要关掉,不然端口一直被占着。
    pub extra: Vec<Inherited>,
    /// 配置里有、但没拿到 fd 的地址:正常去 bind(supervisor 没在听这个口时才走得通)。
    pub missing: Vec<String>,
}

/// 按本地地址把继承来的 fd 摊到配置的监听地址上。纯函数,单测打的就是它。
pub fn match_addrs(inherited: &[Inherited], configured: &[String]) -> Matched {
    let mut matched = Matched::default();
    let mut pool: Vec<&Inherited> = inherited.iter().collect();
    for addr in configured {
        let want: Option<SocketAddr> = addr.parse().ok();
        let hit = want.and_then(|want| pool.iter().position(|f| f.addr == want));
        match hit {
            Some(i) => {
                let fd = pool.remove(i);
                matched.used.push((addr.clone(), fd.fd));
            }
            None => matched.missing.push(addr.clone()),
        }
    }
    matched.extra = pool.into_iter().cloned().collect();
    matched
}

/// 从没人认领的那一发里,按地址取走一个。
///
/// 管理口(`server.admin.listen`)不是 `listen[]` 的一员,pingora 从不问它要 fd —— 可 socket unit
/// 一旦持有那个端口,我们自己 bind 就是与递进来的那一发抢端口(EADDRINUSE),所以它必须在这里
/// 被认领,交给 `AdminService` 直接用。
///
/// 口径与 [`match_addrs`] 一致:比的是 `getsockname` 读到的地址。配置里的写法解析不出
/// `SocketAddr`(写成 `unix:/path`,或 `localhost:18080`)就什么都不取;等价但不同族的拼法
/// (`[::ffff:127.0.0.1]:18080`)也不算同一个地址 —— 剩下的那一发由调用方关掉。
pub fn claim(inherited: &mut Vec<Inherited>, addr: &str) -> Option<Inherited> {
    let want: SocketAddr = addr.parse().ok()?;
    let idx = inherited.iter().position(|f| f.addr == want)?;
    Some(inherited.remove(idx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inh(fd: RawFd, addr: &str) -> Inherited {
        Inherited {
            fd,
            addr: addr.parse().unwrap(),
            name: None,
        }
    }

    /// 键必须是配置里的**原样写法**:pingora 拿 `listen[].addr` 的字符串去查这张表
    /// (`listeners/l4.rs:362`),写成 `[::ffff:127.0.0.1]:80` 这种等价拼法就查不到,
    /// 于是它去 bind —— 端口被 supervisor 占着,直接 EADDRINUSE。
    #[test]
    fn a_matched_fd_is_keyed_by_the_config_spelling() {
        let inherited = vec![inh(3, "127.0.0.1:8080"), inh(4, "127.0.0.1:8443")];
        let configured = vec!["127.0.0.1:8080".to_string(), "127.0.0.1:8443".to_string()];
        let got = match_addrs(&inherited, &configured);
        assert_eq!(
            got.used,
            vec![
                ("127.0.0.1:8080".to_string(), 3),
                ("127.0.0.1:8443".to_string(), 4)
            ]
        );
        assert!(got.missing.is_empty() && got.extra.is_empty());
    }

    /// 多递的口必须报出来让调用方关掉:占着端口的空闲 fd 会让下一次启动 bind 不上。
    #[test]
    fn an_unclaimed_fd_is_reported_rather_than_left_open() {
        let inherited = vec![inh(3, "127.0.0.1:8080"), inh(4, "127.0.0.1:9999")];
        let configured = vec!["127.0.0.1:8080".to_string()];
        let got = match_addrs(&inherited, &configured);
        assert_eq!(got.used, vec![("127.0.0.1:8080".to_string(), 3)]);
        assert_eq!(got.extra.iter().map(|f| f.fd).collect::<Vec<_>>(), vec![4]);
        assert!(got.missing.is_empty());
    }

    /// 管理口那一发在 `match_addrs` 那一轮永远是「多出来的」(它不在 `listen[]` 里),所以要单独
    /// 认领一次;认领走的是同一个地址口径,别的一发也不顺带走。
    #[test]
    fn the_admin_socket_is_claimed_from_the_extras() {
        let mut extra = vec![inh(5, "127.0.0.1:18080"), inh(6, "127.0.0.1:8443")];
        let got = claim(&mut extra, "127.0.0.1:18080").expect("管理口那一发");
        assert_eq!(got.fd, 5);
        assert_eq!(extra.iter().map(|f| f.fd).collect::<Vec<_>>(), vec![6]);
    }

    /// 认不出来的写法不认领(`unix:` 与 `localhost:` 都解析不出 `SocketAddr`),等价拼法也不算
    /// 同一个地址:那一发留给调用方关掉,而不是当成管理口用出去。
    #[test]
    fn a_spelling_that_is_not_an_addr_claims_nothing() {
        let mut extra = vec![inh(5, "127.0.0.1:18080")];
        assert!(claim(&mut extra, "localhost:18080").is_none());
        assert!(claim(&mut extra, "unix:/run/orbweb/admin.sock").is_none());
        assert!(claim(&mut extra, "[::ffff:127.0.0.1]:18080").is_none());
        assert_eq!(extra.len(), 1, "没认领就不能从列表里少一发");
    }

    /// 配置里有、supervisor 没给的口要自己去 bind —— 少写一条 `ListenStream=` 是这个形状。
    #[test]
    fn a_configured_addr_without_a_fd_falls_back_to_binding() {
        let inherited = vec![inh(3, "127.0.0.1:8080")];
        let configured = vec!["127.0.0.1:8080".to_string(), "127.0.0.1:18081".to_string()];
        let got = match_addrs(&inherited, &configured);
        assert_eq!(got.used, vec![("127.0.0.1:8080".to_string(), 3)]);
        assert_eq!(got.missing, vec!["127.0.0.1:18081".to_string()]);
        assert!(got.extra.is_empty());
    }

    /// `LISTEN_FDS=0` 与没有这个变量都是「没在用 socket activation」,不能去碰 fd 3。
    #[test]
    fn no_inherited_fds_means_no_fd_range() {
        assert_eq!(fd_range(|_| None), None);
        assert_eq!(fd_range(|_| Some("0".into())), None);
        assert_eq!(fd_range(|_| Some("nope".into())), None);
        assert_eq!(fd_range(|_| Some("2".into())), Some(3..5));
    }

    /// `LISTEN_FDNAMES` 比 fd 少时补空,多的不要 —— 否则日志里名字会错位。
    #[test]
    fn names_line_up_with_fds_even_when_the_list_is_short() {
        let names = fd_names(|_| Some("web:".into()), 3);
        assert_eq!(names, vec![Some("web".into()), None, None]);
    }

    /// 真的拿一个监听 socket 走一遍 `getsockname` 这条路:上面那些单测都是喂的假地址,
    /// 只有这条会碰到 libc 调用与结构体转换。
    #[test]
    fn a_real_listening_socket_reads_back_its_address() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let expected = listener.local_addr().unwrap();
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&listener);
        assert!(is_stream(fd), "a TCP listener is a stream socket");
        assert_eq!(local_addr(fd), Some(expected));
        // 非套接字的 fd 读不出地址,不能崩也不能认错。
        assert_eq!(local_addr(-1), None);
    }

    /// supervisor 递来的是阻塞 fd(supervisor 自己 bind 的),不补 `O_NONBLOCK` 的话
    /// pingora 的 accept 会阻塞在内核里、请求被 accept 之后没人读。
    #[test]
    fn an_inherited_blocking_fd_is_made_non_blocking() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let fd = std::os::unix::io::AsRawFd::as_raw_fd(&listener);
        // std 建的监听口可能是非阻塞的,这里显式退回阻塞态,模拟 systemd 递来的样子。
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, 0) }, 0);
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_NONBLOCK,
            0,
            "起点必须是阻塞的"
        );
        assert!(set_nonblocking(fd));
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_NONBLOCK,
            0,
            "之后必须带上 O_NONBLOCK"
        );
        assert!(!set_nonblocking(-1), "坏 fd 要报失败,不能假装成功");
    }
}
