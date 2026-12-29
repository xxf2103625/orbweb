//! 后端地址:数字 `IP:port`,或者一个域名加端口。
//!
//! 存在的理由不是「想支持域名」,而是不能把域名直接交给 pingora:`HttpPeer::new` 里是
//! `address.to_socket_addrs().unwrap()`(`vendor/pingora-core/src/upstreams/peer.rs:718-722`),
//! 一次解析既是在 async worker 上做阻塞 getaddrinfo,又是**解析失败直接 panic**。所以本模块自己解析,
//! 交给连接层的永远是数字地址。
//!
//! 配置检查(`orbweb check`)只用 [`parse_server_addr`] 判语法,**不查 DNS** —— 预检不能依赖外网,
//! 否则一台断网的机器连配置都验不了。真正解析发生在建池与 reload 发布后端集合的时候。

use std::net::{IpAddr, SocketAddr, ToSocketAddrs};

/// 配置里写下的一个后端地址。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ServerAddr {
    /// 数字地址:永不解析,原样用。
    Numeric(SocketAddr),
    /// 域名 + 端口:建池时解析成一组数字地址。
    Name { host: String, port: u16 },
}

impl ServerAddr {
    /// 配置里怎么写就怎么还原(域名已转小写),用于错误信息与去重键。
    pub fn to_config_string(&self) -> String {
        match self {
            ServerAddr::Numeric(a) => a.to_string(),
            ServerAddr::Name { host, port } => format!("{host}:{port}"),
        }
    }

    pub fn is_name(&self) -> bool {
        matches!(self, ServerAddr::Name { .. })
    }
}

/// 解析配置里写的一个后端地址。
///
/// 规则刻意收紧在「`host:port`」这一种形状:不要 scheme、不要路径、端口必须写。理由是这一串会被
/// 拼进连接地址,含糊的形状(`https://host/`、只有主机名、尾部斜杠)每一项都有一种「看起来能用但
/// 连错地方」的解读,而端口在这里没有可推断的默认值(HTTP 80 还是 HTTPS 443 取决于 `tls:`,
/// 猜错就是连上一台不相干的机器)。
pub fn parse_server_addr(raw: &str) -> Result<ServerAddr, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty server address".into());
    }
    if trimmed.contains('/') {
        return Err(format!("server `{raw}` must not contain a path"));
    }
    if let Some(rest) = trimmed.find("://").map(|i| &trimmed[i + 3..]) {
        // 带 scheme 的写法留给 `ai_proxy` 的 `base_url`;后端列表里只收 `host:port`。
        let _ = rest;
        return Err(format!(
            "server `{raw}` must be `host:port` without a scheme"
        ));
    }
    // IPv6 字面量带冒号,必须用方括号包起来才能和 `host:port` 分开。
    if trimmed.starts_with('[') {
        let Some(end) = trimmed.find(']') else {
            return Err(format!("server `{raw}` has an unterminated `[`"));
        };
        let host = &trimmed[1..end];
        let rest = &trimmed[end + 1..];
        let Some(port) = rest.strip_prefix(':') else {
            return Err(format!("server `{raw}` needs a port after `]`"));
        };
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("server `{raw}` has an invalid port"))?;
        if port == 0 {
            return Err(format!("server `{raw}` has port 0"));
        }
        return match host.parse::<IpAddr>() {
            Ok(ip) => Ok(ServerAddr::Numeric(SocketAddr::new(ip, port))),
            Err(_) => Ok(ServerAddr::Name {
                host: normalize_host(host)?,
                port,
            }),
        };
    }
    // 只有一个冒号才可能是 `host:port`;多个冒号说明这是个没加方括号的 IPv6 字面量。
    let mut parts = trimmed.rsplitn(2, ':');
    let port = parts
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .filter(|p| *p != 0);
    let Some(port) = port else {
        return Err(format!(
            "server `{raw}` needs a `:port` (port 0 is not usable)"
        ));
    };
    let host = parts.next().unwrap_or_default();
    if host.is_empty() {
        return Err(format!("server `{raw}` has no host before the port"));
    }
    // 带冒号的主机名一律要求方括号:`2001:db8::1:8080` 本身就是一个合法 IPv6 地址,把最后一段
    // 当成端口是猜。宁可让操作者多打两个字符,也不猜一个可能连错的地方。
    if host.contains(':') {
        return Err(format!(
            "server `{raw}` looks like an IPv6 literal; write it as `[{host}]:{port}`"
        ));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ServerAddr::Numeric(SocketAddr::new(ip, port)));
    }
    Ok(ServerAddr::Name {
        host: normalize_host(host)?,
        port,
    })
}

/// 主机名的规范化与小写。域名大小写不敏感,而端口与去重键是字符串比较,不统一会漏掉重复项。
pub(crate) fn normalize_host(host: &str) -> Result<String, String> {
    if host.len() > 253 {
        return Err(format!("host `{host}` is longer than 253 characters"));
    }
    for label in host.split('.') {
        if label.is_empty() {
            return Err(format!("host `{host}` has an empty label"));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(format!(
                "host `{host}` has a character outside `[A-Za-z0-9._-]`"
            ));
        }
    }
    Ok(host.to_ascii_lowercase())
}

/// 解析成一个或多个数字地址。数字地址走快路径,一次系统调用都不做。
///
/// 排序是为了让同一份配置每次得到同一个后端顺序:一致性哈希与状态页都会因此稳定下来,
/// 否则一次重启换了 A 记录的顺序就能让全部键重新分布一遍。
pub fn resolve(addr: &ServerAddr) -> Result<Vec<SocketAddr>, String> {
    let found = match addr {
        ServerAddr::Numeric(a) => return Ok(vec![*a]),
        ServerAddr::Name { host, port } => (host.as_str(), *port)
            .to_socket_addrs()
            .map_err(|e| format!("resolving `{host}`: {e}"))?
            .collect::<Vec<_>>(),
    };
    let mut addrs: Vec<SocketAddr> = found.into_iter().collect();
    if addrs.is_empty() {
        return Err(format!(
            "`{}` resolved to no address",
            addr.to_config_string()
        ));
    }
    addrs.sort();
    addrs.dedup();
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_addresses_are_not_resolved() {
        for raw in ["192.0.2.7:8080", "[2001:db8::1]:443"] {
            let parsed = parse_server_addr(raw).expect(raw);
            assert!(!parsed.is_name(), "{raw} must be numeric");
            let got = resolve(&parsed).expect("numeric resolve never fails");
            assert_eq!(got.len(), 1, "{raw} resolves to itself");
        }
    }

    #[test]
    fn a_name_keeps_its_port_and_loses_its_case() {
        let parsed = parse_server_addr("API.OpenAI.com:443").expect("a name with a port");
        assert_eq!(
            parsed,
            ServerAddr::Name {
                host: "api.openai.com".into(),
                port: 443
            }
        );
        assert_eq!(parsed.to_config_string(), "api.openai.com:443");
    }

    #[test]
    fn ambiguous_spellings_are_refused_rather_than_guessed() {
        // 端口不可推断:猜 80 还是 443 都可能连到一台不相干的机器。
        for raw in [
            "api.openai.com",
            "https://api.openai.com/v1",
            "api.openai.com:0",
            "api.openai.com:80/",
            ":8080",
            "api.openai.com:abc",
            "api..openai.com:443",
            "api openai.com:443",
            "[2001:db8::1",
            "[2001:db8::1]",
            "::1:8080",
        ] {
            let err = parse_server_addr(raw)
                .err()
                .unwrap_or_else(|| panic!("`{raw}` must be refused"));
            assert!(
                err.contains(raw.trim()) || err.contains("host") || err.contains("port"),
                "`{raw}` refused with an unhelpful message: {err}"
            );
        }
    }

    #[test]
    fn a_bare_ipv6_asks_for_the_bracket_form() {
        let err = parse_server_addr("::1:8080").expect_err("ambiguous IPv6");
        assert!(err.contains("IPv6"), "{err}");
    }

    #[test]
    fn localhost_resolves_to_loopback_on_either_family() {
        let addrs = resolve(&ServerAddr::Name {
            host: "localhost".into(),
            port: 8080,
        })
        .expect("localhost resolves on any machine");
        assert!(!addrs.is_empty());
        assert!(
            addrs
                .iter()
                .all(|a| a.port() == 8080 && a.ip().is_loopback()),
            "{addrs:?}"
        );
        assert!(addrs.windows(2).all(|w| w[0] < w[1]), "sorted and stable");
    }

    #[test]
    fn a_name_nobody_has_registered_fails_with_a_message() {
        let err = resolve(&ServerAddr::Name {
            host: "no-such-host.invalid".into(),
            port: 80,
        })
        .expect_err(".invalid is reserved and must not resolve");
        assert!(err.contains("no-such-host.invalid"), "{err}");
    }
}
