//! Configuration model and static validation.
//!
//! Layout: one entry file (`orbweb.yaml`) plus `include:`d fragments (`conf.d/*.yaml`).
//! Unknown keys are rejected so that a typo in production is a start-up error, not a silent default.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::mime::MimeTable;

pub const DEFAULT_PID_FILE: &str = "/tmp/orbweb.pid";
pub const DEFAULT_UPGRADE_SOCK: &str = "/tmp/orbweb.sock";
/// 扩展名 → `Content-Type` 那张表的默认位置。发行版把 nginx 的放在 `/etc/nginx/mime.types`,
/// 这里同一段路:改它不用碰配置,`orbweb reload` 就换表。
pub const DEFAULT_MIME_TYPES: &str = "/etc/orbweb/mime.types";
pub const DEFAULT_THREADS: usize = 4;

/// What one YAML file may declare. Every key is optional so a `conf.d` fragment can hold
/// only `sites`, while the entry file owns `server`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct FileConfig {
    server: Option<ServerConfig>,
    include: Vec<PathBuf>,
    listen: Vec<ListenConfig>,
    upstreams: BTreeMap<String, UpstreamConfig>,
    sites: Vec<SiteConfig>,
}

/// What the edge does with a request whose name no site **on that listener** claims.
///
/// The condition is about the name and nothing else: a request that picked a site can never fall
/// back here, because every site carries a root location and upstream `4xx`/`5xx` answers are
/// passed through untouched (there is no `error_page` mechanism in this project).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UnknownHostAction {
    /// Hand it to this listener's `default_site`; 404 from the edge when there is none. What nginx
    /// does with a `default_server`, and what orbweb did before this key existed.
    #[default]
    DefaultSite,
    /// Answer 404 at the edge and name the requested host in the body. A name configured on another
    /// entrance of this service is a routing mistake, and the catchall site -- whose whole job is
    /// "nobody's name" -- should not be the one absorbing it.
    Reject,
    /// Answer `301 https://$host$request_uri` when this name is claimed on this service's other
    /// listeners **and every one of those is TLS** -- the apex-name-served-only-over-HTTPS case. Any
    /// other answer (claimed on a plaintext listener too, or not claimed anywhere) falls back to
    /// [`UnknownHostAction::DefaultSite`], because a redirect to a place that does not answer would
    /// loop. Never applies to a request that is already on TLS.
    RedirectHttps,
}

/// Process level settings, mapped onto pingora's `ServerConf`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerConfig {
    /// Total worker threads for *all* listeners together: pingora gives every listener service
    /// `ServerConf.threads` of its own unless the service says otherwise, and orbweb splits this
    /// number across the listeners instead (see [`Config::worker_shares`]). Background services add
    /// one thread each on top.
    pub threads: usize,
    pub daemon: bool,
    pub pid_file: Option<String>,
    pub upgrade_sock: Option<String>,
    /// 扩展名 → `Content-Type` 的表在哪个文件里(nginx 的 `mime.types` 格式;仓库里那份是
    /// `conf/mime.types`,部署时抄到 `/etc/orbweb/mime.types`)。那个文件不存在就用**编进二进制的同一份**,
    /// 所以容器与开发机上什么都不用配;空串表示只用编进来的那份。相对路径按入口文件的目录算。
    /// 解析失败是配置错误:整次启动或 reload 一起被拒,正在用的那张表不动 —— 一张半截的表意味着
    /// 全站资源都变成下载,那比启动失败难查。**自己指的路径**不存在也是配置错误(写了路径却读了另一张
    /// 表,就是「写了没生效」);只有默认那个路径不在才安静地用编进来的那份。
    pub mime_types: Option<String>,
    pub error_log: Option<String>,
    pub user: Option<String>,
    pub group: Option<String>,
    /// 停机时**等有界在途请求**的上限。pingora 到点就拆 runtime,超时的请求被切。
    /// 注意形状:当前实现是**固定睡满**这个时长,不看有没有请求在跑(`docs/16-restart-semantics.md`);
    /// 空闲停机真正需要的收尾时间由 `shutdown_drain` 管。
    /// 交给 pingora 的是**整秒**,亚秒值向上取整生效(`500ms` → 1 秒):截断会把「等一会儿」写成
    /// 「不等」,而 `0` 才是表达「不等」的写法。
    #[serde(with = "humantime_serde")]
    pub grace_period: Option<Duration>,
    /// 停机时**系统侧收尾**的预算:退出排空(`src/onexit.rs`:日志队列把字节交给内核、审计落盘)
    /// 的最长时间,pingora 拆每个 runtime 的等待也用它。与 `grace_period` 是两件事 —— 那个等请求,
    /// 这个等自己的活儿干完;实测空闲时这段只要约 57 ms,所以默认给 2 秒而不是跟着 grace_period 走。
    /// `0` 是合法值:排空任务在第一次轮询就被判超时,缓冲里没落盘的访问行可能丢。
    /// 与 `grace_period` 同样按整秒向上取整生效;不写时是 2 秒。
    #[serde(with = "humantime_serde")]
    pub shutdown_drain: Option<Duration>,
    pub max_retries: usize,
    pub upstream_keepalive_pool_size: usize,
    /// Hand upstream connection establishment (the TCP connect and, with `upstreams.*.tls`, the TLS
    /// handshake to the backend) to dedicated pools instead of the worker threads that serve
    /// requests. Absent (the default) means the workers do it themselves.
    pub upstream_connect_offload: Option<OffloadPools>,
    /// The same for *downstream* TLS handshakes: the knob for a TLS edge whose handshakes crowd
    /// request handling out of the worker threads. Absent means the workers do them.
    pub downstream_tls_offload: Option<OffloadPools>,
    /// Maximum time to read request headers on a downstream connection.
    #[serde(with = "humantime_serde")]
    pub downstream_header_timeout: Duration,
    /// Maximum downstream request-body read time.
    #[serde(with = "humantime_serde")]
    pub downstream_body_timeout: Duration,
    /// Maximum downstream response-write time.
    #[serde(with = "humantime_serde")]
    pub downstream_write_timeout: Duration,
    /// Maximum downstream keepalive idle time.
    #[serde(with = "humantime_serde")]
    pub downstream_idle_timeout: Duration,
    /// Largest request header block accepted, on every listener -- nginx's
    /// `client_header_buffer_size` and `large_client_header_buffers` collapsed into one number.
    /// Over it the request is answered `431 Request Header Fields Too Large` with a line in the
    /// access log, ahead of any site, rate limit or upstream: a header this big is not something a
    /// site can decide anything about, and forwarding it only moves the failure to whoever is
    /// behind (their own cap answers with a 502 the client cannot read as "your headers are too
    /// big"). Absent means [`DEFAULT_MAX_REQUEST_HEADER_SIZE`].
    ///
    /// The parser is deliberately let read [`HEADER_PARSE_HEADROOM`] further. A header refused
    /// *while it is being read* has no request behind it, so it gets the framework's bare 400 and
    /// writes nothing in the access log -- a limit nobody can see fire is a limit nobody has.
    pub max_request_header_size: Option<String>,
    /// How many header *fields* a request may carry (the `Host:` line counts as one, and a name
    /// repeated counts once per value), before the request is answered `431`. The count is judged
    /// after parsing, so unlike the byte cap it also holds on HTTP/2, where the protocol layer
    /// bounds the decoded size but never the number of fields. Absent means
    /// [`DEFAULT_MAX_REQUEST_HEADERS`] -- which is the boundary the vendored parser already enforces,
    /// so writing nothing changes nothing.
    pub max_request_headers: Option<usize>,
    /// How many HTTP/2 streams one downstream connection may keep open at a time -- the
    /// `SETTINGS_MAX_CONCURRENT_STREAMS` the h2 layer advertises. Absent means
    /// [`DEFAULT_H2_MAX_CONCURRENT_STREAMS`], which is what is advertised today, so writing nothing
    /// changes nothing on the wire.
    ///
    /// This is the h2 half of the *header memory* budget, not a throughput knob: h2 bounds the
    /// decoded header list per stream, so what one connection may hold is
    /// `max_request_header_size` (plus its parse headroom) times this number, and the decoded maps
    /// cost roughly 3.4x the bytes on the wire -- measured, see the note where `src/main.rs` builds
    /// the h2 options. Lowering it lowers that ceiling in proportion and costs every h2 client
    /// concurrency; raising it is a memory statement. h1 needs no such key, one connection reads one
    /// header block at a time.
    pub h2_max_concurrent_streams: Option<u32>,
    /// What answers a request whose `Host` no site on that listener claims. Absent means
    /// [`UnknownHostAction::DefaultSite`]. Takes effect on reload: the routing tables carry it, not
    /// the listener.
    pub unknown_host_action: UnknownHostAction,
    /// Close a downstream keepalive connection after this many requests on it, sending
    /// `Connection: close` on the last one -- the same count as nginx's `keepalive_requests`. The
    /// point is not the connection but what it holds: a downstream connection keeps its read buffer
    /// (64 KiB) and its task for as long as it lives, and nothing here times an idle one out, so a
    /// connection the client never closes is memory that is never returned. `0` means no limit, which
    /// is what pingora does by default; the default here is nginx's 1000.
    pub keepalive_requests: u32,
    /// Close a downstream keepalive connection once it is this old, sending `Connection: close` on
    /// the request that crosses the line -- nginx's `keepalive_time`, whose 1 h is the default here
    /// too. The count above bounds how much work one connection does; this bounds how long it may
    /// live, which is what reaps a connection a client keeps half-open for a day. Neither of them
    /// times an *idle* connection out: age is measured from `accept()`, so a connection that sits
    /// quiet and then asks for one more thing is judged by its age, not by the gap. `0` means no
    /// limit. The clock is the wall clock the transport recorded, so an NTP step moves the answer.
    #[serde(with = "humantime_serde")]
    pub keepalive_time: Duration,
    /// Poll this often for a change to the configuration files, and reload when one appears.
    /// Off (the default) unless set: `orbweb reload` and `SIGHUP` always work, and a service
    /// manager that owns the files should say when it changed them rather than be watched.
    #[serde(with = "humantime_serde")]
    pub watch_config: Option<Duration>,
    /// Longest a buffered log line waits for the disk when traffic never lets the writer's
    /// queue drain — nginx's `access_log … flush=…`. Idle logs flush the moment the queue is
    /// empty, so this only bounds the busy case; a `kill -9` additionally loses whatever the
    /// 64 KiB per-file buffers still hold. Absent means 1 s.
    #[serde(with = "humantime_serde")]
    pub log_flush: Option<Duration>,
    /// Default access log for every site; a site can override it.
    pub access_log: AccessLog,
    /// Budget for the in-memory response cache; locations opt in with `cache:`.
    pub cache: CacheConfig,
    /// Budget for the byte cache the static path keeps for its small hot files; absent (the
    /// default) means every request reads the file again, which is also what `0` says out loud.
    /// Inside its window a static request does no filesystem call at all, so a file rewritten in
    /// place can be served -- bytes and validators together -- up to one window stale.
    pub file_cache: Option<String>,
    /// The control API. Absent (the default) opens no listener at all.
    pub admin: Option<AdminConfig>,
    /// Automatic certificates. Absent (the default) means no ACME traffic at all, whatever the
    /// sites ask for; a site opts in with `auto_tls: true`.
    pub auto_tls: Option<AutoTlsConfig>,
    /// 分布式追踪(OTLP/HTTP)。缺省不开 —— 导出那条路坏了不能影响请求,所以默认一个字节都不发,
    /// 要看图的人自己把它打开。见 `src/trace.rs` 与 [docs/10](../docs/10-metrics.md)。
    pub trace: Option<TraceConfig>,
}

/// 追踪的采样与导出。启动期读一次(它 owning 一条线程),`reload` 不改 —— 与 `auto_tls`、
/// `upstream_connect_offload` 同侧。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TraceConfig {
    /// 关掉时连 trace id 都不生成,客户端带来的 `traceparent` 原样转给后端(网关不在中间插一段)。
    pub enabled: bool,
    /// collector 的 OTLP HTTP 口,例如 `http://127.0.0.1:4318/v1/traces`。**只收 `http://`**:
    /// 每台机器一个本地 collector 是 OTLP 的标准部署形状,要 TLS 就该由那个 collector 去终结。
    pub endpoint: String,
    /// 头采样的比例,0..=1。判据是 trace id 本身,所以同一条追踪的每一跳答案一致。
    /// 上游带来了采样决定就听它的(`traceparent` 的 flags),不重掷。
    pub sample_ratio: f64,
    /// 回 5xx 的请求一律导出,哪怕没采中。代价:图上只有出错那一跳,不是半条追踪。
    pub sample_errors: bool,
    /// 写进 OTLP `resource` 的 `service.name`。
    pub service_name: String,
    /// 请求路径与导出线程之间的有界队列(条数)。满了就丢并计数,永不阻塞请求。
    pub queue_size: usize,
    /// 攒够这么多条就 POST 一次(与 `flush_interval` 谁先到算谁)。
    pub batch_size: usize,
    /// 一次 POST 的**字节**上限:攒够条数但编码后超过这个数就拆成几段发。
    /// 接收端几乎都有请求体上限(nginx 反代 OTLP 时 `client_max_body_size` 默认 1 MiB),
    /// 而实测一批 4096 条 span 的 JSON 是 4,168,176 字节 —— 只按条数封顶会让每一批都吃 413。
    pub batch_max_bytes: usize,
    #[serde(with = "humantime_serde")]
    pub flush_interval: Duration,
    /// 一次导出的连接 + 读写超时。超时就丢这一批并计数 —— 不重试:重试要有队列,
    /// 而这里的队列是给请求用的。
    #[serde(with = "humantime_serde")]
    pub timeout: Duration,
    /// 额外请求头(collector 要 token 时用)。值原样发出去,别把它写进会进版本库的档里。
    pub headers: std::collections::BTreeMap<String, String>,
}

impl Default for TraceConfig {
    fn default() -> Self {
        TraceConfig {
            enabled: false,
            endpoint: String::new(),
            sample_ratio: 0.1,
            sample_errors: true,
            service_name: "orbweb".to_string(),
            queue_size: 8192,
            batch_size: 128,
            // 实测一条 span 的 JSON ≈ 1 KB,768 KiB 留得下约 700 条,也稳在 nginx 那 1 MiB 之下。
            batch_max_bytes: 786_432,
            flush_interval: Duration::from_secs(1),
            timeout: Duration::from_secs(2),
            headers: std::collections::BTreeMap::new(),
        }
    }
}

impl TraceConfig {
    /// `check` 的口径:开了追踪就得真的能导出去。「开了但 collector 一个字节都没收到」这件事
    /// 只从指标里看出来太晚了 —— 那时人已经在找「追踪怎么是空的」。
    /// 没开时一条都不挑:`enabled: false` 配上空 endpoint 是正常状态。
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if !self.enabled {
            return p;
        }
        if let Err(e) = crate::trace::endpoint_target(&self.endpoint) {
            p.push(format!("endpoint `{}`:{e}", self.endpoint));
        }
        if !self.sample_ratio.is_finite() || !(0.0..=1.0).contains(&self.sample_ratio) {
            p.push(format!(
                "`sample_ratio` 是 0..=1 的比例,写的是 {}",
                self.sample_ratio
            ));
        }
        if self.service_name.trim().is_empty() {
            p.push("`service_name` 不能是空串:图上所有 span 会共用一个空白服务名".to_string());
        }
        if self.queue_size < 16 {
            p.push(format!(
                "`queue_size` 至少 16(写的是 {}):队列比一批还小,导出线程还没来得及接就被丢",
                self.queue_size
            ));
        }
        if self.batch_size == 0 || self.batch_size > 4096 {
            p.push(format!(
                "`batch_size` 要在 1..=4096(写的是 {}):一次 POST 的 span 条数上限",
                self.batch_size
            ));
        }
        if self.batch_max_bytes < 4096 {
            p.push(format!(
                "`batch_max_bytes` 至少 4096(写的是 {}):比一条 span 加信封还小的话,拆到单条也发不出去",
                self.batch_max_bytes
            ));
        }
        if self.timeout.is_zero() {
            p.push("`timeout` 不能是 0:连接会立刻超时,一条也发不出去".to_string());
        }
        if self.flush_interval.is_zero() {
            p.push("`flush_interval` 不能是 0:导出线程会空转".to_string());
        }
        for (k, v) in &self.headers {
            if http::HeaderName::from_bytes(k.as_bytes()).is_err() {
                p.push(format!("`headers` 的头名不合法:`{k}`"));
            }
            // 手写的那次 POST 不校验值:一个 CR/LF 就是往 collector 的请求里塞一行,
            // 而这是配置里能写的东西。
            if v.is_empty() || v.contains(['\r', '\n']) {
                p.push(format!("`headers` 里 `{k}` 的值不能是空串或带换行"));
            }
        }
        p
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            threads: DEFAULT_THREADS,
            file_cache: None,
            max_request_header_size: None,
            max_request_headers: None,
            h2_max_concurrent_streams: None,
            unknown_host_action: UnknownHostAction::DefaultSite,
            daemon: false,
            pid_file: None,
            upgrade_sock: None,
            mime_types: Some(DEFAULT_MIME_TYPES.to_string()),
            error_log: None,
            user: None,
            group: None,
            grace_period: Some(Duration::from_secs(15)),
            shutdown_drain: Some(Duration::from_secs(2)),
            max_retries: 3,
            upstream_keepalive_pool_size: 128,
            upstream_connect_offload: None,
            downstream_tls_offload: None,
            downstream_header_timeout: Duration::from_secs(30),
            downstream_body_timeout: Duration::from_secs(60),
            downstream_write_timeout: Duration::from_secs(60),
            downstream_idle_timeout: Duration::from_secs(60),
            keepalive_requests: 1000,
            keepalive_time: Duration::from_secs(3600),
            watch_config: None,
            log_flush: None,
            access_log: AccessLog::default(),
            cache: CacheConfig::default(),
            admin: None,
            auto_tls: None,
            trace: None,
        }
    }
}

/// Dedicated thread pools for one of pingora's offload paths: it takes two numbers per path and
/// disables the offload unless both are non-zero, so both are required here too.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OffloadPools {
    /// How many pools. Each pool is independent, so one shard's backlog does not queue behind
    /// another's.
    pub pools: usize,
    /// Threads in each pool; the total is `pools × threads`.
    pub threads: usize,
}

/// Automatic certificate issuance and renewal (RFC 8555, HTTP-01).
///
/// Read once when the `acme` service is built, so editing it is an `--upgrade` like the other
/// `server:` settings that own a resource at start-up.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AutoTlsConfig {
    /// `letsencrypt`, `letsencrypt-staging`, or the URL of an ACME directory.
    pub ca: String,
    /// Contact addresses for expiry and problem notices. `mailto:` is added when missing.
    pub contact: Vec<String>,
    /// Holds `account.json` and `certs/<domain>/{fullchain,privkey}.pem`. Created if absent.
    pub dir: PathBuf,
    /// Renew once the certificate has less than this much life left.
    #[serde(with = "humantime_serde")]
    pub renew_before: Duration,
    /// Extra PEM root to trust when talking to the CA: pebble's self-signed CA in tests, a private
    /// ACME server in production. The public CAs need nothing here.
    pub ca_root: Option<PathBuf>,
    /// How the CA proves the name is yours. `http01` (default) answers a token over plain port 80;
    /// `alpn01` answers inside the TLS handshake on port 443, for a host that has HTTPS but no
    /// reachable port 80; `dns01` has a command you own write a TXT record, which is the only way
    /// to get `*.example.com` and the way that works for a host nothing can reach at all.
    pub challenge: AcmeChallenge,
    /// The program `dns01` runs to put the TXT record down and take it away again. Absolute path,
    /// required by `dns01`; contract in [08-tls-acme.md](../docs/08-tls-acme.md).
    pub dns_command: Option<PathBuf>,
    /// Wait this long after the hook returns before telling the CA to look, so the record has had a
    /// chance to reach the authoritative servers. `0` trusts the hook to have waited already.
    #[serde(with = "humantime_serde")]
    pub dns_propagate: Duration,
    /// Run the hook with `ORBWEB_ACME_ACTION=cleanup` once the order is over, so a failed order
    /// does not leave TXT records behind forever.
    pub dns_cleanup: bool,
}

/// Which ACME challenge answers for `auto_tls` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AcmeChallenge {
    /// RFC 8555 §8.3: `GET /.well-known/acme-challenge/<token>` on port 80, answered in-process.
    #[default]
    Http01,
    /// RFC 8555 §8.4: a TXT record `_acme-challenge.<name>`, written by `dns_command`.
    Dns01,
    /// RFC 8737: a self-signed certificate for the name, read out of a TLS handshake on port 443
    /// that negotiated `acme-tls/1`. Answered in-process, by [crate::tlsalpn].
    Alpn01,
}

impl AutoTlsConfig {
    /// Whether names are proven with a TXT record rather than a port-80 fetch.
    pub fn dns01(&self) -> bool {
        matches!(self.challenge, AcmeChallenge::Dns01)
    }

    /// Whether the CA reads its answer out of a TLS handshake on this host's port 443.
    pub fn alpn01(&self) -> bool {
        matches!(self.challenge, AcmeChallenge::Alpn01)
    }
}

impl Default for AutoTlsConfig {
    fn default() -> Self {
        AutoTlsConfig {
            ca: "letsencrypt".to_string(),
            contact: Vec::new(),
            dir: PathBuf::from("/var/lib/orbweb/acme"),
            // Let's Encrypt issues for 90 days; renewing at 30 days left matches certbot's default
            // and leaves two full retry windows at the 6-hour backoff cap before expiry.
            renew_before: Duration::from_secs(30 * 86_400),
            ca_root: None,
            challenge: AcmeChallenge::default(),
            dns_command: None,
            // Authoritative servers see a new record within seconds; the CA's resolvers and any
            // delegation in between need longer, and 30 seconds is what the client-side guides
            // suggest. Too short costs a retry, which is a rate-limit window.
            dns_propagate: Duration::from_secs(30),
            dns_cleanup: true,
        }
    }
}

impl AutoTlsConfig {
    /// The ACME directory URL `ca` names. Aliases keep the common case free of a URL an operator
    /// has to copy from the right documentation page.
    pub fn directory_url(&self) -> Result<String, String> {
        match self.ca.as_str() {
            "letsencrypt" | "letsencrypt-prod" => {
                Ok("https://acme-v02.api.letsencrypt.org/directory".to_string())
            }
            "letsencrypt-staging" => {
                Ok("https://acme-staging-v02.api.letsencrypt.org/directory".to_string())
            }
            other => {
                if other.starts_with("https://") || other.starts_with("http://") {
                    Ok(other.to_string())
                } else {
                    Err(format!(
                        "`ca` is `{other}`: expected `letsencrypt`, `letsencrypt-staging`, or an \
                         ACME directory URL"
                    ))
                }
            }
        }
    }

    /// Contacts in the form RFC 8555 wants them.
    pub fn contacts(&self) -> Vec<String> {
        self.contact
            .iter()
            .map(|c| {
                if c.contains(':') {
                    c.clone()
                } else {
                    format!("mailto:{c}")
                }
            })
            .collect()
    }
}

/// `server.admin`: the control API. It is disabled unless configured and binds loopback by default.
/// Non-loopback HTTP must be protected by a trusted TLS proxy and a network boundary.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AdminConfig {
    /// Numeric `IP:port` to bind (`127.0.0.1:18080` by default), or
    /// `unix:/path` for a socket only this machine can reach.
    pub listen: String,
    /// The name of the one admin account: `orbweb` unless written. It is a label, not a credential --
    /// it shows up in the start-up line, in `/whoami`, in the page's top bar, and in every audit row,
    /// and it is what the login screen implies when it asks for "the password of `deploy-bot`".
    /// 1-64 characters of `A-Za-z0-9._+-@`, no spaces: a name with a space in it would survive into a
    /// log line and a JSON string and read as two names.
    pub account: String,
    /// The password for the one admin account. Every request must carry it, as
    /// `Authorization: Bearer <password>` for a script or as the session cookie the page gets from
    /// `POST /login`.
    ///
    /// Left out -- the default -- this process generates a 24-character one at start-up and prints it
    /// in the console, and that is all: nothing writes it down, so the next start generates another
    /// and the browser session ends with the process. Which is why a bind that is not loopback has to
    /// write one (see the `listen` rule above) -- a password nobody owns is what every address in
    /// `allow` gets to guess at, and a `--upgrade` would change it under the operator's fingers.
    #[serde(default)]
    pub password: Option<String>,
    /// Independent bearer credential restricted to GET/HEAD /metrics.
    pub metrics_token: Option<String>,
    /// Upstreams whose health is required for instance readiness. Empty by default.
    pub ready_upstreams: Vec<String>,
    /// Which source addresses may talk to the API: `127.0.0.0/8`, `10.0.3.7`, `all`. Unset means
    /// every address. It is an application-layer gate, not a
    /// firewall -- the TCP connection completes and an unlisted address gets `403 is not in
    /// `server.admin.allow``, which is the same flat refusal whether or not a password is set, so a
    /// scan learns neither that an API lives there nor which password fits. Name one net to narrow
    /// it. Ignored on a unix socket, which has no source address to check; `/healthz` and `/readyz`
    /// are always reachable so a monitor does not need to be listed.
    pub allow: Option<Vec<String>>,
    /// Which proxies may name the client in `X-Forwarded-For`. Unset means the peer address *is*
    /// the client, which is right when nothing stands in front of this port. Put the front's address
    /// here when the page and API are served through one of orbweb's own sites (or any other proxy):
    /// `POST /login` then throttles and logs the browser behind the front instead of the front, so
    /// one person mistyping a token no longer locks out everyone arriving through the same proxy.
    /// It moves no gate: `allow` and every credential check still read the peer address, the one
    /// thing a client cannot lie about.
    #[serde(default)]
    pub real_ip_from: Vec<String>,
    /// Append-only JSON-lines record of every accepted change.
    pub audit_log: Option<PathBuf>,
    /// Serve the embedded management page at `/ui/` on this listener. On by default -- the page is
    /// in the binary, so there is nothing to set up -- and `false` is for a box that wants the API
    /// and nothing else. It is not a security boundary: the page is readable by anyone the port is
    /// reachable from, which is why the API behind it authenticates every call.
    pub ui: bool,
}

impl Default for AdminConfig {
    fn default() -> Self {
        AdminConfig {
            listen: "127.0.0.1:18080".into(),
            account: crate::account::ACCOUNT.into(),
            password: None,
            metrics_token: None,
            ready_upstreams: Vec::new(),
            allow: None,
            real_ip_from: Vec::new(),
            audit_log: None,
            ui: true,
        }
    }
}

/// `server.cache`: how much the response store may hold, and where the bodies live. The ceiling is
/// the whole point: when it is reached the least recently used entries are dropped rather than the
/// store growing without bound. With `dir` set the bodies are files under that directory, so the
/// ceiling is one of disk rather than of process memory, and a restart starts warm.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    /// Total bytes of stored responses (`256m` by default). `0` turns response caching off. With
    /// `dir` set this counts the bytes of the files written there.
    pub max_bytes: String,
    /// Bodies above this size are streamed to the client but not stored (`4m` by default).
    pub max_object_size: String,
    /// Where stored bodies are written. Unset or empty keeps them in memory, which is what orbweb
    /// did before this key existed; a directory means files, created at startup when missing, that
    /// outlive the process.
    pub dir: String,
}

impl Default for CacheConfig {
    fn default() -> Self {
        CacheConfig {
            max_bytes: "256m".into(),
            max_object_size: "4m".into(),
            dir: String::new(),
        }
    }
}

/// Where and how access lines are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LogFormat {
    /// One nginx-ish line: `ip - "GET / HTTP/1.1" 200 123 "-" "ua" rt=... ut=...`.
    #[default]
    Text,
    /// One JSON object per request.
    Json,
}

/// `access_log: false` turns logging off; a mapping tunes format, file and slow threshold.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum AccessLogSetting {
    Off(bool),
    Settings(AccessLogOverride),
}

/// A site's `access_log:` mapping. Every field is optional and inherits the `server.access_log`
/// value when unset, so `file:` alone does not silently reset `format` to text.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AccessLogOverride {
    pub enabled: Option<bool>,
    pub format: Option<LogFormat>,
    pub file: Option<PathBuf>,
    #[serde(with = "humantime_serde")]
    pub slow: Option<Duration>,
}

impl AccessLogOverride {
    /// Resolve relative paths against the file that names them.
    fn absolutize_against(&mut self, dir: Option<&Path>) {
        if let Some(file) = &self.file {
            self.file = Some(absolutize(file, dir));
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AccessLog {
    pub enabled: bool,
    pub format: LogFormat,
    /// Write to this file instead of the `log` target `access`.
    pub file: Option<PathBuf>,
    /// Log requests at least this slow with the `slow` target as well.
    #[serde(with = "humantime_serde")]
    pub slow: Option<Duration>,
}

impl Default for AccessLog {
    fn default() -> Self {
        AccessLog {
            enabled: true,
            format: LogFormat::default(),
            file: None,
            slow: None,
        }
    }
}

impl AccessLog {
    /// Resolve a relative `file` against the file that names it, like every other configured
    /// path, so a service started from another CWD still finds its log.
    fn absolutize_against(&mut self, dir: Option<&Path>) {
        if let Some(file) = &self.file {
            self.file = Some(absolutize(file, dir));
        }
    }
}

/// One `allow`/`deny` entry, evaluated top to bottom, first match wins (nginx semantics).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AccessRule {
    pub allow: Option<String>,
    pub deny: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct BasicAuthConfig {
    pub realm: String,
    /// htpasswd file: bcrypt (`$2y$`), Apache `{SHA}` or plain text entries.
    pub file: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LimitKey {
    #[default]
    ClientIp,
    ServerName,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    /// Requests per second per key; token bucket, so short bursts are allowed.
    pub rate: Option<u32>,
    /// Tokens that may accumulate between requests, defaults to `rate`.
    pub burst: Option<u32>,
    pub key: LimitKey,
    /// In-flight requests allowed per key at the same time.
    pub concurrent: Option<usize>,
    /// Status returned when a limit trips (400..=599).
    pub status: Option<u16>,
    /// `Retry-After` value sent with the rejection.
    #[serde(with = "humantime_serde")]
    pub retry_after: Option<Duration>,
}

/// `rewrite: /new` rewrites the path in place; `{to, status}` answers with a redirect.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RewriteRule {
    Internal(String),
    External(RewriteTarget),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RewriteTarget {
    pub to: String,
    pub status: Option<u16>,
}

impl RewriteRule {
    pub fn to(&self) -> &str {
        match self {
            RewriteRule::Internal(to) => to,
            RewriteRule::External(t) => &t.to,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            RewriteRule::Internal(_) => None,
            RewriteRule::External(t) => t.status,
        }
    }
}

/// Which upstream failures make orbweb try the next backend.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NextUpstreamConfig {
    /// Response statuses that count as a failure, e.g. `[500, 502, 503, 504]`.
    pub statuses: Vec<u16>,
    /// Retry `POST`/`PATCH` as well. Off by default: the body may already be processed.
    pub non_idempotent: bool,
}

/// What a connection's L4 read buffer is set to when `listen[].connection_read_buffer` is unset.
///
/// One TLS record, so the TLS path is unaffected by the choice and a plain listener stops paying
/// 64 KiB for every idle connection a front proxy keeps open. Measured, in `TODO.md` 6.17.
pub const DEFAULT_CONNECTION_READ_BUFFER: usize = 16 * 1024;

/// What `server.max_request_header_size` is when it is not written: 1 MiB, which is also what the
/// vendored parser hard-codes (`MAX_HEADER_SIZE = 1048575`), so writing nothing keeps today's
/// behaviour exactly.
pub const DEFAULT_MAX_REQUEST_HEADER_SIZE: u64 = 1024 * 1024;

/// How far above the policy limit the parser still reads, per connection that is mid-header.
///
/// The limit itself is answered by the proxy, which can pick the status (`431`) and write the
/// access line. A header refused by the parser cannot: no request exists yet, so pingora answers
/// `400` and logs nothing. The headroom is what buys the difference, and it is bounded by the
/// number of connections reading a header at once, not by traffic.
pub const HEADER_PARSE_HEADROOM: u64 = 64 * 1024;

/// Largest value `server.max_request_header_size` accepts. The header buffer is allocated per
/// connection and grows as the client sends, so this key is also a memory budget; 8 MiB is already
/// far past any real client (nginx's defaults are a 4 KiB buffer plus `large_client_header_buffers
/// 4 8k`).
pub const MAX_REQUEST_HEADER_SIZE: u64 = 8 * 1024 * 1024;

/// What `server.max_request_headers` is when it is not written: 256, the number of slots the
/// vendored parser hands httparse (`MAX_HEADERS`), which is also its acceptance boundary -- measured
/// on this tree: a request carrying 256 fields parses, one carrying 257 does not. Writing nothing
/// therefore keeps today's boundary exactly; what changes is only *who* answers it (see
/// [`HEADER_COUNT_HEADROOM`]).
pub const DEFAULT_MAX_REQUEST_HEADERS: usize = 256;

/// How many fields further than the policy limit the parser still reads, per connection that is
/// mid-header -- the count's share of [`HEADER_PARSE_HEADROOM`], bought the same way: a block the
/// parser starves has no request behind it, so it gets pingora's bare `400` and no access line,
/// while one that parses gets `431` from `request_filter`.
pub const HEADER_COUNT_HEADROOM: usize = 64;

/// Largest value `server.max_request_headers` accepts. Beyond the parser's inline slot array the
/// slots become a heap vector allocated per parse attempt, ~40 bytes a field, so this is a memory
/// budget per connection that is mid-header, not a formality.
pub const MAX_REQUEST_HEADERS: usize = 4096;

/// What `server.h2_max_concurrent_streams` is when it is not written: 100, the cap pingora's
/// `default_h2_options` advertises (`vendor/pingora-core/src/protocols/http/v2/server.rs:58`), so
/// writing nothing keeps the SETTINGS frame byte for byte.
pub const DEFAULT_H2_MAX_CONCURRENT_STREAMS: u32 = 100;

/// Largest value `server.h2_max_concurrent_streams` accepts. The cap times
/// `server.max_request_header_size` is the header memory a single connection may hold, so this is a
/// memory bound rather than a formality; nginx's `http2_max_concurrent_streams` default is 128, so
/// 4096 is already far past what a real server offers one client.
pub const MAX_H2_MAX_CONCURRENT_STREAMS: u32 = 4096;

/// A listening endpoint; sites attach to it by `id`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ListenConfig {
    pub id: String,
    pub addr: String,
    pub tls: Option<TlsConfig>,
    /// Peers allowed to name the client in `X-Forwarded-For` (see [`crate::access::RealIp`]).
    /// Empty, the default, means every request is judged by its socket peer.
    #[serde(default)]
    pub real_ip_from: Vec<String>,
    /// How many bytes a connection on this listener reads at a time: pingora's L4 read buffer,
    /// allocated per connection when the connection is accepted and held while it lives -- idle
    /// included, and nothing else in the process gives it back (see the idle-connection row in
    /// `docs/11-roadmap.md`). Unset means [`DEFAULT_CONNECTION_READ_BUFFER`]; pingora's own default
    /// is 64 KiB, which measured 91.3 KiB per idle connection here against 43.2 KiB at 16 KiB, with
    /// the static-keepalive throughput the same to within noise (TODO 6.17). A listener whose
    /// requests carry very large heads wants more; a TLS listener wants at or above 16 KiB, because
    /// that is one TLS record and a smaller buffer splits every record across reads.
    /// `>= 1024` bytes.
    pub connection_read_buffer: Option<String>,
    /// Worker threads for this endpoint alone. Unset means a share of `server.threads`
    /// ([`Config::worker_shares`]); name it when one port does a different kind of work than
    /// another -- a `:80` that only answers `redirect_https` and a `:443` that carries the traffic
    /// want different numbers, and an even split of the budget gives neither what it asks for.
    pub threads: Option<usize>,
}

/// TLS material for a listener. One certificate per listener in M1: several TLS sites on
/// the same `addr` share this certificate. SNI-based certificate selection arrives with ACME.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TlsConfig {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub h2: bool,
    /// PEM bundle of the certificates that may vouch for a **client** certificate. Required when
    /// [`ClientAuth`] is not [`ClientAuth::Off`]; it is both the trust store openssl verifies the
    /// chain against and the list of CA names sent in the `CertificateRequest`.
    pub client_ca: Option<PathBuf>,
    /// Whether this endpoint asks the client for a certificate.
    pub client_auth: ClientAuth,
}

impl Default for TlsConfig {
    fn default() -> Self {
        TlsConfig {
            cert: PathBuf::new(),
            key: PathBuf::new(),
            h2: true,
            client_ca: None,
            client_auth: ClientAuth::default(),
        }
    }
}

/// How a TLS endpoint treats client certificates -- the two nginx modes with their names, plus
/// `off`, which is what every listener had before this key existed.
///
/// There is deliberately no equivalent of nginx's `optional_no_ca`. That mode exists to let a
/// certificate through unverified so its subject can still be read, and orbweb reads the subject
/// into `X-SSL-Client-DN` -- a header a backend reads as an identity. Forwarding a subject nobody
/// vouched for hands the backend an identity the client chose, which is worse than not offering
/// the header at all. An operator who really wants unverified subjects can put the peer's own
/// certificate in `client_ca`: that is a decision written down in a file, with a name that says
/// what it trusts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClientAuth {
    /// No `CertificateRequest`; a client certificate is neither asked for nor read.
    #[default]
    Off,
    /// Ask (`SSL_VERIFY_PEER`). A certificate that arrives must chain to `client_ca`; one that does
    /// not ends the handshake. A client that sends nothing is served anyway -- nginx's `optional`.
    Optional,
    /// A certificate is mandatory and must chain to `client_ca`
    /// (`SSL_VERIFY_PEER | SSL_VERIFY_FAIL_IF_NO_PEER_CERT`) -- nginx's `on`.
    Required,
}

impl ClientAuth {
    pub fn is_off(self) -> bool {
        matches!(self, ClientAuth::Off)
    }
}

/// Backend selection. `round_robin` and `random` both honour `weight`; `ip_hash` hashes the
/// client address onto a ketama ring; `least_conn` sends each request to the backend carrying the
/// fewest requests in flight per unit of weight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LbAlgorithm {
    #[default]
    RoundRobin,
    Random,
    IpHash,
    LeastConn,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ServerEntry {
    Plain(String),
    Detailed(DetailedServer),
}

/// serde rejects `deny_unknown_fields` on an untagged variant, but honours it on the type the
/// variant wraps — so `wieght: 5` is a start-up error instead of a silent weight of 1.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DetailedServer {
    pub addr: String,
    #[serde(default = "default_weight")]
    pub weight: usize,
}

fn default_weight() -> usize {
    1
}

impl ServerEntry {
    pub fn addr(&self) -> &str {
        match self {
            ServerEntry::Plain(a) => a,
            ServerEntry::Detailed(d) => &d.addr,
        }
    }

    pub fn weight(&self) -> usize {
        match self {
            ServerEntry::Plain(_) => 1,
            ServerEntry::Detailed(d) => d.weight,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HealthCheckKind {
    #[default]
    Tcp,
    Http,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HealthCheckConfig {
    pub enabled: bool,
    #[serde(rename = "type")]
    pub kind: HealthCheckKind,
    pub path: String,
    pub host: Option<String>,
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
    /// Consecutive failures before a backend is marked down.
    pub fall: usize,
    /// Consecutive successes before a backend is marked up again.
    pub rise: usize,
    pub tls: bool,
    pub sni: Option<String>,
    pub port: Option<u16>,
}

impl Default for HealthCheckConfig {
    fn default() -> Self {
        HealthCheckConfig {
            enabled: true,
            kind: HealthCheckKind::default(),
            path: "/".into(),
            host: None,
            interval: Duration::from_secs(10),
            fall: 2,
            rise: 1,
            tls: false,
            sni: None,
            port: None,
        }
    }
}

/// Passive (traffic driven) health: mark a backend down after `fall` connect failures.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PassiveConfig {
    pub enabled: bool,
    pub fall: usize,
    #[serde(with = "humantime_serde")]
    pub fail_timeout: Duration,
}

impl Default for PassiveConfig {
    fn default() -> Self {
        PassiveConfig {
            enabled: true,
            fall: 3,
            fail_timeout: Duration::from_secs(10),
        }
    }
}

/// 熔断(circuit breaker):整组上游按**窗口内的失败占比**开闸,开闸期间不再联系后端、直接回 503,
/// 到期后放几条请求过去当探测。
///
/// 它和 `passive:` 是两层,故意不合并:`passive:` 说的是「这台后端连不上,先歇 `fail_timeout`」,
/// 熔断说的是「整组都在失败,别再往上打」—— 前者挪开一台,后者保护的是这一组后端与调用方。
///
/// **默认关**。开了以后行为会跳变(同样的后端故障,平时是 502,开闸后是 503),而 503 对客户端是
/// 「过一会儿再来」,502 是「网关没能把请求送出去」:让没配这一块的站点突然换状态码,比多打几次后端
/// 更难查。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CircuitConfig {
    pub enabled: bool,
    /// 窗口内失败占比到多少就开闸(`0 < x <= 1`)。
    pub error_rate: f64,
    /// 窗口里至少要有这么多个**尝试**才允许开闸。低样本时一次超时就开闸,那是把抖动当故障。
    pub minimum_requests: u64,
    /// 统计窗口。窗口滚掉就重新数,所以开闸以后窗口里的旧账也一起清了。
    #[serde(with = "humantime_serde")]
    pub window: Duration,
    /// 开闸之后多久放探测。
    #[serde(with = "humantime_serde")]
    pub open_for: Duration,
    /// 到期后同时放几条请求过去当探测,其余照旧拒。0 会把闸永久焊死(探测永远进不来)。
    pub probes: usize,
}

impl Default for CircuitConfig {
    fn default() -> Self {
        CircuitConfig {
            enabled: false,
            error_rate: 0.5,
            minimum_requests: 20,
            window: Duration::from_secs(10),
            open_for: Duration::from_secs(10),
            probes: 2,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct UpstreamConfig {
    pub servers: Vec<ServerEntry>,
    pub algorithm: LbAlgorithm,
    /// Talk HTTP/TLS to the backends.
    pub tls: bool,
    /// DNS name used for TLS SNI and certificate verification.
    pub sni: Option<String>,
    pub verify_cert: bool,
    /// Optional PEM CA bundle, relative to the file declaring this upstream.
    pub ca_file: Option<PathBuf>,
    /// CA bytes captured with the configuration; never accepted from YAML.
    #[serde(skip)]
    pub ca_pem: Option<Arc<str>>,
    /// Talk HTTP/2 to the backends. Over TLS (`tls: true`) this is ALPN `h2,h1`: the backend may
    /// decline and the hop falls back to h1. On a plaintext backend it is **h2c with prior
    /// knowledge** — nothing is negotiated and there is no fallback, so an h1-only backend fails the
    /// connection instead of being spoken to in h1. Cleartext also means the backend is
    /// unauthenticated; the combination earns a start-up warning for that reason.
    pub h2: bool,
    #[serde(with = "humantime_serde")]
    pub connect_timeout: Option<Duration>,
    #[serde(with = "humantime_serde")]
    pub read_timeout: Option<Duration>,
    #[serde(with = "humantime_serde")]
    pub write_timeout: Option<Duration>,
    pub retries: usize,
    /// 每个后端同时在途的请求数上限,`0` 是不限(默认)。选路会绕开已经满了的后端;全满了就直接
    /// 503,而不是把请求堆到那条慢连接上。
    pub max_conns: usize,
    /// 重试预算:最近 100 个尝试里允许有多大占比是重试(`0` = 不限,默认)。`100` 就是不设预算。
    pub retry_budget: u8,
    pub health_check: Option<HealthCheckConfig>,
    pub passive: Option<PassiveConfig>,
    /// 熔断。缺省等于关掉这一层(`passive:` 那一层照旧)。
    pub circuit: Option<CircuitConfig>,
    pub next_upstream: Option<NextUpstreamConfig>,
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        UpstreamConfig {
            servers: Vec::new(),
            algorithm: LbAlgorithm::default(),
            tls: false,
            sni: None,
            verify_cert: true,
            ca_file: None,
            ca_pem: None,
            h2: false,
            connect_timeout: Some(Duration::from_secs(3)),
            read_timeout: Some(Duration::from_secs(30)),
            write_timeout: Some(Duration::from_secs(30)),
            retries: 2,
            max_conns: 0,
            retry_budget: 0,
            health_check: None,
            passive: Some(PassiveConfig::default()),
            circuit: None,
            next_upstream: None,
        }
    }
}

/// Location matching, mirroring nginx precedence: `exact` > `prefix_stop` (`^~`) >
/// `regex` (declaration order) > longest `prefix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    #[default]
    Prefix,
    Exact,
    PrefixStop,
    Regex,
}

/// A local response, e.g. `return: 503` or `return: {status: 418, body: "nope"}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ReturnRule {
    Status(u16),
    Response(ReturnResponse),
}

/// Same reason as [`DetailedServer`]: a typo'd key here must not become an empty body.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReturnResponse {
    pub status: u16,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
}

impl ReturnRule {
    pub fn status(&self) -> u16 {
        match self {
            ReturnRule::Status(s) => *s,
            ReturnRule::Response(r) => r.status,
        }
    }

    pub fn body(&self) -> Option<&str> {
        match self {
            ReturnRule::Status(_) => None,
            ReturnRule::Response(r) => r.body.as_deref(),
        }
    }

    pub fn content_type(&self) -> Option<&str> {
        match self {
            ReturnRule::Status(_) => None,
            ReturnRule::Response(r) => r.content_type.as_deref(),
        }
    }
}

/// `locations[].split`:把落进这条 location 的请求分到**几个预配置的 upstream** 上(灰度 / 蓝绿)。
///
/// 与 `upstreams.*.servers` 的 `weight` 是两件事:那一格在**一个组内**摊后端,这一格在**组与组之间**
/// 摊请求 —— 新旧两个版本是两个 upstream,各有各的健康检查、超时与指标。口径见
/// [04-features.md](../docs/04-features.md) 的「对外流量切分」一节。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct SplitConfig {
    /// 按什么分:`ip`(默认 —— 取 `ctx.client_ip`,已经过 `real_ip_from` 那道处理)、`header:<名>`、
    /// `cookie:<名>`,或 `none`(不抽签,只走 `rules`)。
    pub key: String,
    /// 哈希的盐。换盐 = 重洗:同一批身份会换桶,所以「让所有人重新分一次」就是改这一格。
    pub salt: String,
    /// 钉桶:按顺序问,第一个命中的规则定下去,这一发不再参与抽签。
    pub rules: Vec<SplitRule>,
    /// 抽签桶:累计权重 + 稳定哈希。空 = 不抽签,请求落到 `locations[].upstream` 那一格。
    pub weights: Vec<SplitWeight>,
}

/// 一条钉桶规则:条件全中才算命中(`header` 与 `cookie` 是「与」)。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct SplitRule {
    pub when: SplitWhen,
    pub upstream: String,
}

/// 钉桶的条件。值按**精确**匹配:灰度要的是「这个人固定在这一桶」,前缀与正则留给配置的人自己判。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct SplitWhen {
    /// 头名 → 值。头名大小写不敏感,值精确。同名多头视为不命中(那种请求本来就不该被钉)。
    pub header: BTreeMap<String, String>,
    /// cookie 名 → 值;只看这个 cookie,不解析整串。
    pub cookie: BTreeMap<String, String>,
}

/// 一个抽签桶:`weight` 是相对份数,不必凑成 100。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitWeight {
    pub upstream: String,
    pub weight: u64,
}

/// 一条 `error_page`:某些错误码的答话由配置写,不用网关那句英文。
///
/// 管的是**网关自己写出的**答话 —— ACL 的 403、没文件的 404、`max_body_size` 的 413、限速的 429、
/// 后端全死的 502。两条划线:后端自己回的码不动(那是后端的答案,与 nginx 默认
/// `proxy_intercept_errors off` 同侧),状态码也不改写(改写会让访问行与客户端拿到的码分叉,而
/// 「404 回首页」那种需求有 `fallback`)。见 [04-features.md](../docs/04-features.md) 的
/// 「自定义错误响应」。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorPageConfig {
    /// 这条接走哪些码:数字、`"4xx"` / `"5xx"` 这样的整段,或它们的列表。
    pub statuses: ErrorStatuses,
    /// 正文来自这个文件(相对**所在文件**解析)。与 `body` 二选一。文件在加载时读进内存,所以
    /// 改文案要 reload —— 每次错误都去开一次盘的代价不该由请求付。
    pub file: Option<String>,
    /// 正文内联。与 `file` 二选一。
    pub body: Option<String>,
    /// 默认 `text/html; charset=utf-8`。
    pub content_type: Option<String>,
}

/// `statuses:` 收一个码或一串码。只写一个码是常见情形,不该多打两个方括号。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ErrorStatuses {
    One(ErrorStatus),
    Many(Vec<ErrorStatus>),
}

impl ErrorStatuses {
    pub fn patterns(&self) -> &[ErrorStatus] {
        match self {
            ErrorStatuses::One(one) => std::slice::from_ref(one),
            ErrorStatuses::Many(many) => many,
        }
    }
}

/// 一个错误码,或一整段:`404`、`"404"`、`"5xx"`。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ErrorStatus {
    Code(u16),
    Text(String),
}

impl ErrorStatus {
    /// 展开成具体的码。`4xx` 这类整段只认 `[1-5]xx`;码的范围钉在 400..=599 —— 错误页不该接走
    /// 一个成功码,那等于把答话换成错误页而没人看得出来。
    pub fn expand(&self) -> Result<Vec<u16>, String> {
        let codes: Vec<u16> = match self {
            ErrorStatus::Code(code) => vec![*code],
            ErrorStatus::Text(text) => {
                let lower = text.trim().to_ascii_lowercase();
                if let Some(head) = lower.strip_suffix("xx") {
                    match head.parse::<u16>() {
                        Ok(c @ 1..=5) => ((c * 100)..(c * 100 + 100)).collect(),
                        _ => return Err(format!("unknown status class `{text}`")),
                    }
                } else if let Ok(code) = lower.parse::<u16>() {
                    vec![code]
                } else {
                    return Err(format!("unknown status `{text}`"));
                }
            }
        };
        for code in &codes {
            if !(400..=599).contains(code) {
                return Err(format!(
                    "status `{code}` is out of range: an error page covers 400..=599"
                ));
            }
        }
        Ok(codes)
    }
}

/// 一份错误页正文的上限:错误页是给人类看的一页字,不是一个站点。
pub const MAX_ERROR_PAGE_BYTES: usize = 1 << 20;

/// `error_page` 的账:状态码要在 400..=599,一条规则要么给文件要么给正文,文件要读得到。
/// 读文件是认真的 —— 一份上线后才发现有问题的路径(打错的文件名、没随配置发过去的目录)在这里
/// 就是 error,而不是等第一个 502 到来时回一份空正文。
fn check_error_pages(pages: &[ErrorPageConfig], where_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (n, page) in pages.iter().enumerate() {
        let at = format!("{where_id}: error_page #{n}");
        let patterns = page.statuses.patterns();
        if patterns.is_empty() {
            out.push(format!("{at}: needs at least one status"));
        }
        for status in patterns {
            if let Err(e) = status.expand() {
                out.push(format!("{at}: {e}"));
            }
        }
        match (&page.file, &page.body) {
            (Some(_), Some(_)) => out.push(format!(
                "{at}: `file` and `body` are mutually exclusive, pick one"
            )),
            (None, None) => out.push(format!("{at}: needs `file` or `body`")),
            (Some(file), None) => match std::fs::read(file) {
                Ok(bytes) if bytes.len() > MAX_ERROR_PAGE_BYTES => out.push(format!(
                    "{at}: `{file}` is {} bytes, over the {} MiB limit",
                    bytes.len(),
                    MAX_ERROR_PAGE_BYTES / (1 << 20)
                )),
                Ok(_) => {}
                Err(e) => out.push(format!("{at}: cannot read `{file}`: {e}")),
            },
            (None, Some(body)) if body.len() > MAX_ERROR_PAGE_BYTES => out.push(format!(
                "{at}: `body` is {} bytes, over the {} MiB limit",
                body.len(),
                MAX_ERROR_PAGE_BYTES / (1 << 20)
            )),
            (None, Some(_)) => {}
        }
    }
    out
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LocationConfig {
    #[serde(rename = "match")]
    pub matching: MatchKind,
    /// Path prefix (or pattern when `match: regex`).
    pub path: String,
    pub upstream: Option<String>,
    /// 把这个 location 变成 OpenAI 兼容端点的转发:回源主机只来自 `base_url`,上游密钥与客户端
    /// 密钥都只从环境变量读。它和 `upstream` 是同一个位置上的两种动作,同时写是错误。
    /// 口径见 [14-ai-api-proxy.md](14-ai-api-proxy.md)。
    pub ai_proxy: Option<crate::aiproxy::AiProxyConfig>,
    pub r#return: Option<ReturnRule>,
    /// Set (replace) request headers before forwarding.
    pub request_headers: BTreeMap<String, String>,
    /// Append to request headers before forwarding.
    pub append_request_headers: BTreeMap<String, String>,
    pub clear_request_headers: Vec<String>,
    /// Set (replace) response headers on the way back to the client: an upstream response, and
    /// one orbweb generated itself (`return`, a static file, a redirect). As with nginx's
    /// `add_header`, only 2xx/3xx answers carry them.
    pub response_headers: BTreeMap<String, String>,
    pub clear_response_headers: Vec<String>,
    /// Append X-Forwarded-For / -Proto / -Host.
    pub proxy_headers: bool,
    /// Rewrite the request `Host` header.
    pub host_rewrite: Option<String>,
    /// Serve files from disk: `root` keeps the request path, `alias` replaces the matched
    /// location prefix.
    pub root: Option<PathBuf>,
    pub alias: Option<PathBuf>,
    /// Render a directory listing when no index file exists.
    pub autoindex: bool,
    /// Files to try for a directory request.
    pub index: Vec<String>,
    /// Serve this instead when the request names no file: the SPA answer to `/deep/route`. One
    /// file, or a chain of them tried in order -- `fallback: [/en/index.html, /index.html]` answers
    /// a miss under `/en/` with the per-language entry file and everything else with the shared one.
    /// Each is absolute and relative to the same base as `index` (`/index.html` is
    /// `<root>/index.html`); none of them existing is the plain 404. See [`LocationConfig::index`].
    pub fallback: Option<Fallback>,
    /// Which misses the entry file may answer: `routes` (the default) keeps it off paths that look
    /// like a file, `all` is nginx's `try_files` where every miss gets the shell. Only read when
    /// `fallback` is configured. See [`FallbackScope`].
    pub fallback_scope: Option<FallbackScope>,
    /// Plaintext requests that land in *this* location get `301 https://$host$request_uri`; the
    /// rest of the site is served normally. The site-wide key is the same rule for every path --
    /// this is for the site that wants TLS on the app and plaintext on one path beside it.
    pub redirect_https: bool,
    /// Internal path rewrite, or a redirect when `status` is set.
    pub rewrite: Option<RewriteRule>,
    /// Per-location request body cap, overrides the site value; `0` means no cap.
    pub max_body_size: Option<String>,
    /// How fast this location may deliver a response, in bytes per second -- nginx's `limit_rate`:
    /// `min_send_rate: 256k`. The bound is an *average*, not a per-write clock: the time spent
    /// blocked on a client that is not reading may not exceed `bytes already sent / rate`. That is
    /// the only clock that reaches a client which neither reads nor closes -- while the response
    /// fits in the kernel's send buffer every write "succeeds", so `downstream_write_timeout` never
    /// fires and the chain (backend included) is held until the client gives up by itself. A client
    /// that keeps up stalls ~0 and is not touched. `0` means no cap. HTTP/2 ignores it: h2 flow
    /// control stops the write at once, so `downstream_write_timeout` already bounds it there.
    pub min_send_rate: Option<String>,
    /// Waiting for the backend to accept the connection, for this location only. Absent means the
    /// `upstreams:` value. See [`LocationConfig::read_timeout`] for why these live here at all.
    #[serde(with = "humantime_serde")]
    pub connect_timeout: Option<Duration>,
    /// Waiting for the next byte of the response, for this location only.
    ///
    /// The reason a location gets a clock of its own: one upstream often serves both a WebSocket
    /// tunnel -- whose `read_timeout` must exceed the application's ping interval -- and an API
    /// beside it that should fail in a second. With upstream-level timeouts only, that pair needs a
    /// second `upstreams:` name pointing at the same backends.
    #[serde(with = "humantime_serde")]
    pub read_timeout: Option<Duration>,
    /// Waiting to hand the request to the backend, for this location only.
    #[serde(with = "humantime_serde")]
    pub write_timeout: Option<Duration>,
    /// Store upstream responses for this location. Absent, or `cache: false`, serves every request
    /// from the origin.
    pub cache: Option<LocationCache>,
    /// Gzip the response body on the way to the client. `gzip: true` compresses at level 6; the
    /// mapping form sets the level. Absent (the default) sends out what the backend produced.
    ///
    /// Works on a proxied response and on a file (`root`/`alias`); a location that only `return`s a
    /// body written in the configuration has nothing to compress, and `check` says so when it is
    /// configured there anyway.
    pub gzip: Option<LocationGzip>,
    /// The same, with brotli: the smallest body for text, the most CPU of the three. `brotli: true`
    /// compresses at level 4. Which coding a client gets when more than one is on is orbweb's call,
    /// not the client's -- see [04-features.md](../docs/04-features.md) 的响应压缩.
    pub brotli: Option<LocationCoding>,
    /// The same, with zstd: close to brotli's ratio at a fraction of its CPU, and named by
    /// `Accept-Encoding` only by recent browsers. `zstd: true` compresses at level 3.
    pub zstd: Option<LocationCoding>,
    /// `access:` rules for this location only. A non-empty list here *replaces* the site's -- the
    /// whole list, not the entries it happens to share, which is how nginx's `allow`/`deny`
    /// inheritance works. Absent means the site's list.
    pub access: Vec<AccessRule>,
    /// Basic auth for this location only, replacing the site's (a different htpasswd file, a
    /// different realm). Absent means the site's; there is no way to require *no* auth on one
    /// location of a site that has it, which is what splitting the site is for.
    pub basic_auth: Option<BasicAuthConfig>,
    /// Rate and concurrency limits for this location only, replacing the site's. A location with
    /// its own `limits` gets its own buckets: it does not spend the site's budget, and the site's
    /// does not spend its own.
    pub limits: Option<LimitsConfig>,
    /// 每个请求先问一次外部服务,它回 2xx 才放行。值是一个绝对 URL,或者带 `url:` 的一小段。
    /// 非 2xx 时鉴权服务的状态、头、体原样回到客户端;连不上或超时是 502 —— 不放行。
    /// 口径与它排在哪儿见 [04-features.md](../docs/04-features.md) 的外部鉴权一节。
    pub auth_request: Option<crate::auth::AuthRequestConfig>,
    /// 跨源响应头,以及预检(OPTIONS)由谁答。整块缺省就是这个 location 不管跨源:一个 CORS
    /// 头都不盖,预检照旧回源。口径见 [04-features.md](../docs/04-features.md) 的 CORS 一节。
    pub cors: Option<crate::cors::CorsConfig>,
    /// 灰度 / 蓝绿:这条 location 的请求分到哪几个 upstream。缺省 = 不切,全部走 `upstream`。
    pub split: Option<SplitConfig>,
    /// 这一条的错误答话。写了就**整块替换**站点那份(不是往上叠),与 nginx 的 location 覆盖 server
    /// 同侧;空 = 用站点那份,站点也没写就用网关默认的几句英文。
    pub error_page: Vec<ErrorPageConfig>,
}

impl Default for LocationConfig {
    fn default() -> Self {
        LocationConfig {
            matching: MatchKind::default(),
            path: "/".into(),
            min_send_rate: None,
            upstream: None,
            ai_proxy: None,
            r#return: None,
            error_page: Vec::new(),
            request_headers: BTreeMap::new(),
            append_request_headers: BTreeMap::new(),
            clear_request_headers: Vec::new(),
            response_headers: BTreeMap::new(),
            clear_response_headers: Vec::new(),
            proxy_headers: true,
            host_rewrite: None,
            root: None,
            alias: None,
            autoindex: false,
            index: vec!["index.html".into(), "index.htm".into()],
            fallback: None,
            fallback_scope: None,
            redirect_https: false,
            rewrite: None,
            max_body_size: None,
            connect_timeout: None,
            read_timeout: None,
            write_timeout: None,
            cache: None,
            gzip: None,
            brotli: None,
            zstd: None,
            access: Vec::new(),
            basic_auth: None,
            limits: None,
            auth_request: None,
            cors: None,
            split: None,
        }
    }
}

/// `fallback:` takes one file or a chain of them, tried in order, first one that exists answers.
/// The chain is what nginx's `try_files` list is for; the single form stays the common case, so it
/// stays what the documentation and most files write.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Fallback {
    One(String),
    Chain(Vec<String>),
}

impl Fallback {
    /// The candidates, in the order they are tried.
    pub fn candidates(&self) -> &[String] {
        match self {
            Fallback::One(one) => std::slice::from_ref(one),
            Fallback::Chain(chain) => chain,
        }
    }
}

/// Which misses a `fallback` entry file is allowed to answer.
///
/// The boundary is the shape of the path, never its bytes on disk: a path whose last segment carries
/// a dot that is not at the segment start (`/assets/app-9f3c.js`, `/favicon.ico`) is a client asking
/// for a file, and a missing file is a 404 -- not a 200 full of HTML that the browser then tries to
/// parse as a script. Everything else (deep links, directories, `/.well-known/x`, `/v1.2/users`) is
/// a route, and the shell is the right answer for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FallbackScope {
    /// Only route-shaped misses get the entry file; a missing file 404s from this site.
    #[default]
    Routes,
    /// Every miss gets the entry file -- nginx's `try_files $uri $uri/ /index.html` exactly, kept for
    /// the sites whose client-side routes contain dots (`/user/ye.min`).
    All,
}

impl FallbackScope {
    /// Whether asset-shaped misses are kept away from the entry file.
    pub fn routes_only(self) -> bool {
        matches!(self, FallbackScope::Routes)
    }
}

/// `cache: true` accepts what the origin says is fresh; the mapping form sets the bounds around it.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum LocationCache {
    Enabled(bool),
    Rules(CacheRules),
}

/// The mapping form of `cache:`, a named struct so a misspelt key is an error. Inside an
/// `untagged` enum an unknown field would otherwise just be ignored, and `cache: {max_tll: 1h}`
/// would silently mean "cache for a day" — the default — instead of the hour that was written.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheRules {
    /// Freshness to assume when the origin sends no `Cache-Control`/`Expires`. Without it a
    /// response with no freshness information is served from the origin every time.
    #[serde(with = "humantime_serde", default)]
    pub default_ttl: Option<Duration>,
    /// Ceiling on stored freshness, however generous the origin is.
    #[serde(with = "humantime_serde", default = "default_cache_max_ttl")]
    pub max_ttl: Duration,
    /// Serve a stale entry while refetching it, when the origin does not say its own SWD.
    #[serde(with = "humantime_serde", default)]
    pub stale_while_revalidate: Option<Duration>,
    /// Answer from a stored-but-expired body when the origin is failing, for responses that do not
    /// say their own `stale-if-error`.
    #[serde(with = "humantime_serde", default)]
    pub stale_if_error: Option<Duration>,
    /// Request headers the stored responses vary by. Each one becomes part of the stored key, and
    /// it is what makes a response carrying `Vary` storable at all: without a key dimension for the
    /// field the origin says it varies on, the cache would hand one client's answer to another.
    #[serde(default)]
    pub vary: Vec<String>,
}

fn default_cache_max_ttl() -> Duration {
    Duration::from_secs(86_400)
}

/// `gzip: true` takes [default_gzip_level]; the mapping form sets it.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum LocationGzip {
    Enabled(bool),
    Rules(GzipRules),
}

/// The mapping form of `gzip:`, a named struct so a misspelt key is an error rather than the
/// default level. See [`LocationCache`] for why that matters inside an `untagged` enum.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GzipRules {
    /// 1..=9, the same scale nginx's `gzip_comp_level` numbers. The compressor is flate2's, so the
    /// levels mean the same thing but the cost/benefit curve is its own: level 6 is where the
    /// returns stop being worth the CPU.
    #[serde(default = "default_gzip_level")]
    pub level: u32,
}

fn default_gzip_level() -> u32 {
    6
}

impl LocationGzip {
    /// The level to compress at, `None` when this location does not compress. A level outside
    /// 1..=9 is a configuration error, checked in [Config::validate]; it comes through here as
    /// some number the caller will hand to the compressor either way.
    pub fn level(&self) -> Option<u32> {
        match self {
            LocationGzip::Enabled(false) => None,
            LocationGzip::Enabled(true) => Some(default_gzip_level()),
            LocationGzip::Rules(rules) => Some(rules.level),
        }
    }
}

/// `brotli: true` / `zstd: true` take that coding's default level; the mapping form sets it. One
/// type for both because the shape is the same and only the default and the ceiling differ
/// ([DEFAULT_BROTLI_LEVEL], [DEFAULT_ZSTD_LEVEL]).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum LocationCoding {
    Enabled(bool),
    Rules(CodingRules),
}

/// The mapping form of `brotli:` / `zstd:`, a named struct so a misspelt key is an error rather
/// than the default level. See [`LocationCache`] for why that matters inside an `untagged` enum.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingRules {
    /// Left unset, the coding's own default (4 for brotli, 3 for zstd). The range is checked per
    /// coding in [Config::validate]: 1..=11 for brotli, 1..=22 for zstd, which are what the
    /// compressors are built with -- a zstd level past 22 is an error out of its encoder.
    #[serde(default)]
    pub level: Option<u32>,
}

impl LocationCoding {
    /// The level to compress at, `None` when this coding is off. `default` is that coding's
    /// default, so the two codings share these types without sharing a number.
    pub fn level(&self, default: u32) -> Option<u32> {
        match self {
            LocationCoding::Enabled(false) => None,
            LocationCoding::Enabled(true) => Some(default),
            LocationCoding::Rules(rules) => Some(rules.level.unwrap_or(default)),
        }
    }
}

/// The level `brotli: true` means. Brotli's cost curve is steep past 5 and the ratio gain is
/// small, which is why the web default sits at 4 (nginx's brotli module ships 1, Cloudflare's
/// public numbers are around 4-5).
pub const DEFAULT_BROTLI_LEVEL: u32 = 4;
/// The level `zstd: true` means, which is also zstd's own default.
pub const DEFAULT_ZSTD_LEVEL: u32 = 3;

impl LocationCache {
    /// `Some(policy)` when this location caches.
    pub fn policy(&self) -> Option<crate::cache::CachePolicy> {
        match self {
            LocationCache::Enabled(false) => None,
            LocationCache::Enabled(true) => Some(crate::cache::CachePolicy::default()),
            LocationCache::Rules(rules) => Some(crate::cache::CachePolicy {
                default_ttl: rules.default_ttl,
                max_ttl: rules.max_ttl,
                stale_while_revalidate: rules.stale_while_revalidate.unwrap_or(Duration::ZERO),
                stale_if_error: rules.stale_if_error.unwrap_or(Duration::ZERO),
                // `check` has already refused the names that do not parse, so a failure here means
                // a policy built without going through `check`.
                vary: rules
                    .vary
                    .iter()
                    .filter_map(|name| {
                        http::HeaderName::from_lowercase(name.to_ascii_lowercase().as_bytes()).ok()
                    })
                    .collect(),
                // Not this function's to know: the router sets it when the same location also
                // compresses, which is the only reason the coding is a dimension of the key.
                varies_by_encoding: false,
            }),
        }
    }

    /// `default_ttl` above `max_ttl` would be clamped by the cache anyway; refusing it is clearer
    /// than silently applying a shorter lifetime than the operator wrote.
    pub fn check(&self) -> Vec<String> {
        let mut errors = match self {
            LocationCache::Rules(rules) if rules.default_ttl > Some(rules.max_ttl) => {
                vec![format!(
                    "`cache.default_ttl` {:?} exceeds `cache.max_ttl` {:?}, entries will live at most \
                 the shorter of the two",
                    rules.default_ttl.unwrap_or(Duration::ZERO),
                    rules.max_ttl
                )]
            }
            _ => Vec::new(),
        };
        if let LocationCache::Rules(rules) = self {
            for name in &rules.vary {
                if !valid_header_name(name) {
                    errors.push(format!(
                        "`cache.vary` entry `{name}` is not a header name: letters, digits, `-`, \
                         `_`, `.` and `!`, no `:` at the start"
                    ));
                }
            }
        }
        errors
    }

    /// Settings the cache will quietly clamp: worth a warning, not a refusal, because the shorter
    /// lifetime is still a sane one.
    pub fn clamps(&self) -> Vec<String> {
        let LocationCache::Rules(rules) = self else {
            return Vec::new();
        };
        let mut warnings = Vec::new();
        for (field, window) in [
            ("stale_while_revalidate", rules.stale_while_revalidate),
            ("stale_if_error", rules.stale_if_error),
        ] {
            if window > Some(rules.max_ttl) {
                warnings.push(format!(
                    "`cache.{field}` {:?} exceeds `cache.max_ttl` {:?}: a stored entry is never \
                     older than `max_ttl`, so the window is effectively the shorter of the two",
                    window.unwrap_or(Duration::ZERO),
                    rules.max_ttl
                ));
            }
        }
        warnings
    }
}

/// Parse an nginx style byte size: `512`, `8k`, `10m`, `2g` (binary units, case insensitive).
pub fn parse_byte_size(text: &str) -> Result<u64, String> {
    let norm = text.trim().replace([' ', '_'], "").to_ascii_lowercase();
    let split = norm
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(norm.len());
    let (digits, unit) = norm.split_at(split);
    let multiplier: u64 = match unit {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        other => return Err(format!("unknown size unit `{other}` in `{text}`")),
    };
    if digits.is_empty() {
        return Err(format!("`{text}` is not a size"));
    }
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("`{text}` is not a size"))?;
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("`{text}` is too large"))
}

/// Parse a byte-size setting and phrase its failure the way every byte-size setting phrases it:
/// `<where>: `<field>` <why>`. [`parse_byte_size`] owns the grammar, this owns the sentence, so the
/// places that read a size cannot drift apart in what they tell the operator. `at` is the prefix
/// the error is already being built with (`site `app``, `server.cache`), `field` the key name.
pub(crate) fn byte_size(at: &str, field: &str, raw: &str) -> Result<u64, String> {
    parse_byte_size(raw).map_err(|e| format!("{at}: `{field}` {e}"))
}

/// A certificate for one site, pointed at by the site instead of by a listener.
///
/// `listen[].tls` is one pair per address, so without this a certificate from a corporate CA, a
/// purchased wildcard, or a CA orbweb does not talk to at all could only ever be the listener's
/// default -- and would then answer for every name on that address. The two paths are filed in the
/// same SNI store ACME writes into (see [`crate::tls::install_site_certs`]), so the site's own name
/// resolves to this pair while the rest of the address keeps whatever else the store holds.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SiteTls {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl Default for SiteTls {
    fn default() -> Self {
        SiteTls {
            cert: PathBuf::new(),
            key: PathBuf::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SiteConfig {
    pub name: String,
    /// Exact (`api.example.com`), wildcard (`*.example.com`) or regex (`~^api\.`).
    pub server_names: Vec<String>,
    /// `id`s of the listeners this site answers on.
    pub listen: Vec<String>,
    /// Fallback when no site on this listener matches the Host.
    pub default_site: bool,
    /// `false` takes the site out of the routing table without deleting it: its names stop
    /// answering and the listener's fallback answers instead. A reload honours it, so this is how
    /// a site comes out of service while its configuration stays where it was written.
    pub enabled: bool,
    pub locations: Vec<LocationConfig>,
    pub access_log: Option<AccessLogSetting>,
    /// Top to bottom, first match wins. Empty means "allow everything".
    pub access: Vec<AccessRule>,
    pub basic_auth: Option<BasicAuthConfig>,
    pub limits: Option<LimitsConfig>,
    /// 这个站点的错误答话。location 自己写了就用 location 那份(整块替换,不叠加)。
    pub error_page: Vec<ErrorPageConfig>,
    /// Request body cap for the whole site, e.g. `10m`; `0` means no cap.
    pub max_body_size: Option<String>,
    /// Ask `server.auto_tls` for a certificate covering this site's names, renew it forever.
    pub auto_tls: bool,
    /// A certificate someone else issued for these names. Mutually exclusive with `auto_tls`: the
    /// renewal sweep and the configuration file cannot both own the store entry for one name.
    pub tls: Option<SiteTls>,
    /// Answer every plaintext request to this site with `301 https://$host$request_uri`, before
    /// `basic_auth`, `access` and location matching. This is what makes one site serve both
    /// schemes: it hangs on the plain listener and the TLS one, redirects on the first, does its
    /// normal `locations` on the second -- instead of the two-site shape that writes
    /// `server_names` twice and puts `auto_tls` on the plaintext half.
    pub redirect_https: bool,
}

/// A site that says nothing is routed: `enabled` is the one field whose absent value is `true`,
/// which is why this is written out instead of derived. `serde`'s container `default` reads it, so
/// a missing key and a `Default::default()` site agree.
impl Default for SiteConfig {
    fn default() -> Self {
        SiteConfig {
            error_page: Vec::new(),
            name: String::new(),
            server_names: Vec::new(),
            listen: Vec::new(),
            default_site: false,
            enabled: true,
            locations: Vec::new(),
            access_log: None,
            access: Vec::new(),
            basic_auth: None,
            limits: None,
            max_body_size: None,
            auto_tls: false,
            tls: None,
            redirect_https: false,
        }
    }
}

impl SiteConfig {
    /// Field by field: a site setting wins, anything it leaves out comes from
    /// `server.access_log`.
    pub fn effective_access_log(&self, global: &AccessLog) -> AccessLog {
        match &self.access_log {
            None => global.clone(),
            Some(AccessLogSetting::Off(false)) => AccessLog {
                enabled: false,
                ..global.clone()
            },
            Some(AccessLogSetting::Off(true)) => global.clone(),
            Some(AccessLogSetting::Settings(s)) => AccessLog {
                enabled: s.enabled.unwrap_or(global.enabled),
                format: s.format.unwrap_or(global.format),
                file: s.file.clone().or_else(|| global.file.clone()),
                slow: s.slow.or(global.slow),
            },
        }
    }
}

/// Fully merged configuration.
#[derive(Debug)]
pub struct Config {
    pub path: PathBuf,
    pub server: ServerConfig,
    pub listen: Vec<ListenConfig>,
    pub upstreams: BTreeMap<String, UpstreamConfig>,
    pub sites: Vec<SiteConfig>,
    /// Every file that contributed, entry file first, then includes in the order they were
    /// merged. The configuration watcher fingerprints exactly these, so a fragment nobody included
    /// cannot look like a pending change.
    pub files: Vec<PathBuf>,
    /// Every `include:` entry as written, resolved against the file that named it, sorted and
    /// deduplicated. [`Self::files`] cannot answer "has a fragment appeared?" -- a file nobody has
    /// read yet has no entry there to differ from -- so the watcher re-expands these against the
    /// disk on every poll.
    pub includes: Vec<PathBuf>,
    /// 扩展名 → `Content-Type` 的表,配置加载时从 `server.mime_types` 那个文件读进内存(读不到就是
    /// 编进二进制的那份)。静态响应靠它给每个文件定类型;它跟着站点表同一次原子替换,所以 reload
    /// 之后新表立即生效,不存在「路由已换、类型还是旧的」那一格。
    pub mime: Arc<MimeTable>,
}

/// Validation output.
#[derive(Debug, Default)]
pub struct Report {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl Config {
    /// The byte count `server.max_request_header_size` asks for, or
    /// [`DEFAULT_MAX_REQUEST_HEADER_SIZE`] when it is not written.
    ///
    /// [`check`] has already run the written string through the same parser, so a parse failure
    /// here means the two drifted apart; the raw value then falls back to the default rather than
    /// opening a listener with no limit at all.
    pub fn max_request_header_size(&self) -> u64 {
        match self
            .server
            .max_request_header_size
            .as_deref()
            .map(|raw| byte_size("server", "max_request_header_size", raw))
        {
            Some(Ok(bytes)) => bytes,
            _ => DEFAULT_MAX_REQUEST_HEADER_SIZE,
        }
    }

    /// The field count `server.max_request_headers` asks for, or
    /// [`DEFAULT_MAX_REQUEST_HEADERS`] when it is not written. [`check`] has already judged the
    /// written value, so anything out of range here means the two drifted apart.
    pub fn max_request_headers(&self) -> usize {
        match self.server.max_request_headers {
            Some(n) if (1..=MAX_REQUEST_HEADERS).contains(&n) => n,
            _ => DEFAULT_MAX_REQUEST_HEADERS,
        }
    }

    /// The concurrent-stream cap the h2 layer advertises, or
    /// [`DEFAULT_H2_MAX_CONCURRENT_STREAMS`] when the key is not written. [`check`] has already
    /// refused the values outside `1..=MAX_H2_MAX_CONCURRENT_STREAMS`.
    pub fn h2_max_concurrent_streams(&self) -> u32 {
        match self.server.h2_max_concurrent_streams {
            Some(n) if (1..=MAX_H2_MAX_CONCURRENT_STREAMS).contains(&n) => n,
            _ => DEFAULT_H2_MAX_CONCURRENT_STREAMS,
        }
    }

    /// Worker threads per listener, in `listen` order: `listen[].threads` where it is written, and
    /// the rest of `server.threads` split evenly over the listeners that did not name a number
    /// (remainder to the first of them).
    ///
    /// Explicit shares are subtracted from the budget first, so `server.threads` stays the number
    /// the whole process is sized by. Nobody is starved to pay for them: a listener's floor is one
    /// thread -- one with zero accepts nothing at all -- so a set that overshoots the budget pushes
    /// the total past it, which is what `validate`'s CPU-budget warning then reports.
    pub fn worker_shares(&self) -> Vec<usize> {
        let taken: usize = self.listen.iter().filter_map(|l| l.threads).sum();
        let open = self.listen.iter().filter(|l| l.threads.is_none()).count();
        let rest = self.server.threads.max(1).saturating_sub(taken);
        let (base, mut extra) = match rest.checked_div(open) {
            Some(base) => (base, rest % open),
            None => (0, 0),
        };
        self.listen
            .iter()
            .map(|l| match l.threads {
                Some(n) => n,
                None => {
                    let share = base + usize::from(extra > 0);
                    extra = extra.saturating_sub(1);
                    share.max(1)
                }
            })
            .collect()
    }

    /// Read the entry file and every file it includes (transitively).
    pub fn load(path: &Path) -> Result<Config, Vec<String>> {
        Self::load_with(path, &|file| fs::read_to_string(file))
    }

    /// The same walk with the file reads handed to `read`. `Applier::check_file_edit` uses it to
    /// validate a candidate fragment with its text substituted in memory: the alternative is to put
    /// the candidate on disk for the duration of the check, which means the apply lock is held
    /// across a parse, a full table build and two fsyncs -- long enough for a `POST /check/site` to
    /// delay a reload nobody asked it to delay.
    pub fn load_with(
        path: &Path,
        read: &dyn Fn(&Path) -> std::io::Result<String>,
    ) -> Result<Config, Vec<String>> {
        Self::load_with_mapped(path, read, &|_| Ok(()))
    }

    /// Load from a snapshot, mapping verified resource paths before semantic validation.
    pub(crate) fn load_with_mapped(
        path: &Path,
        read: &dyn Fn(&Path) -> std::io::Result<String>,
        map: &dyn Fn(&mut Config) -> Result<(), Vec<String>>,
    ) -> Result<Config, Vec<String>> {
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        // Set when a file could not be read, parsed, or expanded: whatever it declared is
        // missing, so the semantic pass would only add "no listen endpoint defined" noise.
        let mut unreadable = false;
        let mut out = Config {
            path: path.to_path_buf(),
            server: ServerConfig::default(),
            listen: Vec::new(),
            upstreams: BTreeMap::new(),
            sites: Vec::new(),
            files: Vec::new(),
            includes: Vec::new(),
            mime: MimeTable::builtin_arc(),
        };

        // FIFO so that files are merged in include order: `conf.d/10-a.yaml` before
        // `conf.d/20-b.yaml`, which decides which file a duplicate-name error points at.
        let mut queue: VecDeque<PathBuf> = VecDeque::from([path.to_path_buf()]);
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut first = true;

        while let Some(file) = queue.pop_front() {
            if !seen.insert(file.clone()) {
                continue;
            }
            // Recorded even when the read or parse below fails: a file that is there and broken
            // is still part of what the configuration came from.
            out.files.push(file.clone());
            let text = match read(&file) {
                Ok(t) => t,
                Err(e) => {
                    unreadable = true;
                    errors.push(format!("{}: {e}", file.display()));
                    continue;
                }
            };
            let parsed: FileConfig = match serde_yaml_ng::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    unreadable = true;
                    errors.push(format!("{}: {e}", file.display()));
                    continue;
                }
            };

            let dir = entry_dir(&file);
            for inc in parsed.include {
                let target = absolutize(&inc, Some(&dir));
                // Recorded whether or not it expands: an `include:` that names a directory nobody has
                // created yet is exactly the entry whose appearance has to be noticed.
                out.includes.push(target.clone());
                match expand_include(&target) {
                    Ok(files) => queue.extend(files),
                    Err(e) => {
                        unreadable = true;
                        errors.push(format!(
                            "{}: include {}: {e}",
                            file.display(),
                            inc.display()
                        ));
                    }
                }
            }

            if let Some(mut server) = parsed.server {
                if first {
                    server.access_log.absolutize_against(Some(&dir));
                    out.server = server;
                } else {
                    warnings.push(format!(
                        "{}: `server` is only honoured in the entry file, ignored here",
                        file.display()
                    ));
                }
            }

            for mut l in parsed.listen {
                if out.listen.iter().any(|e| e.id == l.id) {
                    errors.push(format!(
                        "{}: duplicate listen id `{}`",
                        file.display(),
                        l.id
                    ));
                } else {
                    // Relative cert/key paths resolve against the file that names them, like
                    // `include` does, so a service started from another CWD still finds them.
                    if let Some(tls) = &mut l.tls {
                        tls.cert = absolutize(&tls.cert, Some(&dir));
                        tls.key = absolutize(&tls.key, Some(&dir));
                        if let Some(ca) = &mut tls.client_ca {
                            *ca = absolutize(ca, Some(&dir));
                        }
                    }
                    out.listen.push(l);
                }
            }
            for (name, mut u) in parsed.upstreams {
                if let Some(ca_file) = &mut u.ca_file {
                    *ca_file = absolutize(ca_file, Some(&dir));
                }
                if out.upstreams.insert(name.clone(), u).is_some() {
                    errors.push(format!("{}: duplicate upstream `{name}`", file.display()));
                }
            }
            for mut s in parsed.sites {
                // Filesystem paths in a site resolve against the file that names them.
                for page in &mut s.error_page {
                    if let Some(file) = &mut page.file {
                        *file = absolutize(Path::new(file), Some(&dir))
                            .display()
                            .to_string();
                    }
                }
                if let Some(tls) = &mut s.tls {
                    tls.cert = absolutize(&tls.cert, Some(&dir));
                    tls.key = absolutize(&tls.key, Some(&dir));
                }
                if let Some(auth) = &mut s.basic_auth {
                    auth.file = absolutize(&auth.file, Some(&dir));
                }
                if let Some(AccessLogSetting::Settings(log)) = &mut s.access_log {
                    log.absolutize_against(Some(&dir));
                }
                for loc in &mut s.locations {
                    for page in &mut loc.error_page {
                        if let Some(file) = &mut page.file {
                            *file = absolutize(Path::new(file), Some(&dir))
                                .display()
                                .to_string();
                        }
                    }
                    if let Some(root) = &mut loc.root {
                        *root = absolutize(root, Some(&dir));
                    }
                    if let Some(alias) = &mut loc.alias {
                        *alias = absolutize(alias, Some(&dir));
                    }
                    if let Some(auth) = &mut loc.basic_auth {
                        auth.file = absolutize(&auth.file, Some(&dir));
                    }
                    if let Some(gate) = &mut loc.auth_request
                        && let Some(ca) = gate.ca_file_mut()
                    {
                        *ca = absolutize(ca, Some(&dir));
                    }
                }
                if out.sites.iter().any(|e| e.name == s.name) {
                    errors.push(format!("{}: duplicate site `{}`", file.display(), s.name));
                } else {
                    out.sites.push(s);
                }
            }
            first = false;
        }

        if unreadable {
            return Err(errors);
        }
        // 配置目录写不下去 = 这个进程以后每一次 reload、每一次 `PUT /config` 都会被拒,而
        // `orbweb reload` 的退出码只表示信号送到了。现场就是这么埋了一整台机器:
        // `ProtectSystem=strict` 把 `/etc` 挂成只读,`check` 与启动都漂亮,第一次 reload 才现形。
        if let Some(problem) = write_probe_error(path) {
            warnings.push(format!(
                "{}: {problem}; a reload validates the new configuration by writing a probe file \
                 next to the entry file, and `PUT /config` writes the configuration back here, so \
                 both will be refused",
                path.display()
            ));
        }
        // Sorted and deduplicated: the watcher compares the expansion of this list against the disk
        // every poll, and a list that reads the same on two loads is what makes that comparison
        // mean "the files changed" rather than "the files were listed in another order".
        out.includes.sort();
        out.includes.dedup();

        // 扩展名表。三种情况三种口径:
        //   * 没写(或写成默认那个路径)而那个文件不在 —— 用编进二进制的同一份,一声不吭。容器与开发机
        //     天天走这一条,每次启动都 warn 一次只会让人关掉整个警告。
        //   * 自己指了一个路径而它不在 —— 这是配置错误,不是「退回默认」:写了路径却读了另一张表,
        //     正是这个项目最讨厌的「写了没生效」。要只用编进来的那份,写空串。
        //   * 读得到但解析不过 —— 行号进 errors,整次启动/reload 被拒。
        let named = out
            .server
            .mime_types
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        out.mime = if named.is_empty() {
            MimeTable::builtin_arc()
        } else {
            let p = absolutize(Path::new(named), Some(&entry_dir(path)));
            let is_default = p == Path::new(DEFAULT_MIME_TYPES);
            match read(&p) {
                Ok(text) => match MimeTable::from_text(&text, &p) {
                    Ok(table) => Arc::new(table),
                    Err(parse_errors) => {
                        errors.extend(parse_errors);
                        MimeTable::builtin_arc()
                    }
                },
                Err(e) if is_default && e.kind() == std::io::ErrorKind::NotFound => {
                    MimeTable::builtin_arc()
                }
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        errors.push(format!(
                            "server.mime_types: {} does not exist ({e}); write an empty string to \
                             use only the table compiled into the binary",
                            p.display()
                        ));
                    } else {
                        errors.push(format!("server.mime_types: {}: {e}", p.display()));
                    }
                    MimeTable::builtin_arc()
                }
            }
        };

        // Read each CA through the same source as its configuration, once per distinct path.
        // The captured bytes, not a later filesystem read, are the trust bundle for this generation.
        let mut ca_pems: HashMap<PathBuf, Arc<str>> = HashMap::new();
        for (name, upstream) in &mut out.upstreams {
            if let Some(path) = &upstream.ca_file {
                let pem = match ca_pems.get(path) {
                    Some(pem) => Arc::clone(pem),
                    None => {
                        let text = read(path).map_err(|e| {
                            vec![format!(
                                "upstream `{name}`: cannot read CA file {}: {e}",
                                path.display()
                            )]
                        })?;
                        let pem: Arc<str> = Arc::from(text);
                        ca_pems.insert(path.clone(), Arc::clone(&pem));
                        pem
                    }
                };
                upstream.ca_pem = Some(pem);
            }
        }
        // `auth_request.ca_file` 走同一份缓存:同一个根被十个 location 引用时也只读一次,而且读到的
        // 是这一代配置的快照,不是 reload 之后那个文件的内容。
        for site in &mut out.sites {
            for (index, loc) in site.locations.iter_mut().enumerate() {
                let Some(gate) = &mut loc.auth_request else {
                    continue;
                };
                let Some(path) = gate.ca_file().cloned() else {
                    continue;
                };
                let at = format!("site `{}` location #{index}", site.name);
                let pem = match ca_pems.get(&path) {
                    Some(pem) => Arc::clone(pem),
                    None => {
                        let text = read(&path).map_err(|e| {
                            vec![format!("{at}: cannot read CA file {}: {e}", path.display())]
                        })?;
                        let pem: Arc<str> = Arc::from(text);
                        ca_pems.insert(path.clone(), Arc::clone(&pem));
                        pem
                    }
                };
                gate.set_ca_pem(pem);
            }
        }

        // Recovery can only validate certificates and CA files after their original paths have
        // been checked against the manifest and mapped to immutable snapshot copies.
        map(&mut out)?;

        // `ai_proxy` 是一个 location 的动作,但它要的上游组不写在配置里,而是由 `base_url` 编译出来。
        // 这一步必须排在 `validate()` 前面:校验要看「location 指的上游存不存在」,而那个上游正是
        // 这里造的。
        out.synthesize_ai_upstreams(&mut errors, &mut warnings);

        // Merge problems (duplicate names) and semantic problems are reported together: one
        // `check` run should surface everything that is wrong.
        let Report {
            errors: semantic,
            warnings: semantic_warnings,
        } = out.validate();
        warnings.extend(semantic_warnings);
        for w in &warnings {
            if first_saying(w) {
                // `orbweb check` runs as systemd's `ExecStartPre` and `orbweb reload` as its
                // `ExecReload`, so their stderr is filed in the journal beside the daemon's own:
                // logged here, every warning arrived twice per restart (measured on the deploy
                // machine -- `audit logging is fail-open` in 2 lines per `systemctl restart`, 475
                // lines of that one sentence in a day of restarts). Those two are the interactive
                // commands: they say the warnings on stdout, beside the rest of what they report,
                // and the journal keeps the single copy the daemon writes.
                if warnings_on_stdout() {
                    println!("{w}");
                } else {
                    log::warn!("{w}");
                }
            }
        }
        errors.extend(semantic);
        if errors.is_empty() {
            Ok(out)
        } else {
            Err(errors)
        }
    }

    /// 把每个 `ai_proxy` location 编译成一个内部上游组,并把 location 的 `upstream` 指过去。
    ///
    /// 为什么造一个真的上游组,而不是在请求路径上特殊对待:回源 TLS、SNI、证书校验、超时、健康状态、
    /// `/status` 与 `orbweb_upstream_*` 指标就全部沿用既有那套,新代码只剩「映射路径」与「换凭据」
    /// 两件事(第 3、4 步)。名字由站点名加 location 下标决定,同一份配置每次得到同一个名字。
    fn synthesize_ai_upstreams(&mut self, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
        for site in &mut self.sites {
            for (li, loc) in site.locations.iter_mut().enumerate() {
                let Some(ai) = &mut loc.ai_proxy else {
                    continue;
                };
                let at = format!("site `{}` location #{li}", or_unknown(&site.name));
                if loc.upstream.is_some() {
                    errors.push(format!(
                        "{at}: `ai_proxy` is the location's upstream -- its pool is built from \
                         `base_url`, so drop the `upstream` key"
                    ));
                    continue;
                }
                let endpoint = match crate::aiproxy::parse_base_url(&ai.base_url) {
                    Ok(endpoint) => endpoint,
                    Err(problem) => {
                        errors.push(format!("{at} `ai_proxy`: {problem}"));
                        continue;
                    }
                };
                let name = crate::aiproxy::ai_upstream_name(&site.name, li);
                if self.upstreams.contains_key(&name) {
                    errors.push(format!(
                        "{at} `ai_proxy`: upstream `{name}` is declared as well; an `ai_proxy` \
                         pool may not share a name with a declared one"
                    ));
                    continue;
                }
                if !endpoint.tls {
                    warnings.push(format!(
                        "{at} `ai_proxy`: `base_url` is plaintext \
                         http://{}{}/, so the upstream credential crosses the network unencrypted",
                        endpoint.host, endpoint.path_prefix
                    ));
                }
                self.upstreams
                    .insert(name.clone(), crate::aiproxy::synthesize_upstream(&endpoint));
                loc.upstream = Some(name);
                // 解析结果留一份在配置项上:编译 location 时要拿它的路径前缀,而那里不该把同一段
                // 语法再解析一遍。
                ai.endpoint = Some(endpoint);
            }
        }
    }

    /// 替换模式下没有值的环境变量,逐条点名到站点与 location。
    ///
    /// 启动按这个拒绝(`src/main.rs`):缺值继续跑,要么退化成匿名转发,要么把客户端密钥原样发给
    /// 上游。`orbweb check` 不据此报错 —— 预检不该依赖进程环境,和它不查 DNS 是同一个理由。
    pub(crate) fn ai_key_env_missing(&self) -> Vec<String> {
        let mut missing = Vec::new();
        for site in &self.sites {
            for (li, loc) in site.locations.iter().enumerate() {
                let Some(ai) = &loc.ai_proxy else { continue };
                if ai.key_mode() != crate::aiproxy::KeyMode::Replace {
                    continue;
                }
                for name in ai.env_vars() {
                    let set = std::env::var(name)
                        .ok()
                        .filter(|v| !v.trim().is_empty())
                        .is_some();
                    if !set {
                        missing.push(format!(
                            "site `{}` location #{li} `ai_proxy`: environment variable `{name}` \
                             has no value in this process",
                            or_unknown(&site.name)
                        ));
                    }
                }
            }
        }
        missing
    }

    /// Static checks that can be answered without binding a socket.
    pub fn validate(&self) -> Report {
        let mut errors: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut err = |m: String| errors.push(m);

        if self.listen.is_empty() {
            err("no `listen` endpoint defined".into());
        }
        if self.sites.is_empty() {
            err("no `sites` defined".into());
        }
        for (field, timeout) in [
            (
                "downstream_header_timeout",
                self.server.downstream_header_timeout,
            ),
            (
                "downstream_body_timeout",
                self.server.downstream_body_timeout,
            ),
            (
                "downstream_write_timeout",
                self.server.downstream_write_timeout,
            ),
            (
                "downstream_idle_timeout",
                self.server.downstream_idle_timeout,
            ),
        ] {
            if timeout.is_zero() {
                err(format!("server.{field} must be greater than zero"));
            }
        }
        if self.server.max_retries < 1 {
            // Pingora's loop is `while retries < max_retries`, so 0 means "never contact an
            // upstream": the request gets an empty reply instead of a 502.
            err(
                "server.max_retries counts attempts including the first, so it must be >= 1".into(),
            );
        }
        if let Some(interval) = self.server.watch_config
            && interval < Duration::from_millis(250)
        {
            // `0s` would leave the watcher with nothing to wait on: a worker spinning on `stat`
            // calls for files that change a few times a day.
            err("server.watch_config must be >= 250ms".into());
        }
        if let Some(trace) = &self.server.trace {
            for m in trace.problems() {
                err(format!("server.trace: {m}"));
            }
        }
        for (field, offload) in [
            (
                "server.upstream_connect_offload",
                self.server.upstream_connect_offload,
            ),
            (
                "server.downstream_tls_offload",
                self.server.downstream_tls_offload,
            ),
        ] {
            let Some(pools) = offload else { continue };
            // pingora reads the pair and disables the offload when either half is zero, so a
            // section that parses but names no threads would silently do nothing.
            if pools.pools == 0 || pools.threads == 0 {
                err(format!(
                    "{field}: `pools` and `threads` must both be >= 1 (0 disables the offload, so \
                     write the section at all only to enable it)"
                ));
            }
        }
        // More worker threads than the process may run on buys no throughput. Inside a container the
        // extra workers burn the cgroup quota before the scheduling period ends and then wait for
        // the next one, and that wait is the latency tail: the same 2 vCPU pod measures p99 1.7 ms at
        // 2 threads against 68 ms at 8, with throughput 21% *lower*. `available_parallelism` is the
        // affinity mask *and* the cgroup quota -- the number a container is actually given, which the
        // host's core count is not.
        let budget = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0);
        let workers: usize = self.worker_shares().iter().sum();
        if budget > 0 && workers > budget {
            // Three causes, and the advice has to name the right one. Written `listen[].threads`
            // values are one; the budget itself is another; and the third is `worker_shares`' floor
            // of one thread per listener, which over-subscribes a quota smaller than the listener
            // count with nothing written anywhere (`threads: 0` and a three-port fixture under a
            // 2-CPU cgroup are both this shape).
            let explicit: usize = self.listen.iter().filter_map(|l| l.threads).sum();
            let floor = self.listen.len();
            let how = if explicit > 0 {
                format!(
                    "server.threads {} plus the explicit `listen[].threads` values",
                    self.server.threads
                )
            } else if workers <= self.server.threads.max(1) {
                format!("server.threads {}", self.server.threads)
            } else {
                format!(
                    "server.threads {} split over {} listener(s), each of which keeps a floor of 1",
                    self.server.threads, floor
                )
            };
            // Telling somebody to "give the listeners 2 in total" is not advice when there are three
            // listeners and each keeps one thread come what may.
            let advice = if floor > budget {
                format!(
                    "{} listener(s) at one thread each already need {} thread(s), more than this \
                     process can run on: only fewer listeners bring that down",
                    floor, floor
                )
            } else {
                format!("give the listeners {budget} thread(s) in total or fewer")
            };
            warnings.push(format!(
                "{} worker thread(s) across {} listener(s) but this process can run on {} CPU(s) \
                 only: the extra worker(s) share the same quota, and under a CPU limit that shows up \
                 as CFS throttling and a fat p99. {advice} ({}); background services add one thread \
                 each on top",
                workers,
                self.listen.len().max(1),
                budget,
                how
            ));
        }
        let mut listen_ids: HashSet<&str> = HashSet::new();
        let mut listen_addrs: HashSet<String> = HashSet::new();
        for l in &self.listen {
            if l.id.is_empty() {
                err("`listen` entry needs a non-empty `id`".into());
            } else if !listen_ids.insert(l.id.as_str()) {
                err(format!("duplicate listen id `{}`", l.id));
            }
            if l.threads == Some(0) {
                err(format!(
                    "listen `{}`: `threads` must be >= 1 (a listener with no thread accepts nothing \
                     on this address)",
                    or_unknown(&l.id)
                ));
            }
            if l.addr.parse::<SocketAddr>().is_err() {
                err(format!(
                    "listen `{}`: `addr` must be a numeric IP:port, got `{}`",
                    or_unknown(&l.id),
                    l.addr
                ));
            } else if !listen_addrs.insert(l.addr.clone()) {
                // Two services would bind the same port: pingora retries the bind for 30 s
                // and then panics inside the service, long after start-up looked fine.
                err(format!(
                    "listen `{}`: `addr` `{}` is already used by another listener",
                    or_unknown(&l.id),
                    l.addr
                ));
            }
            if let Some(tls) = &l.tls {
                for (what, p) in [("cert", &tls.cert), ("key", &tls.key)] {
                    if p.as_os_str().is_empty() {
                        err(format!(
                            "listen `{}`: tls `{what}` is required",
                            or_unknown(&l.id)
                        ));
                    } else if !p.exists() {
                        err(format!(
                            "listen `{}`: tls {what} file not found: {}",
                            or_unknown(&l.id),
                            p.display()
                        ));
                    }
                }
                // Asking for a client certificate without saying who may vouch for one is not a
                // mode anyone means: `client_auth` verifies whatever arrives, so with no trust
                // store every certificate fails and every handshake dies -- better to name the
                // missing file now than to look for it in a handshake log.
                match (&tls.client_ca, tls.client_auth) {
                    (None, auth) if !auth.is_off() => err(format!(
                        "listen `{}`: `tls.client_auth: {}` needs `tls.client_ca` -- the bundle is \
                         both what the chain is verified against and the CA names sent in the \
                         CertificateRequest",
                        or_unknown(&l.id),
                        match auth {
                            ClientAuth::Required => "required",
                            _ => "optional",
                        }
                    )),
                    (Some(p), _) if !p.exists() => err(format!(
                        "listen `{}`: tls client_ca file not found: {}",
                        or_unknown(&l.id),
                        p.display()
                    )),
                    // A bundle written next to `client_auth: off` is inert, and staging the file
                    // before turning the mode on is how an operator rolls this out -- nginx's
                    // `ssl_client_certificate` alone is the same state. Nothing to say about it.
                    _ => {}
                }
            }
            for entry in &l.real_ip_from {
                if crate::access::parse_networks(entry).is_none() {
                    err(format!(
                        "listen `{}`: `real_ip_from` entry `{entry}` is not an IP, a CIDR like \
                         10.0.0.0/8, or `all`",
                        or_unknown(&l.id)
                    ));
                }
            }
            if let Some(raw) = &l.connection_read_buffer {
                let at = format!("listen `{}`", or_unknown(&l.id));
                match byte_size(&at, "connection_read_buffer", raw) {
                    // Below one KiB the buffer cannot hold a request line and a handful of headers,
                    // so every request arrives in pieces: that is a size nobody means when they write
                    // a buffer, and `0` (no buffering) is a typo for one.
                    Ok(bytes) if bytes < 1024 => err(format!(
                        "{at}: `connection_read_buffer` must be at least 1024 bytes, `{raw}` is {bytes}"
                    )),
                    // pingora's own note on the default: the SSL layer reads in 16 KiB TLS records,
                    // so buffering below one record buys memory with reads.
                    Ok(bytes) if l.tls.is_some() && bytes < 16 * 1024 => warnings.push(format!(
                        "{at}: `connection_read_buffer` `{raw}` is below the 16 KiB TLS record, so \
                         every record arrives in pieces -- the memory is saved, the reads that build \
                         one request cost more"
                    )),
                    Ok(_) => {}
                    Err(e) => err(e),
                }
            }
            // `real_ip_from` is not judged at all -- neither a hand-written list nor `all`. Who the
            // proxy is, and how far that list reaches, is the operator's decision, and both spellings
            // are deliberate acts: a pasted provider range and `all` say "trust this header", and the
            // consequence (an `access:` rule or a `client_ip` limit is only as honest as the header)
            // is stated where the setting is documented, not repeated on every reload.
        }

        let mut hc_backends: usize = 0;
        for (name, u) in &self.upstreams {
            if u.servers.is_empty() {
                err(format!("upstream `{name}`: no servers"));
            }
            // 域名后端只在这里判语法,不查 DNS:预检不能依赖外网(`orbweb check` 在一台断网的机器上
            // 也得能验配置),真正的解析在建池与 reload 发布后端集合时发生,见 `src/dns.rs`。
            let mut addrs: HashSet<String> = HashSet::new();
            for s in &u.servers {
                match crate::dns::parse_server_addr(s.addr()) {
                    Ok(a) => {
                        if !addrs.insert(a.to_config_string()) {
                            err(format!(
                                "upstream `{name}`: duplicate server `{}`",
                                s.addr()
                            ));
                        }
                    }
                    Err(e) => err(format!("upstream `{name}`: {e}")),
                }
                if s.weight() == 0 || s.weight() > 1000 {
                    err(format!(
                        "upstream `{name}`: weight must be 1..=1000, got {}",
                        s.weight()
                    ));
                }
            }
            if u.algorithm == LbAlgorithm::IpHash && u.servers.len() < 2 {
                warnings.push(format!(
                    "upstream `{name}`: algorithm `ip_hash` with a single server"
                ));
            }
            // 域名后端不再单独告警:建池时解析、之后每 60 s 重新解析(`src/pool.rs::DnsRefresh`),
            // 语义写在 docs/03 的 `servers` 一节里。解析失败时沿用旧地址并升级日志,这条取舍也在同一处。
            if u.tls && u.verify_cert && u.sni.as_deref().is_none_or(|sni| !valid_tls_name(sni)) {
                err(format!(
                    "upstream `{name}`: TLS certificate verification is now enabled by default; \
                     configure a DNS `sni` matching the certificate before upgrading"
                ));
            }
            if u.tls && !u.verify_cert {
                warnings.push(format!(
                    "upstream `{name}`: TLS certificate and hostname verification are disabled; \
                     the upstream identity is not authenticated"
                ));
            }
            if let Some(ca_file) = &u.ca_file {
                if !u.tls || !u.verify_cert {
                    err(format!(
                        "upstream `{name}`: `ca_file` requires `tls: true` and `verify_cert: true`"
                    ));
                } else if !ca_file.is_file() {
                    err(format!(
                        "upstream `{name}`: CA file not found: {}",
                        ca_file.display()
                    ));
                }
            }
            if u.tls && u.sni.is_none() {
                warnings.push(format!(
                    "upstream `{name}`: tls without `sni`, falling back to the backend address (RFC 6066 forbids IP literals as SNI)"
                ));
            }
            if u.retries.saturating_add(1) > self.server.max_retries {
                warnings.push(format!(
                    "upstream `{name}`: `retries: {}` only takes effect with `server.max_retries` >= {} (it counts attempts, first included), the global cap wins",
                    u.retries,
                    u.retries.saturating_add(1)
                ));
            }
            if !u.tls && u.sni.is_some() {
                warnings.push(format!(
                    "upstream `{name}`: `sni` is ignored unless `tls: true`"
                ));
            }
            // `h2: true` on a plaintext backend is not a no-op any more: it is h2c with prior
            // knowledge (`src/pool.rs::upstream_alpn`), with no negotiation, no fallback, and no
            // authenticated peer. The key was silently inert here before, so the combination reads
            // as safe to anyone who has not been told what it now does.
            if !u.tls && u.h2 {
                warnings.push(format!(
                    "upstream `{name}`: `h2: true` on a plaintext backend speaks HTTP/2 with prior \
                     knowledge (h2c): no negotiation and no fallback to HTTP/1.1, and the backend is \
                     unauthenticated in cleartext; use it only on a controlled network"
                ));
            }
            if u.retries > 10 {
                err(format!("upstream `{name}`: `retries` must be 0..=10"));
            }
            for (field, v) in [
                ("connect_timeout", u.connect_timeout),
                ("read_timeout", u.read_timeout),
                ("write_timeout", u.write_timeout),
            ] {
                if v == Some(Duration::ZERO) {
                    err(format!("upstream `{name}`: `{field}` must be > 0"));
                }
            }
            if let Some(hc) = &u.health_check {
                if hc.enabled {
                    hc_backends += 1;
                    if hc.interval < Duration::from_millis(100) {
                        err(format!(
                            "upstream `{name}`: health check `interval` must be >= 100ms"
                        ));
                    }
                    if hc.fall == 0 || hc.rise == 0 {
                        err(format!(
                            "upstream `{name}`: health check `fall`/`rise` must be >= 1"
                        ));
                    }
                    if hc.kind == HealthCheckKind::Http {
                        if !hc.path.starts_with('/') {
                            err(format!(
                                "upstream `{name}`: health check `path` must start with `/`"
                            ));
                        } else if pingora::http::RequestHeader::build(
                            "GET",
                            hc.path.as_bytes(),
                            Some(1),
                        )
                        .is_err()
                        {
                            // The probe request is built from this string when the pool is
                            // built, which `check` does not do: without the same parse here a
                            // path with a space or a `#` passes `check` and kills `run`.
                            err(format!(
                                "upstream `{name}`: health check `path` `{}` is not a usable request target",
                                hc.path
                            ));
                        }
                    }
                    if let Some(port) = hc.port {
                        if port == 0 {
                            err(format!(
                                "upstream `{name}`: health check `port` must be 1..=65535"
                            ));
                        }
                    }
                    if hc.tls && hc.kind == HealthCheckKind::Tcp && hc.sni.is_none() {
                        warnings.push(format!(
                            "upstream `{name}`: tls tcp health check without `sni` will not verify a name"
                        ));
                    }
                }
            } else {
                warnings.push(format!(
                    "upstream `{name}`: no active health check, only passive connect-failure marking"
                ));
            }
            if let Some(c) = &u.circuit {
                if !(c.error_rate.is_finite() && c.error_rate > 0.0 && c.error_rate <= 1.0) {
                    err(format!(
                        "upstream `{name}`: `circuit.error_rate` 要在 (0, 1] 之间,实得 {}",
                        c.error_rate
                    ));
                }
                if c.minimum_requests < 2 {
                    err(format!(
                        "upstream `{name}`: `circuit.minimum_requests` 至少是 2 —— 只有一发样本时「错误率 100%」这句话没有内容"
                    ));
                }
                if c.probes < 1 {
                    err(format!(
                        "upstream `{name}`: `circuit.probes` 至少是 1 —— 0 条探测等于开闸以后再也出不来"
                    ));
                }
                if c.window.is_zero() || c.open_for.is_zero() {
                    err(format!(
                        "upstream `{name}`: `circuit.window` 与 `circuit.open_for` 都不能是 0(0 秒的窗口每发都是新的,0 秒的开闸等于没熔断)"
                    ));
                }
            }
            if u.retry_budget > 100 {
                err(format!(
                    "upstream `{name}`: `retry_budget` 是「最近 100 个尝试里重试的占比上限」,要在 0..=100 之间,实得 {}(0 就是不设预算)",
                    u.retry_budget
                ));
            }

            if let Some(p) = &u.passive {
                if p.enabled && p.fall == 0 {
                    err(format!("upstream `{name}`: passive `fall` must be >= 1"));
                }
            }
        }
        if !self.upstreams.is_empty() && hc_backends == 0 {
            warnings.push(
                "no upstream has an active health check: a dead backend keeps receiving traffic until a request fails"
                    .into(),
            );
        }

        let mut site_names: HashSet<&str> = HashSet::new();
        let mut defaults: HashMap<&str, Vec<String>> = HashMap::new();
        let mut switched_off: HashMap<&str, Vec<String>> = HashMap::new();
        // Who owns the certificate for a name: `sites[].tls` or `server.auto_tls`.
        let mut tls_owner: HashMap<&str, &str> = HashMap::new();
        let mut acme_owner: HashMap<&str, &str> = HashMap::new();
        for s in &self.sites {
            for m in check_error_pages(&s.error_page, &format!("site `{}`", or_unknown(&s.name))) {
                err(m);
            }
            if s.name.is_empty() {
                err("a `sites` entry needs a `name`".into());
            } else if !site_names.insert(s.name.as_str()) {
                err(format!("duplicate site `{}`", s.name));
            }
            if s.server_names.is_empty() && !s.default_site {
                err(format!(
                    "site `{}`: needs `server_names`, or `default_site: true` to catch unmatched hosts",
                    or_unknown(&s.name)
                ));
            }
            if s.listen.is_empty() {
                err(format!(
                    "site `{}`: `listen` must name at least one listener",
                    s.name
                ));
            }
            for id in &s.listen {
                if !listen_ids.contains(id.as_str()) {
                    err(format!("site `{}`: unknown listen id `{id}`", s.name));
                } else if s.default_site {
                    // A switched-off site does not claim the fallback slot, so it cannot conflict
                    // for it either; it is remembered only to warn about the hole it leaves.
                    let names = if s.enabled {
                        defaults.entry(id.as_str()).or_default()
                    } else {
                        switched_off.entry(id.as_str()).or_default()
                    };
                    // `listen: [web, web]` must not make one site its own conflict.
                    if !names.iter().any(|n| n == &s.name) {
                        names.push(s.name.clone());
                    }
                }
            }
            for n in &s.server_names {
                if n == "*" {
                    continue;
                }
                if let Some(suffix) = n.strip_prefix("*.") {
                    if suffix.is_empty() || !suffix.contains('.') {
                        err(format!("site `{}`: bad wildcard server name `{n}`", s.name));
                    }
                } else if let Some(pat) = n.strip_prefix('~') {
                    if let Err(e) = regex::Regex::new(pat) {
                        err(format!(
                            "site `{}`: bad regex server name `{n}`: {e}",
                            s.name
                        ));
                    }
                }
            }
            if let Some(tls) = &s.tls {
                let at = format!("site `{}`", s.name);
                if s.auto_tls {
                    err(format!(
                        "{at}: `tls` and `auto_tls` are mutually exclusive -- the ACME sweep and \
                         this file would both own the certificate for these names"
                    ));
                }
                if tls.cert.as_os_str().is_empty() || tls.key.as_os_str().is_empty() {
                    err(format!("{at}: `tls` needs both `cert` and `key`"));
                }
                if s.server_names.is_empty() {
                    err(format!(
                        "{at}: `tls` needs `server_names` -- the certificate is filed under those \
                         names, and a nameless `default_site` gives a handshake nothing to match"
                    ));
                }
                if let Some(pat) = s.server_names.iter().find(|n| n.starts_with('~')) {
                    err(format!(
                        "{at}: `tls` cannot serve the regex name `{pat}` -- a certificate carries \
                         the names it covers, not a pattern"
                    ));
                }
                if s.server_names.iter().any(|n| n == "*") {
                    warnings.push(format!(
                        "{at}: `tls` cannot answer for the catch-all name `*`, only for the literal \
                         names in `server_names`"
                    ));
                }
                // A switched-off site loads nothing, so it owns nothing: otherwise turning a site
                // off would collide with the `auto_tls` site that took its names over.
                if s.enabled {
                    for n in &s.server_names {
                        tls_owner.insert(n.as_str(), s.name.as_str());
                    }
                }
            } else if s.enabled && s.auto_tls {
                for n in &s.server_names {
                    acme_owner.insert(n.as_str(), s.name.as_str());
                }
            }
            if s.locations.is_empty() {
                err(format!("site `{}`: no `locations`", s.name));
            }
            let mut seen_loc: HashSet<(MatchKind, String)> = HashSet::new();
            for (i, loc) in s.locations.iter().enumerate() {
                let where_id = format!("site `{}` location #{i}", s.name);
                for m in check_error_pages(&loc.error_page, &where_id) {
                    err(m);
                }
                if loc.matching == MatchKind::Regex {
                    if let Err(e) = regex::Regex::new(&loc.path) {
                        err(format!("{where_id}: bad regex `{}`: {e}", loc.path));
                    }
                } else if !loc.path.starts_with('/') {
                    err(format!(
                        "{where_id}: `path` must start with `/`, got `{}`",
                        loc.path
                    ));
                }
                if !seen_loc.insert((loc.matching, loc.path.clone())) {
                    err(format!(
                        "{where_id}: duplicate `match`/`path` pair `{:?} {}`",
                        loc.matching, loc.path
                    ));
                }
                for (field, v) in [
                    ("connect_timeout", loc.connect_timeout),
                    ("read_timeout", loc.read_timeout),
                    ("write_timeout", loc.write_timeout),
                ] {
                    if v == Some(Duration::ZERO) {
                        err(format!("{where_id}: `{field}` must be longer than 0"));
                    }
                }
                // Each coding has its own scale, and the compressor is built with it: a zstd level
                // past 22 comes back as an error out of its encoder, and brotli has no quality
                // past 11. `0` is out too -- the compressor reads 0 as "this coding is off", which
                // is what `brotli: false` is for, not what a level means.
                let levels = [
                    (
                        "gzip",
                        loc.gzip.as_ref().and_then(|g| match g {
                            LocationGzip::Rules(rules) => Some(rules.level),
                            _ => None,
                        }),
                        9u32,
                    ),
                    (
                        "brotli",
                        loc.brotli.as_ref().and_then(|c| match c {
                            LocationCoding::Rules(rules) => rules.level,
                            _ => None,
                        }),
                        11u32,
                    ),
                    (
                        "zstd",
                        loc.zstd.as_ref().and_then(|c| match c {
                            LocationCoding::Rules(rules) => rules.level,
                            _ => None,
                        }),
                        22u32,
                    ),
                ];
                for (field, level, max) in levels {
                    if let Some(level) = level.filter(|level| *level == 0 || *level > max) {
                        err(format!(
                            "{where_id}: `{field}.level` must be 1..={max}, got {level}"
                        ));
                    }
                }
                let pointless: Vec<&str> = [
                    ("gzip", loc.gzip.as_ref().and_then(|g| g.level())),
                    (
                        "brotli",
                        loc.brotli
                            .as_ref()
                            .and_then(|c| c.level(DEFAULT_BROTLI_LEVEL)),
                    ),
                    (
                        "zstd",
                        loc.zstd.as_ref().and_then(|c| c.level(DEFAULT_ZSTD_LEVEL)),
                    ),
                ]
                .into_iter()
                .filter(|(_, level)| level.is_some())
                .map(|(field, _)| field)
                .collect();
                if !pointless.is_empty()
                    && loc.upstream.is_none()
                    && loc.root.is_none()
                    && loc.alias.is_none()
                {
                    let keys = pointless
                        .iter()
                        .map(|field| format!("`{field}`"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    warnings.push(format!(
                        "{where_id}: {keys} compress{} the bytes this proxy sends out -- a \
                         backend's response, or a file; a `return` location has neither, so \
                         nothing here is ever compressed",
                        if pointless.len() == 1 { "es" } else { "" }
                    ));
                }
                if loc.upstream.is_none()
                    && (loc.connect_timeout.is_some()
                        || loc.read_timeout.is_some()
                        || loc.write_timeout.is_some())
                {
                    warnings.push(format!(
                        "{where_id}: a timeout is time spent waiting on an upstream; this location \
                         answers by itself, so the value is never spent"
                    ));
                }
                if let Some(ai) = &loc.ai_proxy {
                    let at = format!("{where_id} `ai_proxy`");
                    match ai.key_mode() {
                        // 只配一个密钥字段既不是替换也不是透传,而最坏的读法是「以为自己在替换」。
                        crate::aiproxy::KeyMode::Half => err(format!(
                            "{at}: `upstream_api_key_env` and `client_api_key_env` must be set \
                             together or both omitted; one of the two alone is neither credential \
                             replacement nor passthrough"
                        )),
                        crate::aiproxy::KeyMode::Replace => {
                            for name in ai.env_vars() {
                                if let Err(problem) = crate::aiproxy::check_env_name(name) {
                                    err(format!("{at}: {problem}"));
                                } else if std::env::var(name)
                                    .ok()
                                    .filter(|v| !v.trim().is_empty())
                                    .is_none()
                                {
                                    // 这里只报一句,不当错误:预检不该依赖进程环境,和它不查 DNS 是
                                    // 同一个理由(一台没导出变量的机器也要能把语法验过去)。真正
                                    // 启动与热加载会拒绝,见 `Config::ai_key_env_missing`。
                                    warnings.push(format!(
                                        "{at}: environment variable `{name}` has no value in this \
                                         process; starting or reloading this configuration refuses \
                                         until it is set"
                                    ));
                                }
                            }
                        }
                        crate::aiproxy::KeyMode::Passthrough => warnings.push(format!(
                            "{at}: no `client_api_key_env`, so the client's own `Authorization` is \
                             handed to the upstream and this location does not restrict who may use it"
                        )),
                    }
                    // 会改变字节或改变端点的动作一律不许和它同处一地:SSE 被压缩就要等缓冲,
                    // `rewrite` 改了路径就没有「去掉本地前缀」这件事可言了。
                    if loc.r#return.is_some() || loc.root.is_some() || loc.alias.is_some() {
                        err(format!(
                            "{at}: `ai_proxy` is itself the location's action; `return` and \
                             `root`/`alias` cannot be combined with it"
                        ));
                    }
                    if loc.rewrite.is_some() {
                        err(format!(
                            "{at}: `rewrite` would rewrite the path `ai_proxy` maps onto the \
                             upstream's own prefix; pick one"
                        ));
                    }
                    if loc.cache.is_some() {
                        err(format!(
                            "{at}: `cache` on an AI endpoint stores generated answers, and a \
                             streamed response is not a cacheable body"
                        ));
                    }
                    if loc.gzip.is_some() || loc.brotli.is_some() || loc.zstd.is_some() {
                        err(format!(
                            "{at}: response compression on an AI endpoint compresses \
                             `text/event-stream` too, which makes the client wait for a buffer \
                             instead of reading events as they arrive"
                        ));
                    }
                    if !loc.path.starts_with('/') {
                        err(format!(
                            "{at}: `path` must start with `/` — it is the local prefix that gets \
                             replaced by `base_url`'s path"
                        ));
                    }
                    if loc.matching == MatchKind::Regex {
                        err(format!(
                            "{at}: `match: regex` has no prefix to strip, so there is nothing to \
                             put in front of the request path"
                        ));
                    }
                }
                match (&loc.upstream, &loc.r#return) {
                    (Some(_), Some(_)) => err(format!(
                        "{where_id}: `upstream` and `return` are mutually exclusive"
                    )),
                    // `root`/`alias` is the third action and `rewrite` the fourth: a location
                    // that only rewrites hands the request to whatever matches the new path.
                    // `validate_features` reports a location with none of them.
                    (None, None)
                        if loc.root.is_none()
                            && loc.alias.is_none()
                            && loc.rewrite.is_none()
                            && loc.ai_proxy.is_none() =>
                    {
                        err(format!(
                            "{where_id}: one of `upstream`, `return`, `root`/`alias` or `rewrite` is required"
                        ))
                    }
                    (None, None) => {}
                    (Some(up), None) => {
                        if !self.upstreams.contains_key(up.as_str()) {
                            err(format!("{where_id}: unknown upstream `{up}`"));
                        }
                    }
                    (None, Some(ret)) => {
                        let status = ret.status();
                        if !(200..=599).contains(&status) {
                            err(format!(
                                "{where_id}: `return` status must be 200..=599, got {status}"
                            ));
                        }
                        if let Some(ct) = ret.content_type()
                            && http::HeaderValue::from_str(ct).is_err()
                        {
                            err(format!(
                                "{where_id}: `return` `content_type` `{ct}` is not a valid header value"
                            ));
                        }
                    }
                }
                if let Some(split) = &loc.split {
                    // `split` 改的只有「回源去哪个组」,所以没有回源可去的那些写法与它互斥:
                    // 切完发现无处可去,比配错一个名字更难查。
                    if loc.r#return.is_some()
                        || loc.root.is_some()
                        || loc.alias.is_some()
                        || loc.ai_proxy.is_some()
                    {
                        err(format!(
                            "{where_id}: `split` needs an `upstream` to answer with; `return`, `root`/`alias` and `ai_proxy` leave nothing to split"
                        ));
                    }
                    if loc.upstream.is_none() {
                        err(format!(
                            "{where_id}: `split` needs `upstream` as the answer for the requests it does not place"
                        ));
                    }
                    match split.key.as_str() {
                        "" | "ip" | "none" => {}
                        other => {
                            let (kind, name) = other.split_once(':').unwrap_or((other, ""));
                            match kind {
                                "header" => {
                                    if !valid_header_name(name) {
                                        err(format!(
                                            "{where_id}: `split.key` header `{name}` is not a valid header name"
                                        ));
                                    }
                                }
                                "cookie" => {
                                    if name.is_empty()
                                        || name.contains(['=', ';', ' ', '"'])
                                        || name.starts_with('$')
                                    {
                                        err(format!(
                                            "{where_id}: `split.key` cookie `{name}` is not a usable cookie name"
                                        ));
                                    }
                                }
                                _ => err(format!(
                                    "{where_id}: `split.key` must be `ip`, `none`, `header:<名>` or `cookie:<名>`, got `{other}`"
                                )),
                            }
                        }
                    }
                    if split.rules.is_empty() && split.weights.is_empty() {
                        warnings.push(format!(
                            "{where_id}: `split` 既没有 `rules` 也没有 `weights` —— 这一格一个请求都不会改道"
                        ));
                    }
                    for (i, rule) in split.rules.iter().enumerate() {
                        if rule.when.header.is_empty() && rule.when.cookie.is_empty() {
                            err(format!(
                                "{where_id}: `split.rules[{i}]` 没有任何条件 —— 要让所有请求都去那个组,把 `upstream` 改成它就行"
                            ));
                        }
                        for h in rule.when.header.keys() {
                            if !valid_header_name(h) {
                                err(format!(
                                    "{where_id}: `split.rules[{i}]` header `{h}` is not a valid header name"
                                ));
                            }
                        }
                        for c in rule.when.cookie.keys() {
                            if c.is_empty() || c.contains(['=', ';']) {
                                err(format!(
                                    "{where_id}: `split.rules[{i}]` cookie `{c}` is not a usable cookie name"
                                ));
                            }
                        }
                        if !self.upstreams.contains_key(rule.upstream.as_str()) {
                            err(format!(
                                "{where_id}: `split.rules[{i}]` names unknown upstream `{}`",
                                rule.upstream
                            ));
                        }
                    }
                    let mut named: HashSet<&str> = HashSet::new();
                    let mut total: u64 = 0;
                    for (i, w) in split.weights.iter().enumerate() {
                        if w.weight == 0 {
                            err(format!(
                                "{where_id}: `split.weights[{i}].weight` must be >= 1 (0 的桶永远轮不到,写它只会让边界难读)"
                            ));
                        }
                        if !self.upstreams.contains_key(w.upstream.as_str()) {
                            err(format!(
                                "{where_id}: `split.weights[{i}]` names unknown upstream `{}`",
                                w.upstream
                            ));
                        }
                        if !named.insert(w.upstream.as_str()) {
                            err(format!(
                                "{where_id}: `split.weights` names `{}` twice —— 同一个组写两行,边界就成了两处算",
                                w.upstream
                            ));
                        }
                        total = total.saturating_add(w.weight);
                    }
                    if !split.weights.is_empty() && total == u64::MAX {
                        err(format!(
                            "{where_id}: `split.weights` 的权重合计溢出(u64)—— 用相对份数,不必凑成很大的数"
                        ));
                    }
                    // 客户端自己能写的那个头不能当身份:谁都能发一个 `X-Beta: 1` 把自己钉进灰度桶,
                    // 那就不叫分流而叫「自助上灰度」。orbweb 自己写的头与 `pass_headers` 转来的那些
                    // 是鉴权服务/握手给的结论,才算数(15 的「只信任经过认证的身份或可信前置提供的头」)。
                    if let Some(("header", name)) = split.key.split_once(':') {
                        let ours = name.eq_ignore_ascii_case("x-ssl-client-dn")
                            || name.eq_ignore_ascii_case("x-forwarded-for")
                            || loc
                                .auth_request
                                .as_ref()
                                .is_some_and(|a| a.pass_headers().iter().any(|p| p == name));
                        if !ours {
                            warnings.push(format!(
                                "{where_id}: `split.key: header:{name}` 用的是客户端自己能写的头 —— 任何人都能把自己钉进某一桶。要按身份分,用 mTLS 的 `X-SSL-Client-DN`、`auth_request` 的 `pass_headers`,或 `key: ip`"
                            ));
                        }
                    }
                }

                for h in loc
                    .request_headers
                    .keys()
                    .chain(loc.append_request_headers.keys())
                    .chain(loc.response_headers.keys())
                    .chain(&loc.clear_request_headers)
                    .chain(&loc.clear_response_headers)
                {
                    if !valid_header_name(h) {
                        err(format!("{where_id}: `{h}` is not a valid header name"));
                    }
                }
                if let Some(h) = &loc.host_rewrite {
                    if !valid_host_value(h) {
                        err(format!(
                            "{where_id}: `host_rewrite` value `{h}` is not a valid host"
                        ));
                    }
                }
            }
        }
        for (id, names) in &defaults {
            if names.len() > 1 {
                errors.push(format!(
                    "listener `{id}` has more than one default site: {}",
                    names.join(", ")
                ));
            }
        }
        // Two owners for one name is a coin toss about which certificate the handshake gets, and the
        // loser is silent: the sweep would keep re-issuing a name the operator pointed at a file on
        // disk. Names are compared as written, because that is how both sides store them.
        for (name, site) in &tls_owner {
            if let Some(other) = acme_owner.get(*name) {
                errors.push(format!(
                    "site `{site}`: `tls` claims `{name}`, which site `{other}` also names with \
                     `auto_tls: true` -- one of the two has to stop owning this certificate"
                ));
            }
        }
        for (id, names) in &switched_off {
            if !defaults.contains_key(id) {
                warnings.push(format!(
                    "listener `{id}`: its default site(s) {} are `enabled: false`, so hosts that \
                     match no name get orbweb's own 404",
                    names.join(", ")
                ));
            }
        }
        validate_features(self, &mut errors, &mut warnings);
        Report { errors, warnings }
    }
}

/// What a site asking for an automatic certificate has to be able to deliver.
///
/// Each challenge orbweb answers reaches this host differently, and the operator's own listener
/// layout can silently defeat that: HTTP-01 needs a plain listener for the CA to fetch from,
/// TLS-ALPN-01 needs a TLS listener for it to dial, and DNS-01 needs neither (it needs
/// `dns_command`, checked where the rest of the DNS settings are). Names are the other way round:
/// a wildcard can only be proven by a TXT record, and a `~` regex is a set of hosts, not a
/// subjectAltName. Both are refused here rather than failing an order minutes later in a log line
/// nobody is watching.
fn validate_auto_tls(
    cfg: &Config,
    site: &SiteConfig,
    plain: &HashMap<&str, bool>,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let at = format!("site `{}`", or_unknown(&site.name));
    if cfg.server.auto_tls.is_none() {
        errors.push(format!(
            "{at}: `auto_tls: true` needs a `server.auto_tls` section (CA, contact, dir)"
        ));
        return;
    }
    let auto = cfg.server.auto_tls.as_ref().expect("checked above");
    let dns01 = auto.dns01();
    let alpn01 = auto.alpn01();
    let issuable = site.server_names.iter().any(|n| issuable_name(n, dns01));
    if !issuable {
        errors.push(format!(
            "{at}: `auto_tls` needs at least one issuable name in `server_names`: `*.example.com` \
             needs `server.auto_tls.challenge: dns01` and a `~` regex names a set, not a certificate"
        ));
    }
    // HTTP-01 is answered by this process over plaintext, TLS-ALPN-01 by its TLS handshake; DNS-01
    // is answered by a program the operator runs, against a name that may not resolve here at all.
    let (plain_needed, tls_needed) = match (dns01, alpn01) {
        (true, _) => (false, false),
        (false, true) => (false, true),
        (false, false) => (true, false),
    };
    if plain_needed
        && !site
            .listen
            .iter()
            .any(|id| *plain.get(id.as_str()).unwrap_or(&false))
    {
        errors.push(format!(
            "{at}: `auto_tls` needs one plain (non-TLS) listener for the HTTP-01 validation, and \
             every listener it names terminates TLS"
        ));
    }
    if tls_needed
        && !site
            .listen
            .iter()
            .any(|id| !plain.get(id.as_str()).copied().unwrap_or(false))
    {
        errors.push(format!(
            "{at}: `challenge: alpn01` needs one TLS listener for the CA to dial on port 443, and \
             every listener it names speaks plaintext"
        ));
    }
    if dns01 || alpn01 {
        // Neither CA fetches a URL from this host, so which port the site listens on is none of its
        // business: DNS-01 is answered in the zone, TLS-ALPN-01 in the handshake.
        return;
    }
    // The CA dials port 80 of the public address. A validation listener on another port only works
    // behind something that forwards, which is worth saying before the first order fails.
    for id in &site.listen {
        let Some(l) = cfg.listen.iter().find(|l| &l.id == id) else {
            continue;
        };
        if l.tls.is_some() {
            continue;
        }
        let port = l
            .addr
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok());
        if port != Some(80) {
            warnings.push(format!(
                "{at}: listener `{}` answers HTTP-01 on {}, but the CA connects to port 80; it \
                 needs a plain listener on :80 or something in front that forwards",
                l.id,
                port.map(|p| p.to_string())
                    .unwrap_or_else(|| l.addr.clone())
            ));
        }
    }
}

/// Checks for the request-handling features: body caps, ACLs, basic auth, limits, static
/// file serving, rewrites and `next_upstream`.
fn validate_features(cfg: &Config, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
    // Which listeners can answer an HTTP-01 validation: plain TCP, because the CA connects to port
    // 80 and expects to negotiate no TLS at all.
    let plain: HashMap<&str, bool> = cfg
        .listen
        .iter()
        .map(|l| (l.id.as_str(), l.tls.is_none()))
        .collect();
    let mut auto_tls_sites = 0;
    for site in &cfg.sites {
        let at = format!("site `{}`", or_unknown(&site.name));
        if site.auto_tls {
            validate_auto_tls(cfg, site, &plain, errors, warnings);
            auto_tls_sites += 1;
        }
        if site.redirect_https
            && !site
                .listen
                .iter()
                .any(|id| *plain.get(id.as_str()).unwrap_or(&false))
        {
            warnings.push(format!(
                "{at}: `redirect_https` has nothing to redirect: every listener it names \
                 terminates TLS, so no plaintext request ever reaches this site"
            ));
        }
        if let Some(size) = &site.max_body_size
            && let Err(e) = byte_size(&at, "max_body_size", size)
        {
            errors.push(e);
        }
        validate_gates(
            &at,
            &site.access,
            site.basic_auth.as_ref(),
            &site.limits,
            errors,
        );
        for (i, loc) in site.locations.iter().enumerate() {
            let at = format!("{at} location #{i}");
            if loc.redirect_https
                && !site
                    .listen
                    .iter()
                    .any(|id| *plain.get(id.as_str()).unwrap_or(&false))
            {
                // Same shape as the site-wide check one level up: a redirect the client can never
                // trigger by arriving in plaintext is a line nobody will ever read again.
                warnings.push(format!(
                    "{at}: `redirect_https` has nothing to redirect: every listener the site names \
                     terminates TLS, so no plaintext request ever reaches this location"
                ));
            }
            validate_gates(
                &at,
                &loc.access,
                loc.basic_auth.as_ref(),
                &loc.limits,
                errors,
            );
            // 校验和运行期编译走同一个函数:URL 的严格程度、头名、CA 内容,两处的规则不可能是两套。
            if let Some(gate) = &loc.auth_request
                && let Err(e) = crate::auth::compile(&format!("{at} `auth_request`"), gate)
            {
                errors.push(e);
            }
            // 同上:`credentials` 与 `*` 互斥、Origin 的写法、方法与头名是不是 token,校验与
            // 运行期编译走同一个函数。
            if let Some(rules) = &loc.cors
                && let Err(e) = crate::cors::Cors::compile(&format!("{at} `cors`"), rules)
            {
                errors.push(e);
            }
            if let Some(size) = &loc.max_body_size
                && let Err(e) = byte_size(&at, "max_body_size", size)
            {
                errors.push(e);
            }
            let files = loc.root.is_some() || loc.alias.is_some();
            if loc.root.is_some() && loc.alias.is_some() {
                errors.push(format!("{at}: `root` and `alias` are mutually exclusive"));
            }
            // `rewrite` is not part of the mutually exclusive set: it runs first and then the
            // location's own action serves the rewritten request.
            // `ai_proxy` 也算一个动作:它编译出的上游组在 `base_url` 写坏时不会被造出来,
            // 少了这一项就会多报一条「需要一个动作」。
            let actions = [
                loc.upstream.is_some() || loc.ai_proxy.is_some(),
                loc.r#return.is_some(),
                files,
            ]
            .iter()
            .filter(|a| **a)
            .count();
            if actions == 0 && loc.rewrite.is_none() {
                errors.push(format!(
                    "{at}: needs one of `upstream`, `return`, `root`/`alias` or `rewrite`"
                ));
            } else if actions > 1 {
                errors.push(format!(
                    "{at}: `upstream`, `return` and `root`/`alias` are mutually exclusive"
                ));
            }
            if loc.autoindex && !files {
                errors.push(format!("{at}: `autoindex` needs `root` or `alias`"));
            }
            if let Some(cache) = &loc.cache {
                for problem in cache.check() {
                    errors.push(format!("{at}: {problem}"));
                }
                for warning in cache.clamps() {
                    warnings.push(format!("{at}: {warning}"));
                }
            }
            if loc.cache.as_ref().is_some_and(|c| c.policy().is_some())
                && !matches!((&loc.upstream, &loc.r#return), (Some(_), None))
            {
                // Only proxied responses have an origin freshness to honour: `return` bodies and
                // files on disk are already local, and never pass through the cache.
                warnings.push(format!(
                    "{at}: `cache` has no effect here, only `upstream` responses are stored"
                ));
            }
            if loc.alias.is_some() && loc.matching == MatchKind::Regex {
                // `alias` replaces the matched prefix with the base directory; a regex location
                // has no prefix to replace, so the request would keep its whole path and 404.
                // `exact` is fine: the matched path *is* the location path.
                errors.push(format!(
                    "{at}: `alias` cannot be used with `match: regex`, the matched pattern is not \
                     a prefix to replace; use `root`"
                ));
            }
            if files
                && loc.index.is_empty()
                && !loc.autoindex
                && loc
                    .fallback
                    .as_ref()
                    .is_none_or(|f| f.candidates().is_empty())
            {
                warnings.push(format!(
                    "{at}: no `index` file and `autoindex` off, directory requests will 404"
                ));
            }
            if loc.fallback_scope.is_some()
                && loc
                    .fallback
                    .as_ref()
                    .is_none_or(|f| f.candidates().is_empty())
            {
                warnings.push(format!(
                    "{at}: `fallback_scope` has nothing to scope -- this location has no `fallback`"
                ));
            }
            if let Some(fallback) = &loc.fallback {
                if !files {
                    errors.push(format!("{at}: `fallback` needs `root` or `alias`"));
                }
                let candidates = fallback.candidates();
                if candidates.is_empty() {
                    errors.push(format!(
                        "{at}: `fallback` is an empty list, there is nothing to fall back to"
                    ));
                }
                let mut shaped = Vec::with_capacity(candidates.len());
                for candidate in candidates {
                    // 它是相对 base 的文件名,不是 URL:`/spa/index.html` 就是 `<base>/spa/index.html`。
                    let rel = candidate.trim_start_matches('/');
                    if candidate.is_empty()
                        || !candidate.starts_with('/')
                        || candidate.contains('\0')
                        || rel.is_empty()
                        || !rel
                            .split('/')
                            .all(|c| !c.is_empty() && c != "." && c != "..")
                    {
                        errors.push(format!(
                            "{at}: `fallback` must be an absolute path inside the base without `.`, \
                             `..` or empty segments (got `{candidate}`)"
                        ));
                    } else {
                        shaped.push(candidate);
                    }
                }
                if files && shaped.len() == candidates.len() && !shaped.is_empty() {
                    let base = loc
                        .root
                        .as_ref()
                        .or(loc.alias.as_ref())
                        .expect("root or alias");
                    // 根不在的情况上面那条 warn 已经说了,这里只在根确实在的时候找入口文件。
                    if fs::metadata(base).is_ok_and(|m| m.is_dir()) {
                        let missing: Vec<_> = shaped
                            .iter()
                            .map(|rel| base.join(rel.trim_start_matches('/')))
                            .filter(|path| !fs::metadata(path).is_ok_and(|m| m.is_file()))
                            .collect();
                        // 一条链里缺几环是常态(缺的那一环就是让下一环接的理由),所以只有「一个
                        // 都不在」才值得说 —— 那时每一次 miss 确实还是 404。单文件的老句子原样留着。
                        if missing.len() == shaped.len() {
                            if let [only] = missing.as_slice() {
                                warnings.push(format!(
                                    "{at}: `fallback` `{}` is not a file, every miss here will \
                                     still 404",
                                    only.display()
                                ));
                            } else {
                                let names: Vec<_> =
                                    missing.iter().map(|p| p.display().to_string()).collect();
                                warnings.push(format!(
                                    "{at}: no `fallback` file exists, every miss here will still \
                                     404: {}",
                                    names.join(", ")
                                ));
                            }
                        }
                    }
                }
            }
            if files {
                // 根目录不在这里,整条 location 就是 404,而请求日志只会说"没有这个文件"。
                // `ProtectHome=true` 给服务看到的是空的 /home,站点放在家目录时就是这样一台机器
                // 上四个站点一起 404,`check` 与启动日志却一声不响。
                let base = loc
                    .root
                    .as_ref()
                    .or(loc.alias.as_ref())
                    .expect("root or alias");
                let hint = if base.starts_with("/home") {
                    "; under systemd, `ProtectHome=true` shows the service an empty /home"
                } else {
                    ""
                };
                match fs::metadata(base) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => warnings.push(format!(
                        "{at}: `{}` is not a directory, every request here will 404{hint}",
                        base.display()
                    )),
                    Err(e) => warnings.push(format!(
                        "{at}: `{}` cannot be read ({e}), every request here will 404{hint}",
                        base.display()
                    )),
                }
            }
            if let Some(rule) = &loc.rewrite {
                let to = rule.to();
                if to.is_empty() {
                    errors.push(format!("{at}: `rewrite` target is empty"));
                } else if !to.starts_with('/') && !to.contains("://") {
                    errors.push(format!(
                        "{at}: `rewrite` target `{to}` must start with `/` or a scheme"
                    ));
                } else if matches!(rule, RewriteRule::Internal(_)) && to.contains("://") {
                    // An internal rewrite only ever changes the path, so the host in the target
                    // would be thrown away and the request served locally.
                    errors.push(format!(
                        "{at}: `rewrite: {to}` names a host, which only a redirect can honour; \
                         write `rewrite: {{to: {to}, status: 302}}`"
                    ));
                }
                if let Some(s) = rule.status() {
                    if !matches!(s, 301 | 302 | 303 | 307 | 308) {
                        errors.push(format!(
                            "{at}: `rewrite.status` must be 301/302/303/307/308, got {s}"
                        ));
                    } else if to.starts_with('/') {
                        warnings.push(format!(
                            "{at}: redirect target `{to}` is relative, some clients require an absolute URL"
                        ));
                    }
                }
            }
        }
        // What the compiled matcher knows about the list *as a whole*: locations no request can
        // ever reach. The per-location checks above cannot see this -- it is the relation between
        // two entries that kills one of them.
        for warning in crate::router::unreachable_locations(&site.locations) {
            warnings.push(format!("{at} {warning}"));
        }
    }
    if let Some(auto) = &cfg.server.auto_tls {
        if auto_tls_sites == 0 {
            warnings.push(
                "server.auto_tls is configured, but no site sets `auto_tls: true`: nothing will be \
                 issued and no renewal will run"
                    .to_string(),
            );
        }
        if let Err(e) = auto.directory_url() {
            errors.push(format!("server.auto_tls: {e}"));
        }
        if auto.dir.as_os_str().is_empty() {
            errors.push("server.auto_tls: `dir` must name a directory".to_string());
        }
        if auto.renew_before.is_zero() {
            errors.push("server.auto_tls: `renew_before` must be greater than 0".to_string());
        } else if auto.renew_before > Duration::from_secs(45 * 86_400) {
            // Longer than the whole lifetime of a Let's Encrypt certificate: every sweep would
            // find every certificate "due", and the CA's rate limit would be the next thing to
            // complain.
            errors.push(format!(
                "server.auto_tls: `renew_before` {}s renews certificates that are newer than the \
                 lifetime the CA issues (90 days); use less than 45d",
                auto.renew_before.as_secs()
            ));
        }
        for c in &auto.contact {
            if !c.contains('@') {
                errors.push(format!(
                    "server.auto_tls: contact `{c}` is not an address (the `mailto:` prefix is \
                     added for you)"
                ));
            }
        }
        if let Some(root) = &auto.ca_root
            && let Err(e) = std::fs::read(root)
        {
            errors.push(format!(
                "server.auto_tls: `ca_root` {}: {e}",
                root.display()
            ));
        }
        if auto.dns01() {
            use std::os::unix::fs::PermissionsExt;
            match &auto.dns_command {
                None => errors.push(
                    "server.auto_tls: `challenge: dns01` needs `dns_command`: the program that \
                     writes the `_acme-challenge` TXT record"
                        .to_string(),
                ),
                Some(cmd) => {
                    // An absolute path, not one resolved against the file that names it: this is a
                    // program the process executes, and a service unit's WorkingDirectory is not
                    // something the operator is thinking about while editing a hook path.
                    if !cmd.is_absolute() {
                        errors.push(format!(
                            "server.auto_tls: `dns_command` {} must be an absolute path",
                            cmd.display()
                        ));
                    } else {
                        match std::fs::metadata(cmd) {
                            Err(e) => errors.push(format!(
                                "server.auto_tls: `dns_command` {}: {e}",
                                cmd.display()
                            )),
                            Ok(meta) if !meta.is_file() => errors.push(format!(
                                "server.auto_tls: `dns_command` {} is not a file",
                                cmd.display()
                            )),
                            Ok(meta) if meta.permissions().mode() & 0o111 == 0 => {
                                warnings.push(format!(
                                    "server.auto_tls: `dns_command` {} has no execute bit, every \
                                     order will fail to start",
                                    cmd.display()
                                ));
                            }
                            Ok(_) => {}
                        }
                    }
                }
            }
        }
    }

    if let Some(raw) = cfg.server.file_cache.as_deref()
        && let Err(e) = byte_size("server", "file_cache", raw)
    {
        errors.push(e);
    }
    if let Some(raw) = cfg.server.max_request_header_size.as_deref() {
        match byte_size("server", "max_request_header_size", raw) {
            Ok(bytes) if bytes < 1024 => errors.push(format!(
                "server: `max_request_header_size` must be at least 1024 bytes, `{raw}` is {bytes}"
            )),
            Ok(bytes) if bytes > MAX_REQUEST_HEADER_SIZE => errors.push(format!(
                "server: `max_request_header_size` `{raw}` is {bytes} bytes, above the {} bytes \
                 the per-connection header buffer is budgeted for",
                MAX_REQUEST_HEADER_SIZE
            )),
            Ok(_) => {}
            Err(e) => errors.push(e),
        }
    }
    if let Some(n) = cfg.server.max_request_headers {
        if n == 0 {
            errors.push(
                "server: `max_request_headers` must be at least 1; `0` would reject every request \
                 that carries a `Host`"
                    .to_string(),
            );
        } else if n > MAX_REQUEST_HEADERS {
            errors.push(format!(
                "server: `max_request_headers` {n} is above {MAX_REQUEST_HEADERS}, the field count \
                 the parser's slot budget is sized for"
            ));
        }
    }
    if let Some(n) = cfg.server.h2_max_concurrent_streams {
        if n == 0 {
            errors.push(
                "server: `h2_max_concurrent_streams` must be at least 1; `0` tells an HTTP/2 client \
                 to open no stream at all, so every h2 request on that connection would fail"
                    .to_string(),
            );
        } else if n > MAX_H2_MAX_CONCURRENT_STREAMS {
            errors.push(format!(
                "server: `h2_max_concurrent_streams` {n} is above {MAX_H2_MAX_CONCURRENT_STREAMS}; \
                 this cap times `max_request_header_size` is the header memory one connection may \
                 hold, so a large number here is a memory decision, not a throughput one"
            ));
        }
    }
    if let Err(e) = byte_size("server.cache", "max_bytes", &cfg.server.cache.max_bytes) {
        errors.push(e);
    }
    if let Err(e) = byte_size(
        "server.cache",
        "max_object_size",
        &cfg.server.cache.max_object_size,
    ) {
        errors.push(e);
    }
    // The disk backend creates what is missing, so only a path that is already there as something
    // else can be judged here: without this the operator learns about it at startup, from a
    // `create_dir_all` error that names a syscall rather than the key that asked for it.
    let cache_dir = cfg.server.cache.dir.trim();
    if !cache_dir.is_empty() {
        let path = std::path::Path::new(cache_dir);
        match path.metadata() {
            Ok(meta) if !meta.is_dir() => {
                errors.push(format!(
                    "server.cache: `dir` {} is not a directory",
                    path.display()
                ));
            }
            Ok(meta) if meta.permissions().readonly() => {
                warnings.push(format!(
                    "server.cache: `dir` {} is read-only, so nothing will ever be written to it",
                    path.display()
                ));
            }
            _ => {}
        }
        if parse_byte_size(&cfg.server.cache.max_bytes) == Ok(0) {
            warnings.push(format!(
                "server.cache: `dir` {} names a directory but `max_bytes` is 0, so the response \
                 cache is off and nothing will ever be written to it",
                path.display()
            ));
        }
    }
    if let (Ok(budget), Ok(object)) = (
        parse_byte_size(&cfg.server.cache.max_bytes),
        parse_byte_size(&cfg.server.cache.max_object_size),
    ) && object > budget
    {
        // Such an object cannot be admitted even into an empty store: the whole body is collected
        // first, then refused. The cap is the place to say so, not the miss path.
        errors.push(format!(
            "server.cache: `max_object_size` {} exceeds `max_bytes` {}, so no response of that \
             size can ever be stored",
            cfg.server.cache.max_object_size, cfg.server.cache.max_bytes
        ));
    }
    if let Some(admin) = &cfg.server.admin {
        // `unix:/path` is the other half of "nobody else can reach it": no port, no interface.
        let socket = admin.listen.strip_prefix("unix:");
        match socket {
            Some("") => {
                errors.push("server.admin: `listen` is `unix:` with no path behind it".into())
            }
            Some(_) => {}
            None => {
                if admin.listen.parse::<SocketAddr>().is_err() {
                    errors.push(format!(
                        "server.admin: `listen` must be a numeric IP:port or `unix:/path`, got `{}`",
                        admin.listen
                    ));
                } else if let Some(l) = cfg.listen.iter().find(|l| l.addr == admin.listen) {
                    // Two services on one port: pingora retries the bind for 30 s and then panics,
                    // long after start-up looked fine.
                    errors.push(format!(
                        "server.admin: `{}` is already bound by listen `{}`",
                        admin.listen, l.id
                    ));
                }
            }
        }
        // A public socket and a password nobody wrote. The process would generate a 24-character one
        // and print it on the console -- fine behind loopback, and a coin flip in front of the
        // internet, where anyone may send guesses to `POST /login` for as long as the port is up.
        // So: own the password, or keep the port local. `allow` narrows who gets an answer, but the
        // generated password is what every address it admits gets to guess at.
        if admin.password.is_none()
            && socket.is_none()
            && admin
                .listen
                .parse::<SocketAddr>()
                .is_ok_and(|a| !a.ip().is_loopback())
        {
            errors.push(format!(
                "server.admin: `listen` {} is not a loopback address and no `password` is written \
                 here, so this process would generate one; write `password`, or bind `127.0.0.1:{}` \
                 or a `unix:` socket",
                admin.listen,
                admin.listen.rsplit(':').next().unwrap_or("18080")
            ));
        }

        if socket.is_none()
            && admin
                .listen
                .parse::<SocketAddr>()
                .is_ok_and(|a| !a.ip().is_loopback())
        {
            warnings.push(
                "server.admin: non-loopback HTTP exposes credentials and management data; \
                restrict network access and use a trusted TLS proxy that cannot be bypassed"
                    .into(),
            );
        }
        if admin.audit_log.is_none() {
            warnings.push("server.admin: audit logging is disabled; configuration changes have no durable audit record".into());
        } else {
            warnings.push("server.admin: audit logging is fail-open; write failures are logged but do not prevent changes; monitor and archive the audit log externally".into());
        }
        if let Some(token) = &admin.metrics_token {
            if token.is_empty() {
                errors.push("server.admin: `metrics_token` must not be empty".into());
            } else if admin.password.as_ref() == Some(token) {
                errors.push(
                    "server.admin: `metrics_token` must differ from the admin password".into(),
                );
            } else if token.chars().count() < 12 {
                warnings.push("server.admin: `metrics_token` is shorter than 12 characters".into());
            }
        }
        for name in &admin.ready_upstreams {
            if !cfg.upstreams.contains_key(name) {
                errors.push(format!(
                    "server.admin: `ready_upstreams` names unknown upstream `{name}`"
                ));
            }
        }
        // The name goes into a start-up line, a `/whoami` string, and every audit row, and a login is
        // typed against it, so the shape is checked rather than tidied: a name with a space in it
        // reads as two names the moment it reaches a log.
        if !crate::account::valid_account(&admin.account) {
            errors.push(format!(
                "server.admin: `account` `{}` is not an account name; use 1-64 characters of \
                 `A-Za-z0-9._+-@`, no spaces",
                admin.account
            ));
        }
        if admin.password.as_deref().is_some_and(str::is_empty) {
            errors.push(
                "server.admin: `password` is empty; drop the key to have a random one generated at \
                 start-up"
                    .into(),
            );
        } else if let Some(password) = admin.password.as_deref() {
            // Counted in characters, both here and in the sentence: a hand-written password on a port
            // that can rewrite the whole configuration is worth a nudge, and eight Chinese characters
            // is eight characters even though it is 24 bytes. The generated one is 24.
            let chars = password.chars().count();
            if chars < 12 {
                warnings.push(format!(
                    "server.admin: `password` is only {chars} characters; a generated one is 24"
                ));
            }
        }
        // The page is a build-time thing: a binary built `--no-default-features` has no assets to
        // serve, and `ui: true` there is a switch pointing at nothing.
        #[cfg(not(feature = "ui"))]
        if admin.ui {
            warnings.push(
                "server.admin: `ui` is on, but this binary was built without the embedded page \
                 (cargo build --no-default-features); /ui/ will answer 404"
                    .into(),
            );
        }
        if let Some(allow) = &admin.allow {
            for entry in allow {
                if crate::access::parse_networks(entry).is_none() {
                    errors.push(format!(
                        "server.admin: `allow` entry `{entry}` is not an IP address, a CIDR block \
                         or `all`"
                    ));
                }
            }
            if allow.is_empty() {
                warnings.push(
                    "server.admin: `allow` is empty, so every request but `/healthz` is refused"
                        .into(),
                );
            }
            if socket.is_some() {
                warnings.push(
                    "server.admin: `allow` checks source addresses and a unix socket has none; \
                     the socket's own permissions are the access control"
                        .into(),
                );
            }
        }
        if socket.is_some() && !admin.real_ip_from.is_empty() {
            warnings.push("server.admin: `real_ip_from` is ignored for Unix sockets because they have no IP peer; forwarded identity and HTTPS claims cannot be authenticated".into());
        }
        for entry in &admin.real_ip_from {
            if crate::access::parse_networks(entry).is_none() {
                errors.push(format!(
                    "server.admin: `real_ip_from` entry `{entry}` is not an IP, a CIDR like \
                     10.0.0.0/8, or `all`"
                ));
            }
        }
        // Same as the listener's: not judged. `allow` reads the socket peer either way, so the only
        // thing a wide list can loosen here is the login throttle and the address in the log line.
    }
    for (name, u) in &cfg.upstreams {
        let Some(nu) = &u.next_upstream else { continue };
        for s in &nu.statuses {
            if !(400..=599).contains(s) {
                errors.push(format!(
                    "upstream `{name}`: `next_upstream.statuses` entry {s} must be 400..=599"
                ));
            }
        }
        if !nu.statuses.is_empty() && u.retries == 0 {
            warnings.push(format!(
                "upstream `{name}`: `next_upstream.statuses` has no effect with `retries: 0`"
            ));
        }
    }
}

/// The three gates a request passes on its way in: `access:`, `basic_auth:`, `limits:`. A site
/// writes them, and so may any one of its locations -- the same checks either way, which is why
/// they live in one function rather than in two copies that drift apart.
fn validate_gates(
    at: &str,
    access: &[AccessRule],
    basic_auth: Option<&BasicAuthConfig>,
    limits: &Option<LimitsConfig>,
    errors: &mut Vec<String>,
) {
    for rule in access {
        let value: &str = match (&rule.allow, &rule.deny) {
            (Some(v), None) | (None, Some(v)) => v,
            _ => {
                errors.push(format!(
                    "{at}: each `access` entry needs exactly one of `allow` or `deny`"
                ));
                continue;
            }
        };
        // The same parser the ACL compiler uses, so a value that reaches the ACL is one this
        // check already agreed about -- a second spelling of the rule here would only drift.
        if crate::access::parse_networks(value).is_none() {
            errors.push(format!(
                "{at}: `access` value `{value}` is not an IP, a CIDR like 10.0.0.0/8, or `all`"
            ));
        }
    }
    if let Some(auth) = basic_auth {
        if auth.realm.trim().is_empty() {
            errors.push(format!("{at}: `basic_auth.realm` is required"));
        } else if auth
            .realm
            .chars()
            .any(|ch| (ch.is_ascii_control() && ch != '\t') || ch == '\u{7f}')
        {
            // The realm goes out verbatim inside `WWW-Authenticate`; a control character
            // (a YAML block scalar will do it) makes the header illegal and the challenge
            // would simply vanish from every 401.
            errors.push(format!(
                "{at}: `basic_auth.realm` must not contain control characters"
            ));
        }
        if auth.file.as_os_str().is_empty() || !auth.file.exists() {
            errors.push(format!(
                "{at}: `basic_auth.file` not found: {}",
                auth.file.display()
            ));
        }
    }
    if let Some(limits) = limits {
        validate_limits(limits, at, errors);
    }
}

fn validate_limits(limits: &LimitsConfig, at: &str, errors: &mut Vec<String>) {
    if let Some(rate) = limits.rate
        && rate == 0
    {
        errors.push(format!("{at}: `limits.rate` must be >= 1"));
    }
    if let Some(concurrent) = limits.concurrent
        && concurrent == 0
    {
        errors.push(format!("{at}: `limits.concurrent` must be >= 1"));
    }
    if let Some(status) = limits.status
        && !(400..=599).contains(&status)
    {
        errors.push(format!(
            "{at}: `limits.status` must be 400..=599, got {status}"
        ));
    }
    if limits.rate.is_none() && limits.concurrent.is_none() {
        errors.push(format!(
            "{at}: `limits` needs at least one of `rate` or `concurrent`"
        ));
    }
}

/// Whether this warning has not been said yet in this process.
///
/// A configuration nobody changed says the same sentences on every apply and every reload, and the
/// repeat carries no new fact: measured on a production box, `audit logging is fail-open` appeared
/// 210 times in 48 hours while nothing about the audit log changed, and `no certificate for <name>`
/// 11 times for a name whose certificate was being ordered the whole time. The one thing given up is
/// that a warning which was fixed and then came back is not said again -- so the first occurrence is
/// the one to act on, and `check` on a fresh process always says everything.
fn first_saying(warning: &str) -> bool {
    static SAID: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let said = SAID.get_or_init(Default::default);
    let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
    // Bounded by the number of distinct sentences this program can produce, which is a constant.
    said.insert(warning.to_string())
}

/// Set by the CLI commands that take over the terminal: see [`say_warnings_on_stdout`].
static WARNINGS_ON_STDOUT: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Say this process's load-time warnings on stdout instead of the log.
///
/// The daemon's stderr *is* the journal under systemd, so a second short-lived process that logs
/// the same sentences -- `check` before it starts, `reload` beside it -- files a duplicate of
/// every warning. Those commands have stdout to speak on, so they hand the warnings there and
/// leave the log to one voice.
pub fn say_warnings_on_stdout() {
    let _ = WARNINGS_ON_STDOUT.set(());
}

fn warnings_on_stdout() -> bool {
    WARNINGS_ON_STDOUT.get().is_some()
}

fn or_unknown(s: &str) -> &str {
    if s.is_empty() { "<unnamed>" } else { s }
}

fn entry_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// 这个目录现在能不能写:建一个文件再删掉。除此之外没有别的办法 —— `Permissions::readonly()`
/// 只看写位,看不出「属主是 root 而进程跑在 `User=orbweb`」,也看不出只读挂载。
///
/// 返回操作系统给的原因(`None` = 能写)。它测的是**当前这个用户**:root 手跑 `check` 通过,
/// 不代表跑在 `User=orbweb` 下的服务写得进去。
pub fn write_probe_error(entry: &Path) -> Option<String> {
    let dir = entry_dir(entry);
    let probe = dir.join(format!(".orbweb-writable.{}", std::process::id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            None
        }
        Err(e) => Some(format!("cannot be written ({e})")),
    }
}

fn absolutize(path: &Path, base: Option<&Path>) -> PathBuf {
    if path.is_absolute() || base.is_none() {
        return path.to_path_buf();
    }
    base.unwrap().join(path)
}

/// Expand an `include` entry: a directory contributes its `*.yaml`/`*.yml` files in
/// sorted order, a file contributes itself. The watcher expands the same entries for the same
/// answer: what appears here is what a reload would pick up, extension filter included.
pub(crate) fn expand_include(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let meta = fs::metadata(path)?;
    if !meta.is_dir() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files: Vec<PathBuf> = fs::read_dir(path)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "yaml" || e == "yml")
        })
        .collect();
    files.sort();
    Ok(files)
}

/// The one header-name rule: whatever `http::HeaderName` can hold, which is the RFC 7230 token
/// charset (`!#$%&'*+-.^_`|~`, digits, letters -- no space) up to the type's own length limit.
/// Asking the type the request path hands the name to is the point: a character class written here
/// by hand is a second rule that can only drift from the one the wire enforces, and a drift in the
/// strict direction turns a name the header layer would have taken into a rejected configuration.
/// A leading `:` is already refused by the type -- `HeaderName` keeps pseudo-header names in a
/// table of their own, so `:method` is not a field name it will hold -- which is the answer a
/// `:method:` typo in `headers:` needs.
///
/// The two messages that report it (`cache.vary` and the header loops) name the common subset of
/// characters, which is what an operator actually needs; the accepted set is the one above.
fn valid_header_name(name: &str) -> bool {
    http::HeaderName::from_bytes(name.as_bytes()).is_ok()
}

/// A name a certificate can be issued for. A `~` regex names a set of hosts, not a
/// subjectAltName, so never; a wildcard is a real name a certificate can carry, it just cannot be
/// proven over port 80, so it counts only under DNS-01. [`validate_auto_tls`] refuses a site with
/// no such name and `acme::build_plan` keeps it out of every order; both ask this.
pub(crate) fn issuable_name(name: &str, dns01: bool) -> bool {
    !name.starts_with('~') && (!name.starts_with("*.") || dns01)
}

/// DNS name used for certificate verification and SNI (not a wildcard or IP literal).
fn valid_tls_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    !name.is_empty()
        && name.len() <= 253
        && name.parse::<std::net::IpAddr>().is_err()
        && name.split('.').all(|label| {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 63
                && bytes[0].is_ascii_alphanumeric()
                && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        })
}

fn valid_host_value(host: &str) -> bool {
    !host.is_empty()
        && host.len() < 254
        && !host.contains(char::is_whitespace)
        && !host.contains(['\r', '\n', '/'])
        // Reject what the header layer would reject at request time (a non-ASCII byte from a
        // paste, for instance), so the failure is here and not a silently dropped rewrite.
        && http::HeaderValue::from_str(host).is_ok()
}

#[cfg(test)]
mod tests {
    /// `server.max_request_header_size` is a byte size like the others, and its range is judged
    /// where it is written: 512 bytes would refuse every real request, and 16 MiB is a buffer per
    /// connection nobody sat down to budget.
    #[test]
    fn the_header_limit_is_parsed_and_bounded() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("orbweb-hdrlimit-{nonce}"));
        fs::create_dir_all(&dir).expect("temp dir");
        let entry = dir.join("orbweb.yaml");
        let head = "\
listen:
  - id: web
    addr: 127.0.0.1:18080
sites:
  - name: t
    listen: [web]
    server_names: [t.test]
    locations:
      - path: /
        return:
          status: 200
";
        let write = |extra: &str| {
            fs::write(&entry, format!("{head}{extra}")).expect("write entry file");
        };

        write("server:\n  max_request_header_size: 16k\n");
        let cfg = Config::load(&entry).expect("16k is a legal limit");
        assert_eq!(cfg.max_request_header_size(), 16 * 1024);

        // 没写就是 1 MiB —— 与 vendored 解析器原先写死的数一致,不写等于不改行为。
        write("");
        let cfg = Config::load(&entry).expect("an unwritten limit loads");
        assert_eq!(
            cfg.max_request_header_size(),
            DEFAULT_MAX_REQUEST_HEADER_SIZE,
            "默认必须正好是原先那个数"
        );

        write("server:\n  max_request_header_size: 512\n");
        let errors = Config::load(&entry).expect_err("512 bytes would refuse every request");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("max_request_header_size") && e.contains("at least 1024")),
            "{errors:?}"
        );

        write("server:\n  max_request_header_size: 16m\n");
        let errors = Config::load(&entry).expect_err("16 MiB is past the buffer budget");
        assert!(errors.iter().any(|e| e.contains("budgeted")), "{errors:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The field-count limit beside the byte one: the default has to be the boundary the vendored
    /// parser already enforces (writing nothing must not change what a client can send), and both
    /// ends of the range have to be refused with a sentence that names the key.
    #[test]
    fn the_header_count_limit_is_parsed_and_bounded() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("orbweb-hdrcount-{nonce}"));
        fs::create_dir_all(&dir).expect("temp dir");
        let entry = dir.join("orbweb.yaml");
        let head = "\
listen:
  - id: web
    addr: 127.0.0.1:18081
sites:
  - name: t
    listen: [web]
    server_names: [t.test]
    locations:
      - path: /
        return:
          status: 200
";
        let write = |extra: &str| {
            fs::write(&entry, format!("{head}{extra}")).expect("write entry file");
        };

        write("server:\n  max_request_headers: 100\n");
        let cfg = Config::load(&entry).expect("100 fields is a legal limit");
        assert_eq!(cfg.max_request_headers(), 100);

        // 没写就是 256 —— 与 vendored 解析器的槽位数一致,实测 256 个字段过得去、257 个通不过,
        // 所以「不写」必须等于「不改边界」,改的只是由谁来答(431 + 访问行,而不是解析器的 400)。
        write("");
        let cfg = Config::load(&entry).expect("an unwritten count loads");
        assert_eq!(
            cfg.max_request_headers(),
            DEFAULT_MAX_REQUEST_HEADERS,
            "默认必须正好是今天过得去的那个数"
        );

        write("server:\n  max_request_headers: 0\n");
        let errors = Config::load(&entry).expect_err("`0` would refuse every request");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("max_request_headers") && e.contains("at least 1")),
            "{errors:?}"
        );

        write("server:\n  max_request_headers: 5000\n");
        let errors = Config::load(&entry).expect_err("5000 is past the slot budget");
        assert!(
            errors.iter().any(|e| e.contains("field count")),
            "{errors:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// `server.h2_max_concurrent_streams`:不写必须正好是今天广播出去的那个数(不写 = SETTINGS 一字
    /// 不改),`0` 要报错(那是告诉 h2 客户端「一条流也别开」,整条连接的 h2 请求全废),超过预算要
    /// 报错 —— 这个数 × `max_request_header_size` 就是一条连接能占住的头内存,不是走个形式。
    #[test]
    fn the_h2_stream_cap_defaults_to_what_the_wire_already_advertises() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("orbweb-h2streams-{nonce}"));
        fs::create_dir_all(&dir).expect("temp dir");
        let entry = dir.join("orbweb.yaml");
        let head = "\
listen:
  - id: web
    addr: 127.0.0.1:18081
sites:
  - name: t
    listen: [web]
    server_names: [t.test]
    locations:
      - path: /
        return:
          status: 200
";
        let write = |extra: &str| {
            fs::write(&entry, format!("{head}{extra}")).expect("write entry file");
        };

        write("server:\n  h2_max_concurrent_streams: 32\n");
        let cfg = Config::load(&entry).expect("32 streams is a legal cap");
        assert_eq!(cfg.h2_max_concurrent_streams(), 32);

        write("");
        let cfg = Config::load(&entry).expect("an unwritten cap loads");
        assert_eq!(
            cfg.h2_max_concurrent_streams(),
            DEFAULT_H2_MAX_CONCURRENT_STREAMS,
            "不写必须正好是 pingora 现在广播的那个数"
        );

        write("server:\n  h2_max_concurrent_streams: 0\n");
        let errors = Config::load(&entry).expect_err("`0` would let no stream open at all");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("h2_max_concurrent_streams") && e.contains("at least 1")),
            "{errors:?}"
        );

        write("server:\n  h2_max_concurrent_streams: 5000\n");
        let errors = Config::load(&entry).expect_err("5000 streams is past the memory budget");
        assert!(
            errors.iter().any(|e| e.contains("header memory")),
            "{errors:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// `server.unknown_host_action` 三个取值都要写得出来,不写就是现状。拼错必须当场报错:这一项
    /// 决定「没配到的名字怎么答」,拼错一个字母若静默退回默认,线上就是把访客悄悄送进兜底站点。
    #[test]
    fn the_unknown_host_action_reads_three_ways_and_rejects_the_rest() {
        let parse = |raw: &str| serde_yaml_ng::from_str::<ServerConfig>(raw);
        assert_eq!(
            parse("").unwrap().unknown_host_action,
            UnknownHostAction::DefaultSite,
            "不写等于不改现状"
        );
        for (raw, want) in [
            (
                "unknown_host_action: default_site\n",
                UnknownHostAction::DefaultSite,
            ),
            ("unknown_host_action: reject\n", UnknownHostAction::Reject),
            (
                "unknown_host_action: redirect_https\n",
                UnknownHostAction::RedirectHttps,
            ),
        ] {
            assert_eq!(parse(raw).unwrap().unknown_host_action, want, "{raw}");
        }
        // 拼错要报错,而且报错里要列得出能写什么。
        let err = parse("unknown_host_action: redirect\n")
            .expect_err("`redirect` is not one of the three")
            .to_string();
        assert!(
            err.contains("redirect_https") && err.contains("reject"),
            "{err}"
        );
    }

    /// `fallback_scope` 两个取值都写得出来,不写 = `None`(等价默认那一档 `routes`)。拼错必须当场
    /// 报错:这一项决定「缺掉的资源文件是 404 还是外壳」,拼错一个字母若静默退回默认,线上就是
    /// 缺文件悄悄 200 —— 正是这一格要修掉的行为。
    #[test]
    fn the_fallback_scope_reads_two_ways_and_rejects_the_rest() {
        let parse = |raw: &str| serde_yaml_ng::from_str::<LocationConfig>(raw);
        assert_eq!(
            parse("path: /\n").unwrap().fallback_scope,
            None,
            "不写等于默认那一档"
        );
        assert!(
            FallbackScope::default().routes_only(),
            "默认必须是 routes:现网那两条 `fallback: /index.html` 不改配置就要拿到新行为"
        );
        assert!(
            parse("path: /\nfallback_scope: routes\n")
                .unwrap()
                .fallback_scope
                .expect("routes")
                .routes_only(),
            "routes 是资源缺了 404"
        );
        assert!(
            !parse("path: /\nfallback_scope: all\n")
                .unwrap()
                .fallback_scope
                .expect("all")
                .routes_only(),
            "all 是旧的 try_files:任何 miss 都吃外壳"
        );
        let err = parse("path: /\nfallback_scope: asset\n")
            .expect_err("`asset` is not one of the two")
            .to_string();
        assert!(err.contains("routes") && err.contains("all"), "{err}");
    }

    #[test]
    fn a_warning_is_said_once_per_process() {
        let first = "unique sentence 3f9a for this test";
        assert!(first_saying(first), "the first saying is said");
        assert!(!first_saying(first), "the second saying is not");
        assert!(first_saying("a different sentence 7c21"));
    }

    use super::*;

    fn cfg(total: usize, listen: &[(&str, Option<usize>)]) -> Config {
        Config {
            path: PathBuf::from("/tmp/orbweb-test.yaml"),
            server: ServerConfig {
                threads: total,
                ..ServerConfig::default()
            },
            listen: listen
                .iter()
                .map(|(id, threads)| ListenConfig {
                    id: (*id).to_string(),
                    threads: *threads,
                    ..Default::default()
                })
                .collect(),
            upstreams: BTreeMap::new(),
            sites: Vec::new(),
            files: Vec::new(),
            includes: Vec::new(),
            mime: MimeTable::builtin_arc(),
        }
    }

    #[test]
    fn snapshot_resource_mapping_precedes_validation() {
        let dir = std::env::temp_dir().join(format!("orbweb-mapped-config-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("config.yaml");
        let cert = dir.join("snapshot-cert.pem");
        let key = dir.join("snapshot-key.pem");
        let ca = dir.join("snapshot-ca.pem");
        let original_ca = dir.join("missing-ca.pem");
        fs::write(&cert, "snapshot cert").unwrap();
        fs::write(&key, "snapshot key").unwrap();
        fs::write(&ca, "different disk contents").unwrap();
        let yaml = format!(
            "server:\n  mime_types: ''\nlisten:\n  - id: web\n    addr: 127.0.0.1:8080\n    tls:\n      cert: {}\n      key: {}\nupstreams:\n  backend:\n    servers: ['127.0.0.1:9000']\n    tls: true\n    sni: upstream.example.test\n    ca_file: {}\nsites:\n  - name: site\n    listen: [web]\n    server_names: [example.test]\n    locations:\n      - path: /\n        upstream: backend\n",
            dir.join("missing-cert.pem").display(),
            dir.join("missing-key.pem").display(),
            original_ca.display()
        );
        let read = |path: &Path| {
            if path == entry.as_path() {
                Ok(yaml.clone())
            } else if path == original_ca.as_path() {
                Ok("captured CA".into())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not in snapshot",
                ))
            }
        };
        assert!(Config::load_with(&entry, &read).is_err());
        let loaded = Config::load_with_mapped(&entry, &read, &|cfg| {
            let tls = cfg.listen[0].tls.as_mut().unwrap();
            assert_eq!(tls.cert, dir.join("missing-cert.pem"));
            assert_eq!(tls.key, dir.join("missing-key.pem"));
            tls.cert = cert.clone();
            tls.key = key.clone();
            let upstream = cfg.upstreams.get_mut("backend").unwrap();
            assert_eq!(upstream.ca_file.as_ref(), Some(&original_ca));
            assert_eq!(upstream.ca_pem.as_deref(), Some("captured CA"));
            upstream.ca_file = Some(ca.clone());
            Ok(())
        })
        .expect("mapped snapshot resources are validated instead of deleted originals");
        assert_eq!(loaded.listen[0].tls.as_ref().unwrap().cert, cert);
        assert_eq!(
            loaded.upstreams["backend"].ca_pem.as_deref(),
            Some("captured CA")
        );
        assert_eq!(
            Config::load_with_mapped(&entry, &read, &|_| Err(vec!["manifest mismatch".into()]))
                .unwrap_err(),
            vec!["manifest mismatch"]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mime_table_is_read_from_the_configuration_snapshot() {
        let entry = std::env::temp_dir().join("orbweb-mime-snapshot-test.yaml");
        let mime = entry
            .parent()
            .unwrap()
            .join("orbweb-virtual-snapshot.types");
        let yaml = "server:\n  mime_types: orbweb-virtual-snapshot.types\n\
listen:\n  - id: web\n    addr: 127.0.0.1:8080\n\
sites:\n  - name: site\n    listen: [web]\n    server_names: [example.test]\n    locations:\n      - path: /\n        return: 200\n";
        let load = |present: bool| {
            Config::load_with(&entry, &|path| {
                if path == entry.as_path() {
                    return Ok(yaml.to_string());
                }
                if path == mime.as_path() && present {
                    return Ok("application/x-snapshot snapshot;\n".to_string());
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "not in snapshot",
                ))
            })
        };
        let config = load(true).expect("MIME data came from the snapshot reader");
        assert_eq!(
            config.mime.content_type(Path::new("x.snapshot")),
            "application/x-snapshot"
        );
        assert_eq!(config.mime.origin.as_deref(), Some(mime.as_path()));
        assert!(
            load(false).is_err(),
            "a missing explicitly configured MIME file must fail"
        );
    }

    #[test]
    fn security_defaults_and_proxy_warnings() {
        let admin = AdminConfig::default();
        assert_eq!(admin.listen, "127.0.0.1:18080");
        assert!(admin.real_ip_from.is_empty());
        assert!(UpstreamConfig::default().verify_cert);
        assert!(valid_tls_name("upstream.example.test"));
        for invalid in [
            "",
            "127.0.0.1",
            "*.example.test",
            "bad name",
            "bad/name",
            "-bad.test",
        ] {
            assert!(!valid_tls_name(invalid), "{invalid}");
        }
    }

    /// 站点证书的相对路径要和 `listen[].tls` 一样,按「写它的那个文件」解析。以前只有监听口那一侧
    /// 被 absolutize,站点那一侧按进程当前目录解析 —— 同一份配置里两种基准,生产上证书都写绝对路径
    /// 所以看不出来,但 `conf/full-example.yaml` 里同一张文件的两种写法就能差出一个 CWD。
    #[test]
    fn a_site_certificate_resolves_against_the_file_that_names_it() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("orbweb-site-tls-{nonce}"));
        fs::create_dir_all(&dir).expect("temp dir");
        let entry = dir.join("orbweb.yaml");
        fs::write(
            &entry,
            "listen:
  - id: web
    addr: 127.0.0.1:18080
sites:
  - name: t
    listen: [web]
    server_names: [t.test]
    tls:
      cert: certs/t.test.crt
      key: certs/t.test.key
    locations:
      - path: /
        return:
          status: 200
",
        )
        .expect("write entry file");
        let cfg = Config::load(&entry).expect("the site loads");
        let tls = cfg.sites[0].tls.as_ref().expect("the site has tls");
        assert_eq!(
            tls.cert,
            dir.join("certs/t.test.crt"),
            "the cert resolves against the file that names it: {}",
            tls.cert.display()
        );
        assert_eq!(tls.key, dir.join("certs/t.test.key"));
        fs::remove_dir_all(&dir).expect("clean up");
    }

    /// 类型表最容易被改坏,而它不在 YAML 里:这一条把「指了哪张表、表写坏了、路径写错了、写了空串」
    /// 四种情况各自会得到什么钉住。
    #[test]
    fn the_mime_table_a_config_names_is_the_one_the_sites_get() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("orbweb-mime-{nonce}"));
        fs::create_dir_all(&dir).expect("temp dir");
        let entry = dir.join("orbweb.yaml");
        let table = dir.join("mine.types");
        let head = "\
listen:
  - id: web
    addr: 127.0.0.1:18080
sites:
  - name: t
    listen: [web]
    server_names: [t.test]
    locations:
      - path: /
        return:
          status: 200
";
        let write = |entry_text: &str| {
            fs::write(&entry, format!("{head}{entry_text}")).expect("write entry file");
        };

        // 指到自己那份:站点拿到的就是它,连它没写的扩展名也一并按默认类型发。
        fs::write(&table, "text/plain txt;\n").expect("write table");
        write(&format!("server:\n  mime_types: {}\n", table.display()));
        let cfg = Config::load(&entry).expect("the named table loads");
        assert_eq!(cfg.mime.content_type(Path::new("a.txt")), "text/plain");
        assert_eq!(
            cfg.mime.content_type(Path::new("a.html")),
            crate::mime::DEFAULT_TYPE
        );
        assert_eq!(cfg.mime.origin.as_deref(), Some(table.as_path()));

        // 空串 = 只用编进来的那份,一声不吭。
        write("server:\n  mime_types: \"\"\n");
        let cfg = Config::load(&entry).expect("an empty path means the built-in table");
        assert!(cfg.mime.origin.is_none());

        // 自己指的路径不存在 = 配置错误。「写了路径却读了另一张表」正是最不好查的那种没生效。
        write("server:\n  mime_types: does-not-exist.types\n");
        let errors = Config::load(&entry).expect_err("a named table that is not there fails");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("mime_types") && e.contains("does not exist")),
            "{errors:?}"
        );

        // 表里有行写坏了 = 配置错误,并且报出行号。
        fs::write(&table, "text/css css\n").expect("write broken table");
        write(&format!("server:\n  mime_types: {}\n", table.display()));
        let errors = Config::load(&entry).expect_err("a broken table fails the load");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("mine.types:1: missing `;`")),
            "{errors:?}"
        );

        // 什么都没写:默认那个文件在就读它,不在就用编进来的那份 —— 两种都算通过,但绝不会是别的。
        write("server:\n  threads: 2\n");
        let cfg = Config::load(&entry).expect("an unwritten mime_types loads");
        assert!(
            cfg.mime.origin.is_none()
                || cfg.mime.origin.as_deref() == Some(Path::new(DEFAULT_MIME_TYPES)),
            "{:?}",
            cfg.mime.origin
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unwritten_threads_key_splits_the_budget() {
        assert_eq!(
            cfg(4, &[("a", None), ("b", None)]).worker_shares(),
            vec![2, 2]
        );
        // The remainder goes to the first listeners, and nobody is left with zero.
        assert_eq!(
            cfg(4, &[("a", None), ("b", None), ("c", None)]).worker_shares(),
            vec![2, 1, 1]
        );
        assert_eq!(
            cfg(1, &[("a", None), ("b", None)]).worker_shares(),
            vec![1, 1]
        );
    }

    /// The shape this exists for: a `:80` that only answers `redirect_https` takes one thread and
    /// leaves the rest of the budget to the `:443` that carries the traffic.
    #[test]
    fn an_explicit_share_is_subtracted_before_the_rest_is_split() {
        assert_eq!(
            cfg(6, &[("plain", Some(1)), ("tls", None)]).worker_shares(),
            vec![1, 5]
        );
        assert_eq!(
            cfg(4, &[("a", Some(1)), ("b", None), ("c", None)]).worker_shares(),
            vec![1, 2, 1]
        );
    }

    #[test]
    fn explicit_values_overshoot_the_budget_rather_than_starving_a_listener() {
        assert_eq!(
            cfg(2, &[("a", Some(8)), ("b", None)]).worker_shares(),
            vec![8, 1]
        );
        assert_eq!(
            cfg(2, &[("a", Some(1)), ("b", Some(1))]).worker_shares(),
            vec![1, 1]
        );
    }

    #[test]
    fn no_listeners_needs_no_threads() {
        assert!(cfg(4, &[]).worker_shares().is_empty());
    }

    /// 一份只含一个 `ai_proxy` location 的配置,`extra` 是那个 location 上多出来的几行。
    fn ai_cfg(extra: &str) -> Result<Config, Vec<String>> {
        let yaml = format!(
            "listen:\n  - id: web\n    addr: 127.0.0.1:18081\nsites:\n  - name: ai\n    \
             server_names: [ai.test]\n    listen: [web]\n    locations:\n      - path: /v1/\n{extra}"
        );
        let entry = PathBuf::from("/tmp/orbweb-ai-test.yaml");
        Config::load_with(&entry, &|path: &Path| {
            if path == entry.as_path() {
                Ok(yaml.clone())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "nothing else is included",
                ))
            }
        })
    }

    const AI_BLOCK: &str = "        ai_proxy:\n          base_url: https://api.example.test/v1\n";

    #[test]
    fn an_ai_location_gets_a_pool_built_from_its_base_url() {
        let cfg = ai_cfg(AI_BLOCK).expect("the configuration loads");
        let name = "ai#ai#0";
        let pool = cfg.upstreams.get(name).expect("the pool is synthesized");
        assert_eq!(pool.servers[0].addr(), "api.example.test:443");
        assert!(pool.tls, "https 的 base_url 就走 TLS");
        assert!(pool.verify_cert, "凭据只交给名字对得上的主机");
        assert_eq!(pool.sni.as_deref(), Some("api.example.test"));
        assert_eq!(pool.retries, 0, "一次已经计费的请求不能被自动重放");
        assert!(pool.health_check.is_none(), "供应商没有 /healthz 可探");
        assert_eq!(
            cfg.sites[0].locations[0].upstream.as_deref(),
            Some(name),
            "location 指到这个内部上游组"
        );
    }

    #[test]
    fn a_half_key_pair_is_refused_by_name() {
        let errors = ai_cfg(&format!(
            "{AI_BLOCK}          upstream_api_key_env: ONLY_THE_UPSTREAM_ONE\n"
        ))
        .expect_err("one key field alone is neither replacement nor passthrough");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("upstream_api_key_env") && e.contains("client_api_key_env")),
            "{errors:#?}"
        );
    }

    #[test]
    fn a_key_env_named_like_a_shell_expansion_is_an_error() {
        // 写成 `${FOO}` 的结果是运行时永远读不到值,而替换模式读不到值要拒绝启动 ——
        // 一个不可能存在的变量名等于把这台机器锁死,还只说「变量没设置」。
        let errors = ai_cfg(
            "        ai_proxy:\n          base_url: https://api.example.test/v1\n          \
             upstream_api_key_env: ${OPENAI_API_KEY}\n          client_api_key_env: OPENAI_CLIENT\n",
        )
        .expect_err("not a variable name");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("environment variable name")),
            "{errors:#?}"
        );
    }

    #[test]
    fn a_broken_base_url_is_named_and_no_pool_is_invented() {
        let errors =
            ai_cfg("        ai_proxy:\n          base_url: https://api.example.test/v1?model=x\n")
                .expect_err("a query belongs to the client request");
        assert!(errors.iter().any(|e| e.contains("query")), "{errors:#?}");
        assert!(
            !errors
                .iter()
                .any(|e| e.contains("is required") || e.contains("unknown upstream")),
            "base_url 写坏时不该再补一条「这个 location 缺动作」: {errors:#?}"
        );
    }

    #[test]
    fn ai_proxy_and_upstream_are_the_same_slot() {
        let errors = ai_cfg(&format!("        upstream: declared_pool\n{AI_BLOCK}"))
            .expect_err("two upstreams for one location");
        assert!(
            errors.iter().any(|e| e.contains("drop the `upstream` key")),
            "{errors:#?}"
        );
    }

    #[test]
    fn cache_and_compression_on_an_ai_location_are_refused() {
        let errors = ai_cfg(&format!(
            "{AI_BLOCK}        gzip: true\n        cache: true\n"
        ))
        .expect_err("both would break a stream");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("`cache` on an AI endpoint")),
            "{errors:#?}"
        );
        assert!(
            errors.iter().any(|e| e.contains("text/event-stream")),
            "{errors:#?}"
        );
    }

    #[test]
    fn a_missing_key_env_warns_at_check_and_refuses_at_start() {
        let var = "ORBWEB_TEST_UNSET_KEY_9F3C";
        assert!(
            std::env::var_os(var).is_none(),
            "这一条依赖环境里没有 {var}"
        );
        let cfg = ai_cfg(
            "        ai_proxy:\n          base_url: http://ai.internal.test:9999/v1\n          \
             upstream_api_key_env: ORBWEB_TEST_UNSET_KEY_9F3C\n          client_api_key_env: ORBWEB_TEST_UNSET_KEY_9F3C\n",
        )
        .expect("预检不读进程环境,所以它要过");
        let Report { errors, warnings } = cfg.validate();
        assert!(errors.is_empty(), "{errors:#?}");
        assert!(
            warnings.iter().any(|w| w.contains(var)),
            "check 要把它点出来: {warnings:#?}"
        );
        // 启动路径按同一份名单拒绝(`src/main.rs` 的 cmd_run)。
        assert!(
            cfg.ai_key_env_missing()
                .iter()
                .any(|m| m.contains(var) && m.contains("location #0")),
            "{:?}",
            cfg.ai_key_env_missing()
        );
    }

    #[test]
    fn h2_on_a_plaintext_backend_is_h2c_and_says_so() {
        // 走真正的加载路径而不是手搓结构体:三格后端要一起过预检,手搓的 Config 会先撞在
        // 「没有 sites」「addr 不是数字地址」上,那条断言就成了在测夹具。
        let yaml = "listen:\n  - id: web\n    addr: 127.0.0.1:18099\nupstreams:\n  \
                    plain-h2c:\n    servers: ['127.0.0.1:9100']\n    h2: true\n  \
                    plain-h1:\n    servers: ['127.0.0.1:9100']\n  \
                    tls-h2:\n    servers: ['127.0.0.1:9101']\n    tls: true\n    \
                    sni: backend.example.test\n    h2: true\n\
                    sites:\n  - name: s\n    server_names: [s.test]\n    listen: [web]\n    \
                    locations:\n      - path: /\n        upstream: plain-h1\n";
        let entry = PathBuf::from("/tmp/orbweb-h2c-test.yaml");
        let c = Config::load_with(&entry, &|path: &Path| {
            if path == entry.as_path() {
                Ok(yaml.to_string())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "nothing else is included",
                ))
            }
        })
        .expect("三份后端的配置要过预检");
        let Report { errors, warnings } = c.validate();
        assert!(errors.is_empty(), "{errors:#?}");
        let named = |name: &str| {
            warnings
                .iter()
                .any(|w| w.contains(name) && w.contains("h2c"))
        };
        assert!(
            named("plain-h2c"),
            "明文 + h2 要把 h2c、无退路、后端不可信这三件事说出来: {warnings:#?}"
        );
        assert!(
            !named("plain-h1"),
            "没开 h2 的后端不该被点名: {warnings:#?}"
        );
        assert!(
            !named("tls-h2"),
            "TLS + h2 是协商出来的,不是预置知识,不该吃这条告警: {warnings:#?}"
        );
    }

    /// `listen[].tls.client_auth` 的两条口径:要客户端证书就必须说要信谁(没有 trust store,每一个
    /// 握手都验不过,而现场看到的是「全站握手失败」,访问行里一条都查不到);反过来写了 bundle 却把
    /// 模式留在 `off` 是一份谁都不会想要的哑配置,值得单独点一句。
    #[test]
    fn 要客户端证书就得说要信谁() {
        let dir = std::env::temp_dir().join(format!("orbweb-clientauth-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for name in ["cert.pem", "key.pem", "ca.pem"] {
            fs::write(dir.join(name), "placeholder").unwrap();
        }
        let check = |tls_extra: &str| -> (Vec<String>, Vec<String>, Option<Config>) {
            let yaml = format!(
                r#"listen:
  - id: web
    addr: 127.0.0.1:8080
    tls:
      cert: {dir}/cert.pem
      key: {dir}/key.pem
{extra}
sites:
  - name: s
    server_names: [s.test]
    listen: [web]
    locations:
      - path: /
        return: {{status: 200, body: ok}}
"#,
                dir = dir.display(),
                extra = tls_extra
            );
            let entry = dir.join("orbweb.yaml");
            fs::write(&entry, yaml).unwrap();
            match Config::load(&entry) {
                Ok(cfg) => {
                    let Report { errors, warnings } = cfg.validate();
                    (errors, warnings, Some(cfg))
                }
                Err(errors) => (errors, Vec::new(), None),
            }
        };

        // 没 bundle:两种要证书的模式都必须是 error,并且点名那一把键。
        for mode in ["optional", "required"] {
            let (errors, _, _) = check(&format!("      client_auth: {mode}\n"));
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains("client_auth") && e.contains("client_ca")),
                "`client_auth: {mode}` 少了 bundle 必须报错并点名两把键: {errors:#?}"
            );
        }

        // 有 bundle:两档都过,而且解析成对应的那一档。
        for (mode, want) in [
            ("optional", ClientAuth::Optional),
            ("required", ClientAuth::Required),
        ] {
            let (errors, warnings, cfg) = check(&format!(
                "      client_auth: {mode}\n      client_ca: {}/ca.pem\n",
                dir.display()
            ));
            assert!(
                errors.is_empty(),
                "{mode} 带 bundle 不该有 error: {errors:#?}"
            );
            assert!(
                warnings.is_empty(),
                "{mode} 带 bundle 不该有 warn: {warnings:#?}"
            );
            let loaded = cfg.expect("配置要能读出来");
            let tls = loaded.listen[0].tls.as_ref().unwrap();
            assert_eq!(tls.client_auth, want, "`client_auth: {mode}` 读错了档");
        }

        // 缺文件:点名文件,而不是等握手现场去发现。
        let (errors, _, _) = check(&format!(
            "      client_auth: required\n      client_ca: {}/gone.pem\n",
            dir.display()
        ));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("client_ca") && e.contains("gone.pem")),
            "bundle 缺文件要点名文件: {errors:#?}"
        );

        // 写了 bundle 但模式是 off:什么都不发生,也不吭声 —— 先把文件铺好、再开模式是这条功能的
        // 上线顺序,nginx 的 `ssl_client_certificate` 单独写也是同一个状态。
        let (errors, warnings, cfg) =
            check(&format!("      client_ca: {}/ca.pem\n", dir.display()));
        assert!(errors.is_empty(), "这一格不该拦启动: {errors:#?}");
        assert!(warnings.is_empty(), "哑配置不值得一条告警: {warnings:#?}");
        assert_eq!(
            cfg.expect("配置要能读出来").listen[0]
                .tls
                .as_ref()
                .unwrap()
                .client_auth,
            ClientAuth::Off,
            "bundle 本身不该改档"
        );

        // 不写这两格 = 与这个键存在之前一字不差。
        let (errors, warnings, cfg) = check("");
        assert!(
            errors.is_empty() && warnings.is_empty(),
            "{errors:#?} {warnings:#?}"
        );
        assert_eq!(
            cfg.expect("配置要能读出来").listen[0]
                .tls
                .as_ref()
                .unwrap()
                .client_auth,
            ClientAuth::Off,
            "默认必须是 off"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// 一份只含一个 location 的配置,`extra` 是那个 location 上多出来的几行(缩进 8 格,和
    /// `- path:` 同级)。
    fn gated_cfg(extra: &str) -> Result<Config, Vec<String>> {
        let yaml = format!(
            "listen:\n  - id: web\n    addr: 127.0.0.1:18082\nupstreams:\n  app:\n    \
             servers: [127.0.0.1:19001]\nsites:\n  - name: gated\n    \
             server_names: [gated.test]\n    listen: [web]\n    locations:\n      - path: /\n{extra}"
        );
        let entry = PathBuf::from("/tmp/orbweb-auth-test.yaml");
        Config::load_with(&entry, &|path: &Path| {
            if path == entry.as_path() {
                Ok(yaml.clone())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "nothing else is included",
                ))
            }
        })
    }

    /// 两种写法都要能用:一个 URL 的简写,和带 `url:` 的展开。
    #[test]
    fn auth_request_takes_a_bare_url_or_a_small_block() {
        let cfg = gated_cfg(
            "        upstream: app\n        auth_request: http://127.0.0.1:9000/verify\n",
        )
        .expect("the short form loads");
        let loc = &cfg.sites[0].locations[0];
        assert_eq!(
            loc.auth_request.as_ref().unwrap().url(),
            "http://127.0.0.1:9000/verify"
        );
        assert!(loc.auth_request.as_ref().unwrap().pass_headers().is_empty());

        let cfg = gated_cfg(
            "        upstream: app\n        auth_request:\n          \
             url: https://auth.test/verify\n          timeout: 3s\n          \
             pass_headers: [X-Auth-User]\n",
        )
        .expect("the long form loads");
        let gate = cfg.sites[0].locations[0].auth_request.as_ref().unwrap();
        assert_eq!(gate.url(), "https://auth.test/verify");
        assert_eq!(gate.timeout(), Some(std::time::Duration::from_secs(3)));
        assert_eq!(gate.pass_headers(), ["X-Auth-User".to_string()]);
    }

    /// 没写这个键的 location 一个都不该受影响 —— 它是新闸门,默认必须是不存在,而不是「有一个但
    /// 什么都不做」。
    #[test]
    fn a_location_without_auth_request_asks_nobody() {
        let cfg = gated_cfg("        upstream: app\n").expect("the configuration loads");
        assert!(cfg.sites[0].locations[0].auth_request.is_none());
    }

    /// 写坏的 URL 要由配置阶段报出来,并且说清是哪一个 location 的哪一个键。
    #[test]
    fn a_bad_auth_url_is_reported_with_its_place() {
        let errors =
            gated_cfg("        upstream: app\n        auth_request: auth.test:9000/verify\n")
                .expect_err("not an absolute URL");
        assert!(
            errors
                .iter()
                .any(|e| e.contains("auth_request") && e.contains("not an absolute URL")),
            "{errors:#?}"
        );
    }

    /// `auth_request` 是一道闸,不是一个动作:光有它,这个 location 仍然不知道该干什么。
    #[test]
    fn a_gate_is_not_an_action() {
        let errors = gated_cfg("        auth_request: http://127.0.0.1:9000/verify\n")
            .expect_err("nothing to serve");
        assert!(
            errors.iter().any(|e| e.contains("needs one of `upstream`")),
            "{errors:#?}"
        );
    }

    /// `statuses` 收 `404`、`"404"` 与 `"4xx"`,而成功码不接:错误页接走一个 200,等于把答话
    /// 换成错误页而配置上看不出来。
    #[test]
    fn an_error_page_status_expands_to_codes() {
        assert_eq!(ErrorStatus::Code(404).expand().unwrap(), vec![404]);
        assert_eq!(ErrorStatus::Text("404".into()).expand().unwrap(), vec![404]);
        let class = ErrorStatus::Text("4xx".into()).expand().unwrap();
        assert_eq!((class.first(), class.last()), (Some(&400), Some(&499)));
        assert_eq!(class.len(), 100);
        assert!(ErrorStatus::Code(200).expand().is_err());
        assert!(ErrorStatus::Text("9xx".into()).expand().is_err());
        assert!(ErrorStatus::Text("four-oh-four".into()).expand().is_err());
    }

    /// 一条规则要么给文件要么给正文:两个都给,给哪个?两个都不给,发空正文?
    #[test]
    fn an_error_page_takes_exactly_one_body_source() {
        let errors = gated_cfg(
            "        upstream: app\n        error_page:\n          - statuses: 502\n            \
             file: /tmp/orbweb-error-page-test.html\n            body: \"both\"\n",
        )
        .expect_err("two sources");
        assert!(
            errors.iter().any(|e| e.contains("mutually exclusive")),
            "{errors:#?}"
        );
        let errors =
            gated_cfg("        upstream: app\n        error_page:\n          - statuses: 502\n")
                .expect_err("no source");
        assert!(
            errors.iter().any(|e| e.contains("needs `file` or `body`")),
            "{errors:#?}"
        );
    }

    /// 文件读不到是 error 而不是 warn:等第一个 502 到来才发现路径写错,回的是空正文。
    #[test]
    fn an_error_page_file_has_to_be_readable() {
        let errors = gated_cfg(
            "        upstream: app\n        error_page:\n          - statuses: 502\n            \
             file: /tmp/orbweb-error-page-missing-test.html\n",
        )
        .expect_err("unreadable page");
        assert!(
            errors.iter().any(|e| e.contains("cannot read")),
            "{errors:#?}"
        );
    }
}
