//! `auth_request`:每个请求先问一次外部服务,它点头才放行。
//!
//! 功能口径、和 nginx `auth_request` / Traefik `forwardAuth` 的差别写在
//! [docs/04-features.md](../docs/04-features.md)。这个模块只放三样东西:`auth_request:` 的字段、
//! 那个 URL 的严格解析、以及一次子请求的收发。
//!
//! 三条不可商量的口径,改代码之前先读这三条:
//!
//! - **连不上就拒。** 这道闸的全部作用是让「没过鉴权」成为拿不到后端答案的唯一原因;超时或连不上
//!   时放行,等于把鉴权服务挂掉变成一次全站开放。所以 [`Verdict::Unreachable`] 只能是拒绝。
//! - **不发请求体。** 子请求是 `GET`,客户端的体一个字节都不转。转发体要先把整个体收下来(或者
//!   把流拆开喂两处),而这个闸门前面就是流式回源与 `max_body_size`,为了一个鉴权端点把这两条拆掉
//!   不划算。鉴权服务要看的是「这条请求能不能进」,方法、路径、头已经够它判断。
//! - **`X-Forwarded-Method` / `-Uri` / `-Proto` / `-Host` 一律改写。** 客户端送来的同名头先丢掉再
//!   写我们的:鉴权服务做的是「这条请求能不能进」的判断,让客户端自己声明它是什么方法、要去哪个路径,
//!   这道门就白装了。和 `X-SSL-Client-DN` 同一个规矩。

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http::header::{HOST, HeaderName, HeaderValue};
use http::{Method, Version};
use serde::Deserialize;

use pingora::connectors::http::Connector;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::upstreams::peer::HttpPeer;

/// 一次子请求里每一段(连接、写请求、读响应)的上限。默认值取 1 秒而不是更长:这道门站在所有
/// 后端前面,它慢,整站就跟着慢;真要慢的鉴权服务(背后是 LDAP)由 `timeout:` 写明。
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1);

/// 留在连接池里等多久再丢。鉴权服务通常是本地或同机房的常驻进程,30 秒足够把一批请求复用到一条
/// 连接上,又不至于让一条对端已经打算关的连接留在池子里。
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 鉴权服务的响应体最多收这么多。超过就停止读取(并且不把这条连接放回池子),转出去的是前 64 KiB。
/// 没有这个上限的话,一个跑飞的鉴权服务能让每个请求都替它缓冲一整条流。
const MAX_BODY_BYTES: usize = 64 * 1024;

/// 转给鉴权服务时丢掉的客户端请求头。
///
/// 前八个是逐跳头与连接层头:它们描述的是「客户端到 orbweb 这一段」,原样转出去要么让鉴权服务
/// 按一个不存在的体等下去(`Content-Length` 而没有体),要么把不该跨这一跳的开关带过去(`Upgrade`、
/// `TE`)。`Expect` 单独说:客户端发 `Expect: 100-continue` 时,我们不会替鉴权服务回 `100`,
/// 转过去就是干等。`Host` 换成鉴权服务自己的。
///
/// 其余一律转发 —— 鉴权服务读什么头不是这里能穷举的(`Cookie`、`Authorization`、自定义的
/// `X-Api-Key`……),白名单会让一半真实部署配不起来。要收窄就把它放到自己的鉴权服务里去。
const DROPPED_REQUEST_HEADERS: [&str; 10] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "expect",
    "content-length",
    "host",
];

/// 非 2xx 透传给客户端时丢掉的鉴权服务响应头。
///
/// `Content-Length` 与 `Transfer-Encoding` 由我们自己按实际转出去的字节重写;`Server` 与 `Date`
/// 是 orbweb 的答案就该由 orbweb 盖章(见 [`crate::proxy`] 的 `stamp_server_header`)。其余都留着:
/// `Location`(302 去登录页是这类服务的正经答法)、`WWW-Authenticate`、`Set-Cookie` 都是要客户端
/// 看得见的。
const DROPPED_RESPONSE_HEADERS: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "server",
    "date",
];

/// `auth_request:` 的两种写法:一个 URL,或者带 `url:` 的一小段。
///
/// 简写存在的理由和 nginx 一样:九成的部署只需要一个地址,而多写一层 `url:` 会让配置里每个闸门
/// 都长得比它做的事复杂。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum AuthRequestConfig {
    Url(String),
    Spec(AuthRequestSpec),
}

impl AuthRequestConfig {
    /// 配置里写下的那个绝对 URL。
    pub fn url(&self) -> &str {
        match self {
            AuthRequestConfig::Url(url) => url,
            AuthRequestConfig::Spec(spec) => &spec.url,
        }
    }

    /// `timeout:`,没写就是 [`DEFAULT_TIMEOUT`]。
    pub fn timeout(&self) -> Option<Duration> {
        match self {
            AuthRequestConfig::Url(_) => None,
            AuthRequestConfig::Spec(spec) => spec.timeout,
        }
    }

    /// `pass_headers:`:鉴权服务回的这些头要变成后端收到的请求头。
    pub fn pass_headers(&self) -> &[String] {
        match self {
            AuthRequestConfig::Url(_) => &[],
            AuthRequestConfig::Spec(spec) => &spec.pass_headers,
        }
    }

    /// `ca_file:`(仅 https)。
    pub fn ca_file(&self) -> Option<&PathBuf> {
        match self {
            AuthRequestConfig::Url(_) => None,
            AuthRequestConfig::Spec(spec) => spec.ca_file.as_ref(),
        }
    }

    pub(crate) fn ca_file_mut(&mut self) -> Option<&mut PathBuf> {
        match self {
            AuthRequestConfig::Url(_) => None,
            AuthRequestConfig::Spec(spec) => spec.ca_file.as_mut(),
        }
    }

    /// `ca_file` 读进来的内容,由 `Config::load` 填,文件里写不出来。
    pub(crate) fn set_ca_pem(&mut self, pem: Arc<str>) {
        if let AuthRequestConfig::Spec(spec) = self {
            spec.ca_pem = Some(pem);
        }
    }

    pub(crate) fn ca_pem(&self) -> Option<&str> {
        match self {
            AuthRequestConfig::Url(_) => None,
            AuthRequestConfig::Spec(spec) => spec.ca_pem.as_deref(),
        }
    }
}

/// `auth_request:` 的展开写法。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthRequestSpec {
    /// 绝对 URL:`http(s)://host[:port]/path[?query]`。
    pub url: String,
    /// 等鉴权服务回应的时间上限,连接、写、读各一段。
    #[serde(default, with = "humantime_serde")]
    pub timeout: Option<Duration>,
    #[serde(default)]
    pub pass_headers: Vec<String>,
    /// 只信这个文件里的根,用于私有 CA 上的鉴权服务。要求 `url` 是 `https`。
    pub ca_file: Option<PathBuf>,
    #[serde(skip)]
    ca_pem: Option<Arc<str>>,
}

/// 编译好的一个 location 的鉴权闸门。
#[derive(Debug)]
pub(crate) struct Gate {
    /// origin-form 的路径,含配置里写的 query;每次子请求原样用。
    path: Box<str>,
    tls: bool,
    /// 交给解析器的形式:IPv4/IPv6 字面量不带方括号,域名已转小写。
    host: Box<str>,
    port: u16,
    /// `Host:` 头的值:域名原样,IPv6 带方括号,端口非默认时附上。
    authority: Box<str>,
    /// TLS 的 SNI 与证书校验名;只有 `tls` 时用。
    sni: String,
    timeout: Duration,
    /// 鉴权服务的响应头里,哪些要变成后端的请求头。
    pass: Box<[HeaderName]>,
    ca: Option<Arc<Box<[openssl::x509::X509]>>>,
}

impl Gate {
    /// 这个闸门会往请求上加的头名(客户端送来的同名一律先删)。
    pub(crate) fn pass_names(&self) -> &[HeaderName] {
        &self.pass
    }

    /// 按状态码分派,并把要留下的头挑出来。
    ///
    /// 这一步在**读体之前**做完:它借的是握手的响应头,而读体要可变地借同一个 session,两件事不能
    /// 同时成立。挑出来的头已经是owned 的,所以体读完之后不需要再回头看响应头。
    fn classify(&self, status: u16, headers: &ResponseHeader) -> Answer {
        if !(200..300).contains(&status) {
            let mut out = Vec::new();
            for (name, value) in headers.headers.iter() {
                if DROPPED_RESPONSE_HEADERS.contains(&name.as_str()) {
                    continue;
                }
                out.push((name.clone(), value.clone()));
            }
            return Answer::Deny(out);
        }
        let mut pass = Vec::new();
        for name in self.pass.iter() {
            for value in headers.headers.get_all(name) {
                pass.push((name.clone(), value.clone()));
            }
        }
        Answer::Allow(pass)
    }
}

/// 头块读完就知道的结局,只差一个体。
enum Answer {
    /// 非 2xx:这些头要原样回到客户端。
    Deny(Vec<(HeaderName, HeaderValue)>),
    /// 2xx:这些头要变成后端的请求头(白名单为空时一个也没有)。
    Allow(Vec<(HeaderName, HeaderValue)>),
}

/// 一次子请求的三种结局。
pub(crate) enum Verdict {
    /// 2xx。`pass` 是白名单挑出来的响应头,要挂到后端的请求上去。
    Allow {
        pass: Vec<(HeaderName, HeaderValue)>,
    },
    /// 非 2xx:状态、头、体原样给客户端 —— 鉴权服务说「不能进」的时候,它的话就是本站的答话。
    Deny {
        status: u16,
        headers: Vec<(HeaderName, HeaderValue)>,
        body: Bytes,
    },
    /// 连不上、超时、或者读到一半断了。原因进错误日志,客户端只看到一个 502。
    Unreachable(String),
}

/// 编译 `auth_request:`:URL、头名、CA 文件,一次做完。
///
/// `Config::check` 与 `router` 都调它 —— 前者要报错,后者要那个 `Gate`。解析两遍的成本是启动时
/// 每个 location 一次字符串切分,换来的是「校验过的东西和跑起来的东西不可能是两套规则」。
pub(crate) fn compile(at: &str, cfg: &AuthRequestConfig) -> Result<Gate, String> {
    let target = parse_url(at, cfg.url())?;
    if cfg.ca_file().is_some() && !target.tls {
        return Err(format!(
            "{at}: `ca_file` has nothing to verify on a plaintext URL; `{}` is one",
            cfg.url()
        ));
    }
    let timeout = cfg.timeout().unwrap_or(DEFAULT_TIMEOUT);
    if timeout.is_zero() {
        return Err(format!("{at}: `timeout` must be greater than zero"));
    }
    let mut pass = Vec::with_capacity(cfg.pass_headers().len());
    for name in cfg.pass_headers() {
        pass.push(HeaderName::try_from(name.as_str()).map_err(|_| {
            format!("{at}: `pass_headers` has a name that is not a valid header name: `{name}`")
        })?);
    }
    let ca = match (cfg.ca_file(), cfg.ca_pem()) {
        (Some(path), Some(pem)) => Some(Arc::new(load_ca(path, pem)?)),
        (Some(path), None) => {
            return Err(format!("{at}: `ca_file` ({}) was not read", path.display()));
        }
        (None, _) => None,
    };
    Ok(Gate {
        path: target.path,
        tls: target.tls,
        host: target.host,
        port: target.port,
        authority: target.authority,
        sni: target.sni,
        timeout,
        pass: pass.into_boxed_slice(),
        ca,
    })
}

/// 编译出来的目标地址与路径。
struct Target {
    path: Box<str>,
    tls: bool,
    host: Box<str>,
    port: u16,
    authority: Box<str>,
    sni: String,
}

/// 严格解析 `auth_request` 的 URL。
///
/// 只收 `http(s)://host[:port]/path[?query]`:不要 userinfo(在 HTTP 里那是凭据,让它「看起来能用
/// 但把凭据发到别处」比报错严重得多)、不要 fragment、路径必须以 `/` 开头(空路径补成 `/`)。
///
/// query 是允许的,而且**只有**这一段 query:那是鉴权服务自己的参数,客户端的 query 走
/// `X-Forwarded-Uri`,不会被拼到这里来 —— 会拼进来的话,配置里的 `?mode=strict` 和客户端送来的
/// `&` 就能合出一个配置里不存在的端点。
fn parse_url(at: &str, raw: &str) -> Result<Target, String> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(|| {
        format!("{at}: `{raw}` is not an absolute URL: write it as `https://host[:port]/path`")
    })?;
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        other => {
            return Err(format!(
                "{at}: scheme `{other}` is not supported; only `http` and `https`"
            ));
        }
    };
    // 第一个 `/`、`?`、`#` 之前是 authority。
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..cut];
    let tail = &rest[cut..];
    if authority.is_empty() {
        return Err(format!("{at}: `{raw}` has no host"));
    }
    if authority.contains('@') {
        return Err(format!("{at}: `{raw}` carries credentials in the URL"));
    }
    if tail.contains('#') {
        return Err(format!("{at}: `{raw}` must not carry a fragment"));
    }
    if tail.is_empty() {
        return Err(format!("{at}: `{raw}` has no path; write `/` at least"));
    }
    if !tail.starts_with('/') {
        return Err(format!(
            "{at}: `{raw}` has a path that does not start with `/`"
        ));
    }
    if tail.chars().any(|c| c.is_control() || c == ' ') {
        return Err(format!(
            "{at}: `{raw}` has a space or a control character in its path"
        ));
    }
    let (host, port, authority_text, sni) = split_authority(at, raw, authority, tls)?;
    Ok(Target {
        path: tail.into(),
        tls,
        host,
        port,
        authority: authority_text,
        sni,
    })
}

/// authority → (解析用的主机, 端口, `Host:` 头的值, SNI)。
///
/// IP 字面量在 `http` 下是正经写法(`http://127.0.0.1:9000/verify` 是最常见的一种部署),在
/// `https` 下拒绝:证书要按名字校验,而地址没有可校验的名字。
fn split_authority(
    at: &str,
    raw: &str,
    authority: &str,
    tls: bool,
) -> Result<(Box<str>, u16, Box<str>, String), String> {
    let default_port: u16 = if tls { 443 } else { 80 };
    // `[v6]` 与 `[v6]:port`。方括号只属于 URL 与 `Host:` 头的写法,解析地址时要拿掉。
    if let Some(rest) = authority.strip_prefix('[') {
        let (inner, port) = match rest.split_once(']') {
            Some((inner, "")) => (inner, None),
            Some((inner, after)) => match after.strip_prefix(':') {
                Some(p) => (inner, Some(p)),
                None => return Err(format!("{at}: `{raw}` has a malformed IPv6 authority")),
            },
            None => return Err(format!("{at}: `{raw}` has an IPv6 address without `]`")),
        };
        let ip = inner
            .parse::<IpAddr>()
            .map_err(|_| format!("{at}: `{raw}` is not a valid IPv6 address"))?;
        let port = match port {
            Some(p) => p
                .parse::<u16>()
                .map_err(|_| format!("{at}: `{raw}` has an invalid port `{p}`"))?,
            None => default_port,
        };
        if port == 0 {
            return Err(format!("{at}: `{raw}` has port 0"));
        }
        if tls {
            return Err(format!(
                "{at}: `{raw}` names the auth service by address over https; use a domain name, \
                 because its certificate is verified against a name"
            ));
        }
        let authority_text = if port == default_port {
            format!("[{ip}]")
        } else {
            format!("[{ip}]:{port}")
        };
        return Ok((
            ip.to_string().into(),
            port,
            authority_text.into(),
            String::new(),
        ));
    }
    let (host_text, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() => {
            let port = p
                .parse::<u16>()
                .map_err(|_| format!("{at}: `{raw}` has an invalid port `{p}`"))?;
            (h, port)
        }
        Some(_) => return Err(format!("{at}: `{raw}` has a port but no host")),
        None => (authority, default_port),
    };
    if port == 0 {
        return Err(format!("{at}: `{raw}` has port 0"));
    }
    if let Ok(ip) = host_text.parse::<IpAddr>() {
        if tls {
            return Err(format!(
                "{at}: `{raw}` names the auth service by address over https; use a domain name, \
                 because its certificate is verified against a name"
            ));
        }
        let authority_text = if port == default_port {
            ip.to_string()
        } else {
            format!("{ip}:{port}")
        };
        return Ok((
            ip.to_string().into(),
            port,
            authority_text.into(),
            String::new(),
        ));
    }
    let host = crate::dns::normalize_host(host_text)?;
    let authority_text = if port == default_port {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    Ok((host.clone().into(), port, authority_text.into(), host))
}

/// 把 `ca_file` 的内容读成一份根列表。
///
/// 顺手建一次 `X509Store`:pingora 拿这份列表建 store 的时候是 `unwrap()` 的,重复证书一类的错误
/// 在这里报出来,比在活着的握手里 panic 好(`src/pool.rs` 的 `UpstreamOptions::new` 同一做法)。
fn load_ca(path: &std::path::Path, pem: &str) -> Result<Box<[openssl::x509::X509]>, String> {
    let certs = openssl::x509::X509::stack_from_pem(pem.as_bytes())
        .map_err(|e| format!("{}: invalid CA bundle: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!(
            "{}: CA bundle contains no certificates",
            path.display()
        ));
    }
    let mut store = openssl::x509::store::X509StoreBuilder::new()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    for cert in &certs {
        store
            .add_cert(cert.clone())
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(certs.into_boxed_slice())
}

/// 问一次:这个请求能不能进。
///
/// `request` 是客户端的原请求,`client_ip` 是判定的那个地址(`real_ip_from` 之后),`over_tls` 是
/// 这条连接是不是 TLS —— 它们决定 `X-Forwarded-*` 的四格。
pub(crate) async fn authorize(
    gate: &Gate,
    client: &Connector,
    request: &RequestHeader,
    client_ip: Option<IpAddr>,
    over_tls: bool,
) -> Verdict {
    // 先拼请求再连人:拼不出来就连一条连接都不必拿,更不必在还握着一条池里的连接时决定怎么收尾。
    let head = match build_request(gate, request, client_ip, over_tls) {
        Ok(head) => head,
        Err(reason) => return Verdict::Unreachable(reason),
    };
    let peer = match gate.peer().await {
        Ok(peer) => peer,
        Err(reason) => return Verdict::Unreachable(reason),
    };
    let (mut session, _reused) = match client.get_http_session(&peer).await {
        Ok(pair) => pair,
        Err(e) => {
            return Verdict::Unreachable(format!("connect to {} failed: {e}", gate.authority));
        }
    };
    // 读与写的钟要在这里上,不是写在 peer 上:`HttpSession::new` 把这两个字段置 `None`(= 没有钟,
    // 对端不答就永远等),pingora 自己也是这么办的(`vendor/pingora-proxy/src/proxy_h1.rs:43-44`)。
    // peer 上留着的只有连接钟 —— 那一段是连接器执行的,它看得见。
    session.set_read_timeout(Some(gate.timeout));
    session.set_write_timeout(Some(gate.timeout));
    let sent = async {
        session.write_request_header(Box::new(head)).await?;
        session.finish_request_body().await
    }
    .await;
    if let Err(e) = sent {
        session.shutdown().await;
        return Verdict::Unreachable(format!("writing to {} failed: {e}", gate.authority));
    }
    // 1xx 不是答话,是过程通知(RFC 9110 §15.2:它由头块结束,不带体),而 h1 客户端每调一次读一个
    // 头块,所以要自己转到一个真答话为止。八次是上限:一个只会发 `100` 的鉴权服务不该把这道门变成
    // 死循环,转够还拿不到答话就按拿不到办 —— 也就是拒。
    let mut reads = 0;
    let (status, answer) = loop {
        reads += 1;
        if let Err(e) = session.read_response_header().await {
            session.shutdown().await;
            return Verdict::Unreachable(format!("no response from {}: {e}", gate.authority));
        }
        let Some(response) = session.response_header() else {
            session.shutdown().await;
            return Verdict::Unreachable(format!("{} sent no response head", gate.authority));
        };
        let status = response.status.as_u16();
        if !(100..200).contains(&status) {
            break (status, gate.classify(status, response));
        }
        if reads >= 8 {
            session.shutdown().await;
            return Verdict::Unreachable(format!(
                "{} sent only informational responses",
                gate.authority
            ));
        }
    };
    // 体要先收完才能判断这条连接还能不能接着用,而收的时候就得知道是不是超了上限:超了就停止,
    // 剩下的字节留在连接上,这条连接不能回池子。
    let mut body = BytesMut::new();
    let mut overflowed = false;
    loop {
        match session.read_response_body().await {
            Ok(None) => break,
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_BODY_BYTES {
                    let room = MAX_BODY_BYTES - body.len();
                    body.extend_from_slice(&chunk[..room]);
                    overflowed = true;
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Err(e) => {
                session.shutdown().await;
                return Verdict::Unreachable(format!(
                    "reading {}'s body failed: {e}",
                    gate.authority
                ));
            }
        }
    }
    let body = body.freeze();
    let verdict = match answer {
        Answer::Deny(headers) => Verdict::Deny {
            status,
            headers,
            body,
        },
        Answer::Allow(pass) => Verdict::Allow { pass },
    };
    if overflowed {
        log::warn!(
            "auth_request {}: the response body is over {} bytes; only the first {} were forwarded",
            gate.authority,
            MAX_BODY_BYTES,
            MAX_BODY_BYTES
        );
        session.shutdown().await;
    } else if session.response_done() {
        client
            .release_http_session(session, &peer, Some(IDLE_TIMEOUT))
            .await;
    } else {
        session.shutdown().await;
    }
    verdict
}

impl Gate {
    /// 这一次子请求要连谁。
    ///
    /// 地址在这里解析,不在配置里:预检不能依赖外网(`src/dns.rs` 同口径),而交给连接层的永远是
    /// 数字地址 —— `HttpPeer::new` 里是 `to_socket_addrs().unwrap()`,一次解析既是在 async worker
    /// 上做阻塞 getaddrinfo,又是解析失败直接 panic。`tokio::net::lookup_host` 把 getaddrinfo 挪到
    /// tokio 的阻塞池里,这是这条路上唯一不阻塞 worker 的写法。
    ///
    /// 每次新建连接都解析一次,不做缓存:池子里的连接命中时根本走不到这里,而缓存 DNS 就要替自己
    /// 决定 TTL —— 鉴权服务换地址时,宁可慢这一跳,也不要 orbweb 记着一个旧地址。
    async fn peer(&self) -> Result<HttpPeer, String> {
        let addr = match self.host.parse::<IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, self.port),
            Err(_) => tokio::net::lookup_host((self.host.as_ref(), self.port))
                .await
                .map_err(|e| format!("resolving `{}` failed: {e}", self.host))?
                .next()
                .ok_or_else(|| format!("`{}` resolves to no address", self.host))?,
        };
        let mut peer = HttpPeer::new(addr, self.tls, self.sni.clone());
        peer.options.connection_timeout = Some(self.timeout);
        if let Some(ca) = &self.ca {
            peer.options.ca = Some(Arc::clone(ca));
        }
        Ok(peer)
    }
}

/// 拼那一次子请求的请求头。
fn build_request(
    gate: &Gate,
    request: &RequestHeader,
    client_ip: Option<IpAddr>,
    over_tls: bool,
) -> Result<RequestHeader, String> {
    // `size_hint` 决定这张头表的容量上限(`pingora-http` 拿它算 upper bound,不是随便给的提示),
    // 所以要按「原样搬过来的 + 自己要加的那几格」留够:留少了 `append_header` 会在中途开始报错,
    // 而一道鉴权闸门最不该做的事,就是让鉴权服务看着一份被悄悄削掉几行的请求做决定。
    let mut head = RequestHeader::build(
        Method::GET,
        gate.path.as_bytes(),
        Some(request.headers.len() + 6),
    )
    .map_err(|e| {
        format!(
            "`{}` is not a path the auth service can be asked about: {e}",
            gate.path
        )
    })?;
    // 子请求永远是 h1:客户端怎么来的与鉴权服务怎么被问是两件事,而 `HttpPeer` 的 ALPN 默认就是
    // `ALPN::H1`。不写这一句的话,h2 客户端的原请求会把 `HTTP/2.0` 带进这条 h1 的请求行。
    head.set_version(Version::HTTP_11);
    for (name, value) in request.headers.iter() {
        if DROPPED_REQUEST_HEADERS.contains(&name.as_str()) {
            continue;
        }
        if let Err(e) = head.append_header(name.clone(), value.clone()) {
            return Err(format!(
                "the client's `{name}` cannot be carried to the auth service: {e}"
            ));
        }
    }
    head.insert_header(HOST, &*gate.authority).ok();
    // 这四格是鉴权服务判断的依据,所以是改写而不是补齐:客户端自己送的一律先丢掉。
    head.insert_header(
        "X-Forwarded-Proto",
        HeaderValue::from_static(if over_tls { "https" } else { "http" }),
    )
    .ok();
    let host = request.headers.get(HOST).cloned().or_else(|| {
        request
            .uri
            .authority()
            .and_then(|a| HeaderValue::try_from(a.as_str()).ok())
    });
    if let Some(host) = host {
        head.insert_header("X-Forwarded-Host", host).ok();
    }
    head.insert_header("X-Forwarded-Method", request.method.as_str())
        .ok();
    let target = match request.uri.path_and_query() {
        Some(pq) => pq.as_str().to_string(),
        None => request.uri.path().to_string(),
    };
    head.insert_header("X-Forwarded-Uri", target).ok();
    if let Some(ip) = client_ip {
        crate::proxy::append_xff(&mut head, ip);
    }
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate(url: &str) -> Gate {
        compile("test", &AuthRequestConfig::Url(url.into())).expect("compiles")
    }

    fn error(url: &str) -> String {
        compile("test", &AuthRequestConfig::Url(url.into())).expect_err("must not compile")
    }

    /// `http://127.0.0.1:9000/verify` 是最常见的一种部署:同机或同网络的 sidecar。地址写法在
    /// 明文下必须能用,否则这条部署只能靠编一个假域名过配置。
    #[test]
    fn a_plaintext_target_may_be_an_address() {
        let g = gate("http://127.0.0.1:9000/verify");
        assert!(!g.tls);
        assert_eq!(&*g.host, "127.0.0.1");
        assert_eq!(g.port, 9000);
        assert_eq!(&*g.authority, "127.0.0.1:9000");
        assert_eq!(&*g.path, "/verify");
        assert!(g.sni.is_empty());
        assert_eq!(g.timeout, DEFAULT_TIMEOUT);
    }

    /// 域名 + 默认端口:`Host:` 里不附端口,SNI 与校验名都是那个域名。query 是鉴权服务自己的
    /// 参数,原样留在路径后面。
    #[test]
    fn an_https_target_carries_a_name_and_keeps_its_query() {
        let g = gate("https://Auth.Example.test/verify?mode=strict");
        assert!(g.tls);
        assert_eq!(&*g.host, "auth.example.test");
        assert_eq!(g.port, 443);
        assert_eq!(&*g.authority, "auth.example.test");
        assert_eq!(g.sni, "auth.example.test");
        assert_eq!(&*g.path, "/verify?mode=strict");
    }

    /// `[::1]` 的方括号属于 URL 与 `Host:` 的写法,交给解析器的地址里没有它。
    #[test]
    fn an_ipv6_target_keeps_its_brackets_only_where_they_belong() {
        let g = gate("http://[::1]:9000/verify");
        assert_eq!(&*g.host, "::1");
        assert_eq!(&*g.authority, "[::1]:9000");
        assert_eq!(g.port, 9000);
    }

    /// 明文默认 80、TLS 默认 443,而 `Host:` 只在非默认端口上带端口。
    #[test]
    fn the_default_port_is_the_schemes_and_the_host_header_shows_only_deviation() {
        assert_eq!(&*gate("http://auth.test/verify").authority, "auth.test");
        assert_eq!(
            &*gate("http://auth.test:8080/verify").authority,
            "auth.test:8080"
        );
        assert_eq!(gate("http://auth.test/verify").port, 80);
        assert_eq!(gate("https://auth.test/verify").port, 443);
    }

    /// 含糊的形状一律拒,每条都要说清拒在哪:这些是配置写错时唯一能看见的话。
    #[test]
    fn a_loose_url_is_refused_with_a_reason() {
        assert!(error("auth:9000/verify").contains("not an absolute URL"));
        assert!(error("grpc://auth.test/verify").contains("scheme `grpc`"));
        assert!(error("http://user:pw@auth.test/verify").contains("credentials"));
        assert!(error("http://auth.test/verify#x").contains("fragment"));
        assert!(error("http://auth.test").contains("no path"));
        assert!(error("http://auth.test:0/verify").contains("port 0"));
        assert!(error("http://auth.test:99999/verify").contains("invalid port"));
        assert!(error("http://auth.test/verify x").contains("space"));
        // 只有 authority 没有路径是写错,路径是 `/` 本身则是简写:`http://auth.test/` 与
        // `http://auth.test/verify` 只差一个端点,不该一个能过一个不能过。
        assert_eq!(&*gate("http://auth.test/").path, "/");
    }

    /// 证书是按名字校验的,所以 https 上写地址没有出路 —— 报错要指出该写什么,而不是只说不行。
    #[test]
    fn https_refuses_to_verify_an_address() {
        assert!(error("https://127.0.0.1/verify").contains("domain name"));
        assert!(error("https://[::1]/verify").contains("domain name"));
    }

    /// `timeout: 0s` 会被读成「一段都不等」,而每一段都不等的闸门是一扇焊死的门:配置写下来的人
    /// 想要的一定不是这个。
    #[test]
    fn a_zero_timeout_is_an_error_not_a_closed_door() {
        let cfg = AuthRequestConfig::Spec(AuthRequestSpec {
            url: "http://auth.test/verify".into(),
            timeout: Some(Duration::ZERO),
            pass_headers: vec![],
            ca_file: None,
            ca_pem: None,
        });
        assert!(compile("test", &cfg).unwrap_err().contains("timeout"));
    }

    /// `pass_headers` 里一个写错的名字要在配置阶段就报出来:运行期才发现的话,后端只是收不到
    /// 「这个请求是谁」,而没人会为此报警。
    #[test]
    fn a_bad_pass_header_name_is_a_configuration_error() {
        let cfg = AuthRequestConfig::Spec(AuthRequestSpec {
            url: "http://auth.test/verify".into(),
            timeout: None,
            pass_headers: vec!["X-Auth-User".into(), "Bad Header".into()],
            ca_file: None,
            ca_pem: None,
        });
        let err = compile("test", &cfg).unwrap_err();
        assert!(err.contains("pass_headers"), "{err}");
        assert!(err.contains("Bad Header"), "{err}");
    }

    /// 明文上没有证书要验,`ca_file` 写在那里等于一个不生效的键 —— 静默接受比报错更容易让人以为
    /// 自己配了点什么。
    #[test]
    fn a_ca_file_on_a_plaintext_url_is_refused() {
        let cfg = AuthRequestConfig::Spec(AuthRequestSpec {
            url: "http://auth.test/verify".into(),
            timeout: None,
            pass_headers: vec![],
            ca_file: Some(PathBuf::from("/nonexistent/ca.pem")),
            ca_pem: None,
        });
        assert!(compile("test", &cfg).unwrap_err().contains("plaintext URL"));
    }

    fn client() -> RequestHeader {
        let mut req = RequestHeader::build("POST", b"/app/api?x=1", Some(8)).unwrap();
        req.insert_header(HOST, "site.test").unwrap();
        req.append_header("cookie", "sid=1").unwrap();
        req.append_header("authorization", "Bearer t").unwrap();
        req.append_header("x-api-key", "k").unwrap();
        req.append_header("connection", "keep-alive").unwrap();
        req.append_header("content-length", "40").unwrap();
        req.append_header("expect", "100-continue").unwrap();
        // 客户端自己声明的四格:鉴权服务要是信了这些,这道门就等于没有。
        req.append_header("x-forwarded-uri", "/public/ok").unwrap();
        req.append_header("x-forwarded-method", "GET").unwrap();
        req.append_header("x-forwarded-proto", "https").unwrap();
        req.append_header("x-forwarded-host", "admin.site.test")
            .unwrap();
        req
    }

    /// 一次子请求长什么样:GET、鉴权服务自己的 `Host`、原请求的头除了逐跳那几格都在、而
    /// `X-Forwarded-*` 是改写的。
    #[test]
    fn the_subrequest_is_a_get_that_reports_the_real_request() {
        let g = gate("http://auth.test:9000/verify");
        let head = build_request(&g, &client(), None, false).unwrap();
        assert_eq!(head.method, Method::GET);
        assert_eq!(head.uri.path_and_query().unwrap().as_str(), "/verify");
        assert_eq!(head.version, Version::HTTP_11);
        assert_eq!(head.headers.get(HOST).unwrap(), "auth.test:9000");
        // 客户端的凭据要送过去:鉴权服务就是靠它们判断的。
        assert_eq!(head.headers.get("cookie").unwrap(), "sid=1");
        assert_eq!(head.headers.get("authorization").unwrap(), "Bearer t");
        assert_eq!(head.headers.get("x-api-key").unwrap(), "k");
        // 逐跳的几格不送:`Content-Length` 说有一个 40 字节的体而这里没有,`Expect` 会让人等一个
        // 没人回的 `100`。
        assert!(!head.headers.contains_key("connection"));
        assert!(!head.headers.contains_key("content-length"));
        assert!(!head.headers.contains_key("expect"));
        // 四格是改写,不是「客户端没写才补」。
        assert_eq!(head.headers.get("x-forwarded-method").unwrap(), "POST");
        assert_eq!(head.headers.get("x-forwarded-uri").unwrap(), "/app/api?x=1");
        assert_eq!(head.headers.get("x-forwarded-proto").unwrap(), "http");
        assert_eq!(head.headers.get("x-forwarded-host").unwrap(), "site.test");
    }

    /// TLS 上来的请求要让鉴权服务知道是 TLS,并且判定地址要接在 `X-Forwarded-For` 后面 —— 鉴权
    /// 服务常常按地址限流,而它看到的必须是 orbweb 认定的那个地址(`real_ip_from` 之后)。
    #[test]
    fn the_judged_address_and_the_transport_go_out_too() {
        let g = gate("http://auth.test/verify");
        let head =
            build_request(&g, &client(), Some("203.0.113.9".parse().unwrap()), true).unwrap();
        assert_eq!(head.headers.get("x-forwarded-proto").unwrap(), "https");
        assert_eq!(head.headers.get("x-forwarded-for").unwrap(), "203.0.113.9");
        // 默认 80 的域名不附端口。
        assert_eq!(head.headers.get(HOST).unwrap(), "auth.test");
    }

    /// 头表的大小上限是按 `size_hint` 算的:搬过来的头加上自己要加的那几格必须装得下,装不下要
    /// 报错,而不是悄悄少几行 —— 一道鉴权闸门最不该做的事,是让鉴权服务看着一份被削掉几行的请求
    /// 做决定。这里造一个 200 格的客户端请求。
    #[test]
    fn a_wide_client_request_loses_nothing() {
        let mut req = client();
        for i in 0..200 {
            req.append_header(format!("x-fill-{i}"), "v").unwrap();
        }
        let g = gate("http://auth.test/verify");
        let head = build_request(&g, &req, Some("203.0.113.9".parse().unwrap()), false).unwrap();
        let mut carried = 0;
        for (name, value) in req.headers.iter() {
            if DROPPED_REQUEST_HEADERS.contains(&name.as_str()) {
                continue;
            }
            // 这四格是改写的(上面那条测试钉的就是改对了),不该在这里再要求它们等于客户端送的值。
            if name.as_str().starts_with("x-forwarded-") {
                continue;
            }
            assert_eq!(head.headers.get(name), Some(value), "`{name}` was dropped");
            carried += 1;
        }
        // 这条断言让上面那个循环不是空转:200 格填充头确实走到了。
        assert!(carried >= 200, "carried {carried}");
    }
}
