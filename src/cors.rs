//! `location.cors`:跨源响应头,以及预检(OPTIONS)由谁答。
//!
//! 口径见 [docs/04-features.md](../docs/04-features.md) 的 CORS 一节。三条要紧的:
//!
//! - **预检由 orbweb 直接答 204,不回源**,也不过 `basic_auth` / `ai_proxy` 的客户端密钥 /
//!   `auth_request` —— 浏览器发预检时不带 `Authorization`,也不带它打算发的那些自定义头(它只在
//!   `Access-Control-Request-Headers` 里**报名字**),所以那道门只会让每次跨源调用先撞一次 401。
//!   限速与 ACL 照算:预检是真实请求,花真实算力,被封的地址也不该白拿一次答话。
//! - **回具体 Origin 时必带 `Vary: Origin`**,而且缓存键要跟着带上 Origin
//!   ([`crate::proxy`] 的 `cache_key_callback`):否则 A 源的答案存下来发给 B 源,浏览器会拒,
//!   而运维在日志里看不见任何异常。
//! - **`credentials: true` 与 `origins: ["*"]` 互斥**:浏览器见到 `Allow-Origin: *` 又带着凭证会
//!   直接判失败,这样的配置写出来就是死的,所以在 `check` 里拦掉,不等线上发现。

use std::time::Duration;

use http::{HeaderName, HeaderValue, Method};
use serde::Deserialize;

/// 预检结果能被浏览器缓存多久。600 秒是「一次页面会话里不必再问第二次」的量级,又不至于让一次
/// 配置改动要等很久才在客户端生效。
pub(crate) const DEFAULT_MAX_AGE: Duration = Duration::from_secs(600);

/// 配置里写下的 CORS。整块缺省就是这个 location 不管跨源:一个 CORS 头都不盖,预检照旧回源。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(default)]
pub struct CorsConfig {
    /// 允许的源,写全`scheme://host[:port]`。`*` 是任意源(此时不能再开 `credentials`)。
    pub origins: Vec<String>,
    /// 预检允许的方法。`*` 表示「报什么就允什么」。
    pub methods: Vec<String>,
    /// 预检允许的请求头名。`*` 表示「报什么就允什么」。
    pub headers: Vec<String>,
    /// 允许带凭证(`Access-Control-Allow-Credentials: true`)。
    pub credentials: bool,
    /// 预检结果在浏览器里缓存多久。
    #[serde(with = "humantime_serde")]
    pub max_age: Option<Duration>,
}

/// 编译好的一份 CORS 规则:通配与否则已定,列表已拼成要写进答话的那串字节。
#[derive(Debug)]
pub(crate) struct Cors {
    /// 精确匹配的源,存小写副本;比较时把来头也转小写(Origin 的 scheme 与 host 按 URL 规范本就
    /// 大小写不敏感,浏览器给出来的也总是小写)。
    origins: Vec<String>,
    wildcard_origin: bool,
    /// 非通配时预检要回的 `Access-Control-Allow-Methods`,配置原样、逗号连接。
    methods: String,
    wildcard_method: bool,
    /// 非通配时要逐个校验的请求头名(小写),以及预检回的那串。
    header_set: Vec<String>,
    allow_headers: String,
    wildcard_headers: bool,
    credentials: bool,
    max_age: u64,
}

/// HTTP token(RFC 9110 §5.6.2):方法名与头名都只能是这个字符集。
fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            matches!(b,
                b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_'
                | b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z')
        })
}

/// 源要写成 `scheme://host[:port]`,不带路径、不带尾斜杠:带斜杠的 `https://a.test/` 与浏览器发来
/// 的 `https://a.test` 是两个字符串,写进去就永远匹配不上,这种错必须在启动时说而不是在线上表现成
/// 「只有我这边能通」。
fn check_origin(at: &str, origin: &str, errors: &mut Vec<String>) {
    let Some((scheme, rest)) = origin.split_once("://") else {
        errors.push(format!(
            "{at}: origin `{origin}` 要写成 scheme://host[:port],例如 https://a.test"
        ));
        return;
    };
    if !matches!(scheme, "http" | "https") {
        errors.push(format!(
            "{at}: origin `{origin}` 的 scheme 只能是 http 或 https"
        ));
    }
    if rest.contains('/') || rest.is_empty() {
        errors.push(format!(
            "{at}: origin `{origin}` 不能带路径或尾斜杠,浏览器发来的 Origin 也没有"
        ));
    }
    if rest.contains(char::is_whitespace) || rest.contains('@') {
        errors.push(format!("{at}: origin `{origin}` 里有空格或 `@`,不像一个源"));
    }
}

impl Cors {
    pub(crate) fn compile(at: &str, cfg: &CorsConfig) -> Result<Cors, String> {
        let mut errors = Vec::new();
        if cfg.origins.is_empty() {
            errors.push(format!(
                "{at}: `origins` 不能是空的 —— 一个都不允许就等于别写这一整块"
            ));
        }
        let wildcard_origin = cfg.origins.iter().any(|o| o == "*");
        if wildcard_origin && cfg.origins.len() > 1 {
            errors.push(format!(
                "{at}: `origins` 里同时有 `*` 和具体源:`*` 已经把所有源包括进去了,留着一个具体源只会让人以为它在起作用"
            ));
        }
        if wildcard_origin && cfg.credentials {
            errors.push(format!(
                "{at}: `credentials: true` 与 `origins: [\"*\"]` 不能同时成立 —— 浏览器见到 `Access-Control-Allow-Origin: *` 又带凭证会直接判失败"
            ));
        }
        if !wildcard_origin {
            for origin in &cfg.origins {
                check_origin(at, origin, &mut errors);
            }
        }
        if cfg.methods.is_empty() {
            errors.push(format!("{at}: `methods` 不能是空的"));
        }
        for method in &cfg.methods {
            if method != "*" && !is_token(method) {
                errors.push(format!(
                    "{at}: 方法 `{method}` 不是合法的 token(空、有空格或有分隔符字符)"
                ));
            }
        }
        if cfg.methods.iter().any(|m| m == "*") && cfg.methods.len() > 1 {
            errors.push(format!(
                "{at}: `methods` 里同时有 `*` 和具体方法:通配已经把什么都包括了,留着一个具体方法只会让人以为它在收窄"
            ));
        }
        let mut header_set = Vec::with_capacity(cfg.headers.len());
        for name in &cfg.headers {
            if name == "*" {
                continue;
            }
            if !is_token(name) {
                errors.push(format!("{at}: 头名 `{name}` 不是合法的 token"));
            }
            let lower = name.to_ascii_lowercase();
            if !header_set.contains(&lower) {
                header_set.push(lower);
            }
        }
        if cfg.headers.iter().any(|h| h == "*") && cfg.headers.len() > 1 {
            errors.push(format!(
                "{at}: `headers` 里同时有 `*` 和具体头名,同 `origins` 那条理由"
            ));
        }
        let max_age = cfg.max_age.unwrap_or(DEFAULT_MAX_AGE);
        if errors.is_empty() {
            Ok(Cors {
                origins: cfg
                    .origins
                    .iter()
                    .filter(|o| *o != "*")
                    .map(|o| o.to_ascii_lowercase())
                    .collect(),
                wildcard_origin,
                methods: cfg.methods.join(", "),
                wildcard_method: cfg.methods.iter().any(|m| m == "*"),
                allow_headers: cfg
                    .headers
                    .iter()
                    .filter(|h| *h != "*")
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
                header_set,
                wildcard_headers: cfg.headers.iter().any(|h| h == "*"),
                credentials: cfg.credentials,
                // 浏览器只认整数秒;写成 `500ms` 就是 0 秒,等于「别缓存预检结果」,不假装它是半秒。
                max_age: max_age.as_secs(),
            })
        } else {
            Err(errors.join("; "))
        }
    }

    /// 这个 Origin 能不能要一份跨源答话。能则给出 `Access-Control-Allow-Origin` 要写的值。
    pub(crate) fn allow_origin(&self, origin: &str) -> Option<HeaderValue> {
        if self.wildcard_origin {
            // 通配且不带凭证:所有客户端拿到同一个 `*`,缓存里存一份就够(所以也不用 Vary)。
            return (!self.credentials).then(|| HeaderValue::from_static("*"));
        }
        if self.origins.iter().any(|o| o.eq_ignore_ascii_case(origin)) {
            HeaderValue::from_str(origin).ok()
        } else {
            None
        }
    }

    /// 预检要盖的头;`None` 是「这一份预检不予同意」(源、方法或请求头有一样不在配置里)。
    ///
    /// `requested_method` 是 `Access-Control-Request-Method`,`requested_headers` 是
    /// `Access-Control-Request-Headers` 原样那串(逗号分隔,大小写随意)。
    pub(crate) fn preflight(
        &self,
        origin: &str,
        requested_method: Option<&str>,
        requested_headers: Option<&str>,
    ) -> Option<Vec<(HeaderName, HeaderValue)>> {
        let allow_origin = self.allow_origin(origin)?;
        let method = requested_method?;
        if !self.wildcard_method
            && !self
                .methods
                .split(", ")
                .any(|m| m.eq_ignore_ascii_case(method))
        {
            return None;
        }
        // 报了名的头要逐个查;通配时把报的原样回给它。
        let mut echo_headers = String::new();
        if let Some(raw) = requested_headers {
            for name in raw.split(',') {
                let name = name.trim();
                if name.is_empty() {
                    continue;
                }
                if !self.wildcard_headers
                    && !self
                        .header_set
                        .iter()
                        .any(|h| h == &name.to_ascii_lowercase())
                {
                    return None;
                }
                if !echo_headers.is_empty() {
                    echo_headers.push_str(", ");
                }
                echo_headers.push_str(name);
            }
        }
        let mut out = vec![
            (
                HeaderName::from_static("access-control-allow-methods"),
                if self.wildcard_method {
                    HeaderValue::from_str(method).ok()?
                } else {
                    HeaderValue::from_str(&self.methods).ok()?
                },
            ),
            (
                HeaderName::from_static("access-control-max-age"),
                HeaderValue::from_str(&self.max_age.to_string()).ok()?,
            ),
        ];
        // 没报名字时回配置里那一整串,浏览器只查它要的那几个在不在里面;两边都空就干脆不发这一格
        // (`Access-Control-Allow-Headers:` 空值是一行没用的字段)。
        let value = if echo_headers.is_empty() {
            self.allow_headers.clone()
        } else {
            echo_headers
        };
        if !value.is_empty() {
            out.push((
                HeaderName::from_static("access-control-allow-headers"),
                HeaderValue::from_str(&value).ok()?,
            ));
        }
        out.insert(
            0,
            (
                HeaderName::from_static("access-control-allow-origin"),
                allow_origin,
            ),
        );
        if self.credentials {
            out.push((
                HeaderName::from_static("access-control-allow-credentials"),
                HeaderValue::from_static("true"),
            ));
        }
        Some(out)
    }

    /// 实际请求(非预检)要盖的头。Origin 不在表里就是 `None`:不盖,让浏览器自己去拒。
    pub(crate) fn actual(&self, origin: &str) -> Option<Vec<(HeaderName, HeaderValue)>> {
        let allow_origin = self.allow_origin(origin)?;
        let mut out = vec![(
            HeaderName::from_static("access-control-allow-origin"),
            allow_origin,
        )];
        if self.credentials {
            out.push((
                HeaderName::from_static("access-control-allow-credentials"),
                HeaderValue::from_static("true"),
            ));
        }
        Some(out)
    }

    /// 答话里的 `Allow-Origin` 是否随请求的 Origin 变。变就得 `Vary: Origin`,缓存键也得带上它。
    pub(crate) fn echoes_origin(&self) -> bool {
        !self.wildcard_origin
    }

    /// 预检还随 `Access-Control-Request-Headers` 变(通配头时回的是报上来的那串)。
    pub(crate) fn varies_request_headers(&self) -> bool {
        self.wildcard_headers
    }
}

/// 预检的形状:OPTIONS,带着 Origin 与 `Access-Control-Request-Method`。少了后两者就不是预检,
/// 而是一个真的想问 OPTIONS 的请求 —— 那种请求该回源,由后端自己答。
pub(crate) fn is_preflight(method: &Method, headers: &http::HeaderMap) -> bool {
    method == Method::OPTIONS
        && headers.contains_key("origin")
        && headers.contains_key("access-control-request-method")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cors(yaml: &str) -> Result<Cors, String> {
        let cfg: CorsConfig = serde_yaml_ng::from_str(yaml).expect("配置能读");
        Cors::compile("location `/x` `cors`", &cfg)
    }

    #[test]
    fn a_listed_origin_is_echoed_and_a_star_is_not_when_credentials_are_on() {
        let c = cors("origins: [https://a.test]\nmethods: [GET, POST]\ncredentials: true\n")
            .expect("能编译");
        // 带凭证时必须回具体源,而且回的是客户端写来的那个值。
        assert_eq!(
            c.allow_origin("https://a.test").unwrap(),
            HeaderValue::from_static("https://a.test")
        );
        assert!(
            c.allow_origin("https://b.test").is_none(),
            "没在表里的源不给头"
        );
        assert!(c.echoes_origin(), "回具体源就得 Vary: Origin");
        // 通配 + 凭证是死配置,编译期就拦。
        let dead = cors("origins: [\"*\"]\nmethods: [GET]\ncredentials: true\n");
        let why = dead.as_ref().expect_err("`*` 加凭证是死配置,要拦");
        assert!(
            why.contains("credentials: true") && why.contains("origins"),
            "要同时点名两个键: {why}"
        );
    }

    #[test]
    fn a_star_origin_without_credentials_answers_star_to_everyone() {
        let c = cors("origins: [\"*\"]\nmethods: [\"*\"]\nheaders: [\"*\"]\n").expect("能编译");
        assert_eq!(c.allow_origin("https://anywhere.test").unwrap(), "*");
        assert!(!c.echoes_origin(), "`*` 对谁都一样,不该 Vary");
        // 通配方法:报什么回什么,而不是把 `*` 写进答话(浏览器不认 `*` 当方法名)。
        let h = c
            .preflight("https://anywhere.test", Some("DELETE"), None)
            .unwrap();
        assert!(
            h.iter()
                .any(|(n, v)| n.as_str() == "access-control-allow-methods" && v == "DELETE"),
            "{h:?}"
        );
    }

    #[test]
    fn a_preflight_for_an_unlisted_method_or_header_is_not_agreed() {
        let c = cors("origins: [https://a.test]\nmethods: [GET]\nheaders: [X-Token]\n").unwrap();
        assert!(
            c.preflight("https://a.test", Some("POST"), None).is_none(),
            "配置里只有 GET,报 POST 的预检不能同意"
        );
        assert!(
            c.preflight("https://a.test", Some("GET"), Some("X-Evil"))
                .is_none(),
            "没报过的头不能同意"
        );
        let ok = c
            .preflight("https://a.test", Some("GET"), Some("x-token"))
            .expect("大小写不该影响判定");
        assert!(
            ok.iter()
                .any(|(n, v)| n.as_str() == "access-control-allow-headers" && v == "x-token"),
            "报什么名字就回什么名字: {ok:?}"
        );
    }

    #[test]
    fn max_age_defaults_and_headers_are_listed_when_nothing_is_requested() {
        let c = cors("origins: [https://a.test]\nmethods: [GET]\nheaders: [X-A, X-B]\n").unwrap();
        let h = c.preflight("https://a.test", Some("GET"), None).unwrap();
        let find = |want: &str| {
            h.iter()
                .find(|(n, _)| n.as_str() == want)
                .map(|(_, v)| v.to_str().unwrap().to_string())
        };
        assert_eq!(find("access-control-max-age").as_deref(), Some("600"));
        assert_eq!(
            find("access-control-allow-headers").as_deref(),
            Some("X-A, X-B"),
            "没报头名时回配置里那一整串"
        );
    }

    #[test]
    fn an_origin_with_a_path_or_a_star_mixed_in_is_refused_at_startup() {
        // 浏览器发来的 Origin 永远不带尾斜杠,写了带斜杠的那条永远匹配不上。
        let e = cors("origins: [https://a.test/]\nmethods: [GET]\n").expect_err("带路径的源要被拦");
        assert!(e.contains("不能带路径"), "{e}");
        let e = cors("origins: [\"*\", https://a.test]\nmethods: [GET]\n")
            .expect_err("`*` 与具体源混写要被拦");
        assert!(e.contains("已经把所有源包括进去"), "{e}");
        let e = cors("origins: [a.test]\nmethods: [GET]\n").expect_err("没有 scheme 的源要被拦");
        assert!(e.contains("scheme://host"), "{e}");
    }

    #[test]
    fn a_method_wildcard_mixed_with_a_list_and_an_empty_header_list_are_caught() {
        let e = cors("origins: [https://a.test]\nmethods: [\"*\", GET]\n")
            .expect_err("`*` 与具体方法混写要被拦");
        assert!(e.contains("通配已经把什么都包括"), "{e}");
        // 没配 `headers` 的预检不该发一行空的 `Access-Control-Allow-Headers:`。
        let c = cors("origins: [https://a.test]\nmethods: [GET]\n").unwrap();
        let h = c.preflight("https://a.test", Some("GET"), None).unwrap();
        assert!(
            !h.iter()
                .any(|(n, _)| n.as_str() == "access-control-allow-headers"),
            "空表就不发这一格: {h:?}"
        );
    }

    #[test]
    fn a_preflight_is_three_things_at_once() {
        let mut h = http::HeaderMap::new();
        assert!(
            !is_preflight(&Method::OPTIONS, &h),
            "光有 OPTIONS 是后端自己的事"
        );
        h.insert("origin", HeaderValue::from_static("https://a.test"));
        assert!(
            !is_preflight(&Method::OPTIONS, &h),
            "没有报名字的 OPTIONS 不是预检"
        );
        h.insert(
            "access-control-request-method",
            HeaderValue::from_static("POST"),
        );
        assert!(is_preflight(&Method::OPTIONS, &h));
        h.remove("access-control-request-method");
        assert!(
            !is_preflight(&Method::POST, &h),
            "带 Origin 的 GET 是实际请求"
        );
    }
}
