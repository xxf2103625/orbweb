//! `ai_proxy`:把一个 location 变成 OpenAI 兼容端点的转发。
//!
//! 功能口径与为什么这么做在 [docs/14-ai-api-proxy.md](../docs/14-ai-api-proxy.md)。这个模块只放
//! 三样东西:`ai_proxy:` 的字段、`base_url` 的严格解析、以及由 `base_url` 编译出来的那个**内部**
//! 上游组。
//!
//! 密钥的值不在这里,也不在任何 `Config` 里 —— 结构体只存**环境变量名**。理由是现有代码里没有脱敏层:
//! 管理口的 `GET /config`、`GET /sites/{name}` 回的是文件原文(`src/admin.rs`),所以只要值不进 YAML,
//! 管理员会话里也就看不到它。

use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::config::{LbAlgorithm, PassiveConfig, ServerEntry, UpstreamConfig};

/// `ai_proxy:` 的三个字段。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiProxyConfig {
    /// 固定的绝对 HTTP(S) URL,可以带上游路径前缀。
    pub base_url: String,
    /// 发往上游的 `Authorization: Bearer <值>` 从哪个环境变量来。
    #[serde(default)]
    pub upstream_api_key_env: Option<String>,
    /// 校验客户端 `Authorization: Bearer <值>` 用哪个环境变量的值。
    #[serde(default)]
    pub client_api_key_env: Option<String>,
    /// 按哪种协议说话:缺省 `openai`,另一种是 `mcp`(MCP 的 Streamable HTTP 传输)。
    #[serde(default)]
    pub transport: AiTransport,
    /// `base_url` 解析后的结果,由 `Config::synthesize_ai_upstreams` 在造上游组的那一刻填进来。
    /// 编译 location 的时候要用它的路径前缀,而那里不该把同一段语法再解析一遍 —— 两处解析迟早会
    /// 漂开,漂移的方向恰好是「配置检查放过、请求路径拒掉」这种最难查的。
    /// 和 `UpstreamConfig::ca_pem` 一样:`#[serde(skip)]`,YAML 里写不出来。
    #[serde(skip)]
    pub endpoint: Option<AiEndpoint>,
}

impl AiProxyConfig {
    /// 两个密钥字段要么都给(替换模式),要么都不给(透传模式)。只给一个既不是替换也不是透传,
    /// 而最坏的读法是「以为自己在替换」—— 所以它在 `check` 阶段就是错误,不是告警。
    pub(crate) fn key_mode(&self) -> KeyMode {
        match (&self.upstream_api_key_env, &self.client_api_key_env) {
            (Some(_), Some(_)) => KeyMode::Replace,
            (None, None) => KeyMode::Passthrough,
            _ => KeyMode::Half,
        }
    }

    /// 这个 location 会读的环境变量名(按名字排序,诊断里顺序稳定)。
    pub(crate) fn env_vars(&self) -> Vec<&str> {
        let mut names: Vec<&str> = [&self.upstream_api_key_env, &self.client_api_key_env]
            .into_iter()
            .flatten()
            .map(|name| name.as_str())
            .collect();
        names.sort_unstable();
        names
    }
}

/// `ai_proxy.transport`:这一条转发按哪种协议说话。
///
/// 只差两件事:**网关自己落笔的答话长什么样**,以及**进门先查什么**。回源那一侧完全共用 —— 单上游、
/// `retries: 0`、证书按名校验、`AI_READ_TIMEOUT` 的长读超时、流式不缓冲。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiTransport {
    /// OpenAI 兼容:错误正文是 `{"error":{"message":…}}`,进门只查密钥。
    #[default]
    Openai,
    /// MCP:错误正文是 JSON-RPC 的 `{"jsonrpc":"2.0","error":{…}}`,进门还查 HTTP 方法与 `Accept`。
    Mcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyMode {
    /// 校验客户端密钥,并用上游密钥替换发出去的 `Authorization`。
    Replace,
    /// 客户端自带的 `Authorization` 原样交给固定上游:网关不认证,文档要写明它不限制谁能用。
    Passthrough,
    /// 只配了一个密钥字段:配置错误。
    Half,
}

/// `base_url` 解析出来的回源端点。回源主机**只**来自这里,绝不由请求决定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiEndpoint {
    pub tls: bool,
    /// 已转小写的主机名;同时用作 SNI 与上游 `Host`。
    pub host: String,
    pub port: u16,
    /// 上游路径前缀,已去掉尾部 `/`(`https://x.example/v1/` → `/v1`)。空串表示根。
    pub path_prefix: String,
}

/// 空闲多久没等到上游字节就算超时。
///
/// 为什么内部上游组要自己定这个数:推理模型可以在第一个字节之前静默一分钟以上,而上游组的默认值是
/// 30 秒(`src/config.rs` 的 `UpstreamConfig::default`)—— 那会把一次正常的长思考判成超时。
/// location 上写 `read_timeout` 仍然覆盖它(`src/proxy.rs` 的 peer 覆写)。
pub(crate) const AI_READ_TIMEOUT: Duration = Duration::from_secs(300);

/// 严格解析 `base_url`。
///
/// 只收 `http(s)://host[:port][/path]`:不要 userinfo、不要 query、不要 fragment,端口可省略
/// (443 / 80 —— 这里和后端列表不同,scheme 把默认端口定下来了)。含糊的形状一律拒绝而不是猜:
/// query 与 fragment 会被拼进回源路径的旁边,而 userinfo 在 HTTP 里是凭据,让配置「看起来能用但
/// 把密钥发到别处」比报错严重得多。
pub(crate) fn parse_base_url(raw: &str) -> Result<AiEndpoint, String> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://").ok_or_else(|| {
        format!("`{raw}` is not an absolute URL: write it as `https://host[:port][/path]`")
    })?;
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        other => {
            return Err(format!(
                "`{raw}` has scheme `{other}`; only `http` and `https` are supported"
            ));
        }
    };
    // 第一个 `/`、`?`、`#` 之前是 authority。
    let cut = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..cut];
    let tail = &rest[cut..];
    if authority.is_empty() {
        return Err(format!("`{raw}` has no host"));
    }
    if authority.contains('@') {
        return Err(format!(
            "`{raw}` carries credentials in the URL; the upstream credential comes from \
             `upstream_api_key_env`"
        ));
    }
    if tail.contains('?') || tail.contains('#') {
        return Err(format!(
            "`{raw}` must not carry a query or fragment; the client's query is passed through \
             as-is"
        ));
    }
    // `[ipv6]` 形式的字面量在这里没有出路:证书要按名字校验,而 IP 没有可校验的名字。
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !authority.starts_with('[') => {
            if h.is_empty() {
                return Err(format!("`{raw}` has a port but no host"));
            }
            let port = p
                .parse::<u16>()
                .map_err(|_| format!("`{raw}` has an invalid port `{p}`"))?;
            (h, port)
        }
        _ => (authority, if tls { 443 } else { 80 }),
    };
    if port == 0 {
        return Err(format!("`{raw}` has port 0"));
    }
    // 按地址写的上游没有可校验的证书名字(v4 与 v6 同理),而这里的证书校验是关不掉的。
    if host.starts_with('[') || host.parse::<std::net::IpAddr>().is_ok() {
        return Err(format!(
            "`{raw}` names the upstream by address; use a domain name, because the upstream \
             certificate is verified against a name"
        ));
    }
    let host = crate::dns::normalize_host(host)?;
    let mut path_prefix = tail.to_string();
    while path_prefix.ends_with('/') {
        path_prefix.pop();
    }
    if !path_prefix.is_empty() && !path_prefix.starts_with('/') {
        return Err(format!("`{raw}` has a path that does not start with `/`"));
    }
    if path_prefix
        .chars()
        .any(|c| c.is_control() || c == ' ' || c == '%')
    {
        // `%` 单独拒:前缀里带百分号编码就说明有人在配置里替客户端做了转义,而这一段是拼在
        // 客户端路径之前的,两重编码会静默改变要请求的端点。
        return Err(format!(
            "`{raw}` has a character that cannot be a literal path prefix (space, control, or `%`)"
        ));
    }
    Ok(AiEndpoint {
        tls,
        host,
        port,
        path_prefix,
    })
}

/// 内部上游组的名字。手写的 YAML 里 `#` 是注释起点,所以这个形状不会被无意写出来;真撞上了
/// `Config::validate` 会报错。
///
/// 名字由「站点名 + location 下标」决定,所以同一份配置每次得到同一个名字。换 `base_url` 的**主机**
/// 会换名(scheme 与端口不换:它们进的是 `AiEndpoint` 与上游 TLS,不换上游组),挪动 location 顺序
/// 也会换名 —— 这正好和「新增或改动 `ai_proxy` 要正常重启」一致(`Pools::prepare` 对新上游名一律
/// 拒绝,`src/pool.rs`)。
pub(crate) fn ai_upstream_name(site: &str, index: usize) -> String {
    format!("ai#{site}#{index}")
}

/// 由 `base_url` 编译出上游组。这里就是「由构造保证」的那几条落地的地方:
/// `retries: 0`(计费请求绝不自动重放)、`verify_cert: true` + `sni`(凭据只交给名字对得上的主机)、
/// 没有主动健康检查(供应商没有 `/healthz`,拿探测去打别人的 API 是在花别人的配额)。
pub(crate) fn synthesize_upstream(endpoint: &AiEndpoint) -> UpstreamConfig {
    UpstreamConfig {
        servers: vec![ServerEntry::Plain(format!(
            "{}:{}",
            endpoint.host, endpoint.port
        ))],
        // 熔断留给调用方自己开(默认关)。不默认开的理由与「没有主动健康检查」同一条:供应商回的
        // 429 是它自己在限流而不是它病了,拿它当开闸依据会把一次配额抖动变成整段拒答。
        circuit: None,
        algorithm: LbAlgorithm::default(),
        tls: endpoint.tls,
        sni: Some(endpoint.host.clone()),
        verify_cert: true,
        ca_file: None,
        ca_pem: None,
        // 回源开 HTTP/2,但这是 ALPN 的提议而不是要求:池里 `h2: true` 映射成 `ALPN::H2H1`,网关
        // 不在 ALPN 里选 h2 就照旧走 h1(明文 `base_url` 更是连 ALPN 都没有,永远是 h1)。所以
        // 「不支持 h2 就回退」不需要这里做什么,握手谈不成就是 h1。
        h2: endpoint.tls,
        connect_timeout: Some(Duration::from_secs(5)),
        read_timeout: Some(AI_READ_TIMEOUT),
        write_timeout: Some(Duration::from_secs(30)),
        retries: 0,
        // 计费的请求绝不自动重放,`retries: 0` 已经把重试关死了,所以这两格都只是「不设限」:
        // `retry_budget` 管的是「要不要换一条后端再试一次」,而这条路一次都不试;并发上限要拦的是
        // 慢后端把请求堆起来,拿它去拦一个按 token 计费的供应商,拦掉的每一条都是客户付过钱的请求。
        max_conns: 0,
        retry_budget: 0,
        health_check: None,
        passive: Some(PassiveConfig::default()),
        next_upstream: None,
    }
}

/// 编译进 `SiteTable` 的 `ai_proxy`:回源前缀 + 两把密钥的**值**。
///
/// 值只活在这里,进程内存里;`Config` 里从头到尾只有变量名,所以管理口回配置文件原文时吐不出它。
/// 这个类型故意不实现 `Debug`:哪天有人给 `Location` 加 `#[derive(Debug)]`,一行日志就能把密钥带进
/// 错误日志 —— 与其指望他记得手写,不如让编译不去自动派生。
pub(crate) struct AiLocation {
    /// `base_url` 的路径前缀,已去尾斜杠。第 4 步的去前缀映射用它。
    pub path_prefix: Box<str>,
    /// 替换模式(两个密钥字段都写了)。为真而下面两把钥匙有一把是 `None`,说明环境变量在编译时
    /// 没有值 —— 闸门一律拒,绝不退化成透传。
    pub replace: bool,
    pub client_key: Option<Arc<str>>,
    pub upstream_key: Option<Arc<str>>,
    /// 替换模式缺值时要点名的变量名。**只有名字**,诊断里永远不带货。
    pub missing_env: Box<str>,
    /// 按哪种协议落笔错误答话、进门查什么。
    pub transport: AiTransport,
}

impl AiLocation {
    /// 从配置编译。环境变量在这里读,一次,建表的时候 —— 轮换密钥因此必须重启进程,
    /// 而 `src/main.rs` 已经按 `Config::ai_key_env_missing` 拒绝过缺值的启动。
    pub(crate) fn compile(cfg: &AiProxyConfig) -> Option<Self> {
        let endpoint = cfg.endpoint.as_ref()?;
        let replace = cfg.key_mode() == KeyMode::Replace;
        let read = |name: &Option<String>| {
            name.as_ref()
                .and_then(|n| std::env::var(n).ok())
                .filter(|v| !v.trim().is_empty())
                .map(|v| Arc::from(v.as_str()) as Arc<str>)
        };
        let client_key = read(&cfg.client_api_key_env);
        let upstream_key = read(&cfg.upstream_api_key_env);
        let missing_env: Box<str> = if !replace {
            "".into()
        } else {
            cfg.env_vars()
                .into_iter()
                .filter(|n| {
                    std::env::var(n)
                        .ok()
                        .filter(|v| !v.trim().is_empty())
                        .is_none()
                })
                .collect::<Vec<_>>()
                .join(", ")
                .into()
        };
        Some(AiLocation {
            path_prefix: endpoint.path_prefix.clone().into_boxed_str(),
            replace,
            client_key,
            upstream_key,
            missing_env,
            transport: cfg.transport,
        })
    }

    /// 网关自己落笔的错误正文,按这一条 location 的传输选形状。
    ///
    /// 两种形状不能互换:MCP 客户端解析的是 JSON-RPC 的 `error`,喂它 OpenAI 那一族只会得到
    /// 「解析失败」,真正的原因(密钥不对、网关没配好)反而看不见 —— 与 AI 那边不写纯文本是同一条理由。
    pub(crate) fn error_body(&self, message: &str, openai_code: &str, rpc_code: i64) -> String {
        match self.transport {
            AiTransport::Openai => error_json(message, openai_code),
            AiTransport::Mcp => rpc_error(message, rpc_code),
        }
    }

    /// 这一条是不是 MCP 端点(决定进门要不要查方法与 `Accept`)。
    pub(crate) fn is_mcp(&self) -> bool {
        self.transport == AiTransport::Mcp
    }

    /// 这一请求能不能过闸门。`header` 是客户端的 `Authorization` 原文。
    pub(crate) fn verdict(&self, header: Option<&str>) -> AiVerdict {
        let want = match self.client_key.as_deref() {
            // 替换模式却没有值:这不是「不认证」,这是配置坏了。启动路径本已拒绝,这里是最后一道。
            None if self.replace => return AiVerdict::KeyUnavailable,
            None => return AiVerdict::Pass,
            Some(want) => want,
        };
        match bearer_token(header) {
            Some(given) if crate::admin::secret_matches(given, want) => AiVerdict::Pass,
            _ => AiVerdict::Unauthorized,
        }
    }
}

pub(crate) enum AiVerdict {
    Pass,
    /// 凭据缺失或不对。401,OpenAI 的 `error` 形状。
    Unauthorized,
    /// 替换模式但环境变量没有值。503 —— 退化成透传等于把「谁都能用」当成配置意图。
    KeyUnavailable,
}

/// 从 `Authorization` 里取 Bearer 的凭据。scheme 大小写不敏感(`bearer` 合法),其余一律不认:
/// 认成 Basic 就是把一段 base64 当密钥比,而它解出来通常是 `user:pass`。
pub(crate) fn bearer_token(header: Option<&str>) -> Option<&str> {
    let header = header?.trim();
    let (scheme, token) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty() && !token.contains(char::is_whitespace)).then_some(token)
}

/// OpenAI 客户端按这个形状读错误(`error.message`/`type`/`code`);换成纯文本,SDK 只会抛一个
/// 「期望 JSON 却拿到 text/plain」,把真正的原因(密钥不对)埋掉。
pub(crate) fn error_json(message: &str, code: &str) -> String {
    format!(
        "{{\"error\":{{\"message\":\"{message}\",\"type\":\"invalid_request_error\",\"param\":null,\"code\":\"{code}\"}}}}"
    )
}

/// JSON-RPC 2.0 的保留码:请求本身不合规范(方法不对、`Accept` 不合)。
pub(crate) const RPC_INVALID_REQUEST: i64 = -32600;
/// 服务端自定义区间(`-32000`..=`-32099`)里的两个:凭据不对、网关自己没配好。
pub(crate) const RPC_UNAUTHORIZED: i64 = -32001;
pub(crate) const RPC_UNAVAILABLE: i64 = -32002;

/// JSON-RPC 2.0 的错误正文。`id` 只能是 `null` —— 网关在闸门上落笔时还没读请求体,而规范写的正是
/// 「无法确定请求 id 时置 null」。
pub(crate) fn rpc_error(message: &str, code: i64) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{{\"code\":{code},\"message\":\"{message}\"}}}}"
    )
}

/// `Accept` 里这一种算不算能吃。`*/*` 算数(它字面意思就是都能吃),其余按子串精确比 ——
/// 要拒的是「OpenAI 客户端打到了 MCP 端点」那种明显的错配,不是质量参数的算术。
pub(crate) fn accepts(accept: &str, want: &str) -> bool {
    accept.contains("*/*") || accept.contains(want)
}

/// 环境变量名的语法。POSIX 那套:`[A-Za-z_][A-Za-z0-9_]*`。
///
/// 为什么要查:名字写错(带 `-`、带 `$`、整串写成 `${FOO}`)的结果是运行时读不到值,而替换模式
/// 读不到值必须拒绝启动 —— 一个永远不可能存在的变量名等于把这台机器永久锁死,还看不出为什么。
pub(crate) fn check_env_name(raw: &str) -> Result<(), String> {
    let mut chars = raw.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => {
            return Err(format!(
                "`{raw}` is not an environment variable name (it must start with a letter or `_` \
                 and contain only `[A-Za-z0-9_]`)"
            ));
        }
    }
    for c in chars {
        if !(c.is_ascii_alphanumeric() || c == '_') {
            return Err(format!(
                "`{raw}` is not an environment variable name (it must start with a letter or `_` \
                 and contain only `[A-Za-z0-9_]`)"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_base_url_becomes_host_port_and_path_prefix() {
        let cases = [
            (
                "https://api.openai.com/v1",
                true,
                "api.openai.com",
                443,
                "/v1",
            ),
            // 尾斜杠只算一次:`…/v1/` 与 `…/v1` 是同一个前缀。
            (
                "https://api.openai.com/v1/",
                true,
                "api.openai.com",
                443,
                "/v1",
            ),
            ("https://api.openai.com", true, "api.openai.com", 443, ""),
            (
                "https://api.openai.com:8443/v1",
                true,
                "api.openai.com",
                8443,
                "/v1",
            ),
            // 大小写不敏感的是主机名,端口与路径原样。
            (
                "HTTPS://API.OpenAI.com/V1",
                true,
                "api.openai.com",
                443,
                "/V1",
            ),
            (
                "http://127.0.0.1.nip.io:18080/v1",
                false,
                "127.0.0.1.nip.io",
                18080,
                "/v1",
            ),
        ];
        for (raw, tls, host, port, prefix) in cases {
            let got = parse_base_url(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
            assert_eq!(got.tls, tls, "{raw}");
            assert_eq!(got.host, host, "{raw}");
            assert_eq!(got.port, port, "{raw}");
            assert_eq!(got.path_prefix, prefix, "{raw}");
        }
    }

    #[test]
    fn a_base_url_that_could_send_credentials_elsewhere_is_refused() {
        for raw in [
            // 没有 scheme:回源是不是 TLS 无从推断。
            "api.openai.com/v1",
            "ftp://api.openai.com/v1",
            // userinfo 在 HTTP 里是凭据。
            "https://sk-user:key@api.openai.com/v1",
            // query / fragment 属于客户端请求,不属于配置。
            "https://api.openai.com/v1?key=sk-x",
            "https://api.openai.com/v1#frag",
            // 端口写坏。
            "https://api.openai.com:0/v1",
            "https://api.openai.com:abc/v1",
            "https://api.openai.com:/v1",
            // IP 字面量没有可校验的证书名字。
            "https://[2001:db8::1]/v1",
            "https://192.0.2.7:8443/v1",
            // 前缀里带编码或空格:这一段拼在客户端路径之前,双重编码会静默换端点。
            "https://api.openai.com/v%31",
            "https://api.openai.com/v 1",
            // 空主机。
            "https:///v1",
        ] {
            let err = parse_base_url(raw).expect_err("{raw} must be refused");
            assert!(
                err.contains(raw.trim()) || err.contains("host") || err.contains("port"),
                "`{raw}` refused with an unhelpful message: {err}"
            );
        }
    }

    #[test]
    fn the_synthesized_pool_never_retries_and_always_verifies() {
        let endpoint = parse_base_url("https://api.openai.com/v1").expect("valid");
        let up = synthesize_upstream(&endpoint);
        // 一次连接失败的重试可能是上游已经生成过一次之后的计费,所以这一条不能靠操作者记得写。
        assert_eq!(up.retries, 0);
        assert!(up.verify_cert);
        assert!(up.tls);
        assert_eq!(up.sni.as_deref(), Some("api.openai.com"));
        // 回源提议 h2,但这是 ALPN 里的一个提议:`pool.rs` 把它映射成 `ALPN::H2H1`,上游不选 h2
        // 就照旧 h1 —— 打开它不需要赌上游支持什么。
        assert!(up.h2, "https 的回源要提议 h2");
        assert_eq!(up.servers.len(), 1);
        assert_eq!(up.servers[0].addr(), "api.openai.com:443");
        // 供应商没有 /healthz;主动探测是在花别人的配额。
        assert!(up.health_check.is_none());
        // 长思考要在第一个字节之前静默一分钟以上,默认的 30 s 空闲会误判。
        assert_eq!(up.read_timeout, Some(AI_READ_TIMEOUT));
    }

    #[test]
    fn a_plain_http_endpoint_stays_plain_and_gets_port_80() {
        let endpoint = parse_base_url("http://localhost:9999/v1").expect("valid");
        let up = synthesize_upstream(&endpoint);
        assert!(!up.tls, "明文就是明文,不假装 TLS");
        assert!(!up.h2, "没有 ALPN 可谈,h2 提议也就无从谈起");
        assert_eq!(up.servers[0].addr(), "localhost:9999");
        assert_eq!(up.retries, 0, "明文也不重试:重试的代价由上游付");
    }

    #[test]
    fn key_modes_are_exactly_three() {
        let both = ai_config(Some("UP"), Some("CLIENT"));
        assert_eq!(both.key_mode(), KeyMode::Replace);
        assert_eq!(both.env_vars(), vec!["CLIENT", "UP"], "诊断里的顺序稳定");
        let none = ai_config(None, None);
        assert_eq!(none.key_mode(), KeyMode::Passthrough);
        assert!(none.env_vars().is_empty());
        assert_eq!(ai_config(Some("UP"), None).key_mode(), KeyMode::Half);
        assert_eq!(ai_config(None, Some("CLIENT")).key_mode(), KeyMode::Half);
    }

    fn ai_config(upstream: Option<&str>, client: Option<&str>) -> AiProxyConfig {
        AiProxyConfig {
            base_url: "https://x.example/v1".into(),
            upstream_api_key_env: upstream.map(str::to_string),
            client_api_key_env: client.map(str::to_string),
            transport: AiTransport::default(),
            endpoint: None,
        }
    }

    fn compiled(upstream: Option<&str>, client: Option<&str>) -> AiLocation {
        let mut cfg = ai_config(upstream, client);
        cfg.endpoint = Some(AiEndpoint {
            tls: true,
            host: "api.example.test".into(),
            port: 443,
            path_prefix: "/v1".into(),
        });
        AiLocation::compile(&cfg).expect("an endpoint is attached")
    }

    #[test]
    fn a_bearer_token_is_read_how_a_client_actually_sends_it() {
        assert_eq!(bearer_token(Some("Bearer sk-abc")), Some("sk-abc"));
        // scheme 大小写不敏感;多打一个空格也是客户端会干的事。
        assert_eq!(bearer_token(Some("bearer sk-abc")), Some("sk-abc"));
        assert_eq!(bearer_token(Some("  Bearer   sk-abc ")), Some("sk-abc"));
        // 认成 Basic 就是把一段 base64 当密钥比。
        assert_eq!(bearer_token(Some("Basic c2t8OnBhc3M=")), None);
        assert_eq!(bearer_token(Some("Bearer")), None);
        assert_eq!(bearer_token(Some("Bearer ")), None);
        assert_eq!(bearer_token(Some("Bearer sk abc")), None);
        assert_eq!(bearer_token(None), None);
    }

    #[test]
    fn a_wrong_or_missing_client_key_is_refused_and_never_degrades_to_passthrough() {
        // 环境变量在编译时没有值:替换模式必须拒到底,不能悄悄变成「谁都能用」。
        let no_env = compiled(
            Some("ORBWEB_TEST_UNSET_UP_9F3D"),
            Some("ORBWEB_TEST_UNSET_CLIENT_9F3D"),
        );
        assert!(matches!(
            no_env.verdict(Some("Bearer anything")),
            AiVerdict::KeyUnavailable
        ));
        assert!(
            no_env.missing_env.contains("ORBWEB_TEST_UNSET_CLIENT_9F3D"),
            "诊断要点名缺的是哪个变量: {}",
            no_env.missing_env
        );
    }

    #[test]
    fn a_passthrough_location_forwards_without_checking_anything() {
        let passthrough = compiled(None, None);
        assert!(matches!(passthrough.verdict(None), AiVerdict::Pass));
        assert!(matches!(
            passthrough.verdict(Some("Bearer whatever")),
            AiVerdict::Pass
        ));
        assert_eq!(&*passthrough.path_prefix, "/v1", "去前缀要用的前缀在这里");
    }

    /// 两种形状不能互换:同一个「密钥不对」,OpenAI 客户端读 `error.type`,MCP 客户端读
    /// `jsonrpc` 与 `error.code`。给错形状,SDK 报的是解析失败,原因反而看不见。
    #[test]
    fn an_mcp_location_answers_in_json_rpc() {
        let openai = compiled(Some("UP"), Some("CL"));
        let body = openai.error_body(
            "Invalid API key provided.",
            "invalid_api_key",
            RPC_UNAUTHORIZED,
        );
        assert!(
            body.contains("\"type\":\"invalid_request_error\""),
            "{body}"
        );
        assert!(!body.contains("jsonrpc"), "{body}");

        let mut cfg = ai_config(Some("UP"), Some("CL"));
        cfg.transport = AiTransport::Mcp;
        cfg.endpoint = Some(AiEndpoint {
            tls: true,
            host: "mcp.example.test".into(),
            port: 443,
            path_prefix: "/rpc".into(),
        });
        let mcp = AiLocation::compile(&cfg).expect("an endpoint is attached");
        assert!(mcp.is_mcp());
        let body = mcp.error_body(
            "Invalid API key provided.",
            "invalid_api_key",
            RPC_UNAUTHORIZED,
        );
        assert!(body.contains("\"jsonrpc\":\"2.0\""), "{body}");
        assert!(body.contains("\"id\":null"), "{body}");
        assert!(body.contains("\"code\":-32001"), "{body}");
        assert!(!body.contains("invalid_request_error"), "{body}");
    }

    /// `Accept` 的口径:`*/*` 算数,精确子串算数,而 OpenAI 客户端那句 `application/json`
    /// 不算 —— 那正是「打错了端点」要拦的那一发。
    #[test]
    fn an_mcp_post_has_to_accept_both_shapes() {
        assert!(accepts(
            "application/json, text/event-stream",
            "application/json"
        ));
        assert!(accepts(
            "application/json, text/event-stream",
            "text/event-stream"
        ));
        assert!(accepts("*/*", "text/event-stream"));
        assert!(!accepts("application/json", "text/event-stream"));
        assert!(!accepts("", "application/json"));
    }

    #[test]
    fn the_error_body_keeps_the_shape_clients_parse() {
        let body = error_json("Invalid API key provided.", "invalid_api_key");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        assert_eq!(parsed["error"]["code"], "invalid_api_key");
        assert_eq!(parsed["error"]["message"], "Invalid API key provided.");
    }

    #[test]
    fn environment_variable_names_are_checked_before_they_lock_the_process() {
        for good in ["OPENAI_API_KEY", "_KEY", "key2"] {
            check_env_name(good).expect(good);
        }
        // 一个永远不可能存在的名字等于把替换模式永久锁死,而报错只说「变量没设置」。
        for bad in [
            "",
            "2KEY",
            "OPENAI-API-KEY",
            "${OPENAI_API_KEY}",
            "OPEN AI_KEY",
        ] {
            let err = check_env_name(bad).expect_err(bad);
            assert!(
                err.contains(bad) || err.contains("environment variable"),
                "{err}"
            );
        }
    }

    #[test]
    fn the_internal_name_is_stable_for_the_same_configuration() {
        assert_eq!(ai_upstream_name("ai", 0), ai_upstream_name("ai", 0));
        assert_ne!(ai_upstream_name("ai", 0), ai_upstream_name("ai", 1));
    }
}
