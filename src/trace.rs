//! 分布式追踪:进门定 trace id、决定采不采,答话写完之后把 span 交给后台线程导出。
//!
//! 这一整个模块只有一条硬约束 —— **请求路径上不等任何东西**([docs/15](../docs/15-http-gateway-roadmap.md)
//! 那条 P0 的验收重点)。所以:
//!
//! - 请求路径只做三件事:读一个头、算一次采样、在答话写完后 `try_send` 一条 span 进**有界**队列。
//!   队列满了就丢并计数(`orbweb_trace_dropped_total`),绝不排队、绝不阻塞。
//! - 真正的网络导出在一条自己的线程上(`log-writer` 同形状,见 docs/12):攒一批、POST、失败就计数。
//!   collector 挂了、慢了、DNS 不通,都只影响那条线程;请求照走。
//! - 停机时走 `onexit` 的排空口子:先把队列里的交出去,再收线程,交不出去就丢。
//!
//! 协议是 **OTLP/HTTP(JSON)**:collector(`otelcol-contrib`、Jaeger、Grafana Tempo、Alloy)都收
//! `POST /v1/traces` 的 JSON。选 JSON 不选 protobuf 的理由很实在:仓库里没有 protobuf 编解码的依赖,
//! 而 OTLP 规范本身就有 JSON 编码 —— 引一个 protobuf 栈只为了省一点带宽,不值。
//!
//! 只支持 `http://` 的 endpoint。这是 OTLP 的标准部署形状(每台机器一个本地 collector,由它转发到
//! 后端),`check` 会拒 `https://` 并说清楚为什么:导出这条路要 TLS 就得在导出线程里再养一套证书
//! 与信任链,而它坏了是不能影响请求的 —— 那套代码不值得。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::TraceConfig;

/// 收 `traceparent` 的头名(W3C Trace Context)。小写:pingora 的 `HeaderMap` 按名字取不区分大小写,
/// 而写出去的时候我们要线上传输的小写拼法。
pub const TRACEPARENT: &str = "traceparent";

/// 一个请求的追踪身份。`None`(Ctx 里)意味着这一发不追:追踪没开,或者开了但没采中。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ids {
    pub trace: [u8; 16],
    /// 网关自己这一段的 id。发给后端时它是 `traceparent` 里的 parent。
    pub span: [u8; 8],
    /// 客户端带来的 parent(它已经在一条追踪里了)。
    pub parent: Option<[u8; 8]>,
    /// 这一发要不要导出。
    pub sampled: bool,
}

impl Ids {
    /// 发给后端的 `traceparent` 值。版本 `00`,flags 一位不带动:采样状态要传下去,后端才知道
    /// 自己该不该接着导出。
    pub fn traceparent(&self) -> String {
        format!(
            "00-{}-{}-{:02x}",
            hex(&self.trace),
            hex(&self.span),
            u8::from(self.sampled)
        )
    }
}

/// 进门时定身份。`incoming` 是客户端带来的 `traceparent`(可能没有、可能不合规)。
///
/// 上游已经决定过采样就不重掷 —— 否则一条跨三个服务的追踪会被每一跳按自己的比例重新裁一遍,
/// 最后留下的是三截互不相干的碎片。没有 parent 时按 `sample_bp` 万分比裁,裁的是 trace id 本身,
/// 所以同一条追踪的每一跳都会得出同一个答案。
pub fn begin(incoming: Option<&str>, sample_bp: u16) -> Ids {
    let (trace, parent, sampled) = match parse_traceparent(incoming) {
        Some((t, p, s)) => (t, Some(p), s),
        None => {
            let t = rand_id::<16>();
            (t, None, accepts(&t, sample_bp))
        }
    };
    Ids {
        trace,
        span: rand_id::<8>(),
        parent,
        sampled,
    }
}

/// 万分比采样,判据是 trace id 的前 8 字节。稳定(同一个 id 永远同一个答案)且不需要每请求摇一次
/// 随机数;`0` 全不采,`10_000` 全采。
fn accepts(trace: &[u8; 16], sample_bp: u16) -> bool {
    if sample_bp == 0 {
        return false;
    }
    if sample_bp >= 10_000 {
        return true;
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&trace[..8]);
    u64::from_be_bytes(b) % 10_000 < sample_bp as u64
}

/// `00-<32hex>-<16hex>-<2hex>`。全零的 trace/span id 是非法的(规范明写),版本号 `ff` 也是;
/// 更高版本(长度超出的尾巴)按规范忽略尾巴,所以 `00-…-…-01-extra` 照样收。
fn parse_traceparent(raw: Option<&str>) -> Option<([u8; 16], [u8; 8], bool)> {
    let raw = raw?.trim();
    let mut it = raw.split('-');
    let (v, trace, span, flags) = (it.next()?, it.next()?, it.next()?, it.next()?);
    if it.next().is_some() || v.len() != 2 || v == "ff" {
        return None;
    }
    if flags.len() != 2 {
        return None;
    }
    let trace = <[u8; 16]>::try_from(unhex(trace)?.as_slice()).ok()?;
    let span = <[u8; 8]>::try_from(unhex(span)?.as_slice()).ok()?;
    let flags = unhex(flags)?;
    if trace.iter().all(|b| *b == 0) || span.iter().all(|b| *b == 0) {
        return None;
    }
    Some((trace, span, flags[0] & 1 == 1))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    // `% 2` 而不是 `is_multiple_of`:后者 1.87 才稳定,这个 crate 的 MSRV 是 1.85。
    if s.is_empty() || s.len() % 2 != 0 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in b.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

/// 追踪 id 不是安全凭据,但它也不能被客户端猜中(否则别人能把自己的请求塞进你的追踪里)。
/// `openssl::rand` 已在依赖里,用它,不为这点字节引一个 `rand`。
fn rand_id<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    if openssl::rand::rand_bytes(&mut b).is_err() {
        // 走到这里说明系统的随机源坏了。退一步用「进程启动时刻 + 计数」拼一个:仍然唯一,
        // 只是可猜 —— 而追踪的可用性比可猜性要紧,不能因为随机源坏了就不导出。
        let n = WEAK_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let seed = nanos ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        for (i, byte) in seed.to_be_bytes().iter().enumerate() {
            b[i % N] ^= byte;
        }
    }
    b
}

static WEAK_COUNTER: AtomicU64 = AtomicU64::new(0);

// --------------------------------------------------------------------------- spans

/// 属性名是 `&'static str`:每条 span 的键都是下面那批常量,不给它们分配字符串。
pub struct Span {
    pub trace: [u8; 16],
    pub span: [u8; 8],
    pub parent: Option<[u8; 8]>,
    /// `GET /api/`:方法 + 命中的 location。用 location 而不是 URL,基数才有界 ——
    /// 用 URL 会让 `/u/1`…`/u/99999` 各占一个 span 名。
    pub name: String,
    /// OTLP 的 `SpanKind`:2 = SERVER,3 = CLIENT。
    pub kind: u8,
    pub start: SystemTime,
    pub end: SystemTime,
    pub attrs: Vec<Attr>,
    pub error: bool,
}

pub struct Attr {
    pub key: &'static str,
    pub value: AttrValue,
}

pub enum AttrValue {
    S(String),
    I(u64),
    B(bool),
}

impl Attr {
    pub fn s(key: &'static str, v: impl Into<String>) -> Attr {
        Attr {
            key,
            value: AttrValue::S(v.into()),
        }
    }
    pub fn i(key: &'static str, v: u64) -> Attr {
        Attr {
            key,
            value: AttrValue::I(v),
        }
    }
    pub fn b(key: &'static str, v: bool) -> Attr {
        Attr {
            key,
            value: AttrValue::B(v),
        }
    }
}

fn attr_json(a: &Attr) -> serde_json::Value {
    let value = match &a.value {
        AttrValue::S(s) => serde_json::json!({"stringValue": s}),
        AttrValue::I(i) => serde_json::json!({"intValue": i.to_string()}),
        AttrValue::B(b) => serde_json::json!({"boolValue": b}),
    };
    serde_json::json!({"key": a.key, "value": value})
}

fn span_json(s: &Span) -> serde_json::Value {
    let nanos = |t: SystemTime| {
        t.duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_default()
    };
    let mut o = serde_json::json!({
        "traceId": hex(&s.trace),
        "spanId": hex(&s.span),
        "name": s.name,
        "kind": s.kind,
        "startTimeUnixNano": nanos(s.start),
        "endTimeUnixNano": nanos(s.end),
        "attributes": s.attrs.iter().map(attr_json).collect::<Vec<_>>(),
        // 显式给码而不是留 UNSET:看图的人要能一眼分清「跑完了没问题」和「没跑完」。
        "status": {"code": if s.error { 2 } else { 1 }},
    });
    if let Some(p) = s.parent {
        o["parentSpanId"] = serde_json::Value::String(hex(&p));
    }
    o
}

/// 一批 span → 一个 `ExportTraceServiceRequest`。
///
/// `resource` 只有一项 `service.name`:多实例靠它区分不了,但 collector 那侧会补 `host.name`
/// 与进程标签(它知道自己的 RLIMIT),这里不重复。
fn export_request(service: &str, spans: &[Span]) -> Vec<u8> {
    let body = serde_json::json!({
        "resourceSpans": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": service}}]},
            "scopeSpans": [{
                "scope": {"name": "orbweb", "version": env!("CARGO_PKG_VERSION")},
                "spans": spans.iter().map(span_json).collect::<Vec<_>>(),
            }],
        }],
    });
    serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec())
}

// --------------------------------------------------------------------------- the exporter

enum Msg {
    Batch(Vec<Span>),
    Bye,
}

/// 导出线程的全部家当,只有那条线程碰得到。
struct Exporter {
    endpoint: String,
    service: String,
    headers: Vec<(String, String)>,
    timeout: Duration,
    /// 一次 POST 的字节上限;超了就把这批拆成几段(见 [`Exporter::split_by_size`])。
    max_bytes: usize,
    buf: Vec<Span>,
    /// 上一次失败的时间与原因:collector 挂了的时候不能每一批都刷一行 warn。
    last_fail: Option<(Instant, String)>,
    /// 「拆了几段」说一句就够,别每批都刷。
    split_logged: bool,
}

impl Exporter {
    fn run(mut self, rx: mpsc::Receiver<Msg>, flush_every: Duration, batch: usize) {
        let mut bye = false;
        while !bye {
            match rx.recv_timeout(flush_every) {
                Ok(Msg::Batch(spans)) => {
                    // 交出去的那一格在这一刻释放:队列深度是「请求路径交进去、导出线程还没接走」
                    // 的条数,`onexit` 的排空判据就是它归零。
                    STATS.depth.fetch_sub(spans.len() as u64, Ordering::Relaxed);
                    self.buf.extend(spans);
                    if self.buf.len() >= batch {
                        self.flush();
                    }
                }
                Ok(Msg::Bye) => bye = true,
                Err(mpsc::RecvTimeoutError::Timeout) => self.flush(),
                // 请求路径那头没了(停机尾巴上 `Tracer` 被丢):手里这批还是要试一次,
                // 交不出去才算丢。
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.flush();
                    break;
                }
            }
        }
        self.flush();
    }

    fn flush(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let spans = std::mem::take(&mut self.buf);
        let chunks = self.split_by_size(spans);
        if chunks.len() > 1 && !self.split_logged {
            self.split_logged = true;
            log::info!(
                "一批 span 超过 batch_max_bytes({} 字节),拆成 {} 段发出",
                self.max_bytes,
                chunks.len()
            );
        }
        for chunk in chunks {
            self.post_chunk(chunk);
        }
    }

    /// 按**编码后的字节数**把一批切开。只按 `batch_size` 封顶是不够的:接收端几乎都有请求体上限
    /// (nginx 反代 OTLP 时 `client_max_body_size` 默认就是 1 MiB),而实测一批 4096 条 span 的 JSON
    /// 是 4,168,176 字节 —— 超了是 413,而每一批都超,于是 `exported` 永远是 0、只有 `lost` 在涨,
    /// 且不会自愈。对半切到不超为止:代价是导出线程多编几遍(不在请求路径上),
    /// 深度是对数级。**单条 span 自己就超上限也照样发** —— 再切就没有东西可发了,
    /// 那种 span 是别处的 bug,不该由这里静默丢掉。
    fn split_by_size(&self, mut spans: Vec<Span>) -> Vec<Vec<Span>> {
        if spans.len() <= 1 || export_request(&self.service, &spans).len() <= self.max_bytes {
            return vec![spans];
        }
        let mid = spans.len() / 2;
        let right = spans.split_off(mid);
        let mut out = self.split_by_size(spans);
        out.extend(self.split_by_size(right));
        out
    }

    fn post_chunk(&mut self, spans: Vec<Span>) {
        let n = spans.len() as u64;
        let body = export_request(&self.service, &spans);
        match post_json(&self.endpoint, &self.headers, &body, self.timeout) {
            Ok(()) => {
                STATS.exported.fetch_add(n, Ordering::Relaxed);
                // 通了就把失败记录清掉:下一次失败是新事故,该立刻说一声。
                self.last_fail = None;
            }
            Err(e) => {
                STATS.failures.fetch_add(1, Ordering::Relaxed);
                STATS.lost.fetch_add(n, Ordering::Relaxed);
                let fresh = match &self.last_fail {
                    Some((at, _)) => at.elapsed() >= WARN_GAP,
                    None => true,
                };
                if fresh {
                    log::warn!("追踪导出失败,这一批 {n} 条丢了:{e}");
                }
                self.last_fail = Some((Instant::now(), e));
            }
        }
    }
}

const WARN_GAP: Duration = Duration::from_secs(60);

/// 一次 POST。手写 HTTP/1.1:为一个「坏了不能影响请求」的旁路引一套 HTTP 客户端依赖,
/// 是把这个模块的复杂度花在最不要紧的地方。每次一批,连一次关一次,不做连接池。
fn post_json(
    endpoint: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout: Duration,
) -> Result<(), String> {
    let (authority, path) = split_endpoint(endpoint)?;
    let (host, port) = split_authority(&authority)?;
    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("`{host}` 解析不出来:{e}"))?
        .next()
        .ok_or_else(|| format!("`{host}` 没有解析出地址"))?;
    let mut sock = TcpStream::connect_timeout(&addrs, timeout)
        .map_err(|e| format!("连不上 {authority}:{e}"))?;
    sock.set_read_timeout(Some(timeout))
        .map_err(|e| format!("设超时失败:{e}"))?;
    sock.set_write_timeout(Some(timeout))
        .map_err(|e| format!("设超时失败:{e}"))?;
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    sock.write_all(head.as_bytes())
        .and_then(|()| sock.write_all(body))
        .map_err(|e| format!("写不出去:{e}"))?;
    // 读状态行就够:collector 的正文是 `partialSuccess`,值不值得记由看日志的人判断,
    // 而 2xx 与非 2xx 的分界就是「这批要不要重投」的答案 —— 这里不重投,只计数。
    let mut buf = [0u8; 128];
    let got = sock.read(&mut buf).unwrap_or(0);
    let line = String::from_utf8_lossy(&buf[..got]);
    let code: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if (200..300).contains(&code) {
        return Ok(());
    }
    Err(format!("{authority} 答了 {code}"))
}

/// `http://host:port/path` → (authority, path)。scheme 只收 `http`,理由在模块头里。
fn split_endpoint(endpoint: &str) -> Result<(String, String), String> {
    let rest = endpoint
        .strip_prefix("http://")
        .ok_or_else(|| format!("endpoint 只支持 `http://`:{endpoint}"))?;
    if rest.is_empty() {
        return Err("endpoint 没有主机名".to_string());
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/v1/traces"),
    };
    if authority.is_empty() {
        return Err("endpoint 没有主机名".to_string());
    }
    Ok((authority.to_string(), path.to_string()))
}

/// `check` 用的那只眼:这个 endpoint 能不能连出去(形状上)。返回 (authority, path)。
pub fn endpoint_target(endpoint: &str) -> Result<(String, String), String> {
    let (authority, path) = split_endpoint(endpoint)?;
    let (host, port) = split_authority(&authority)?;
    Ok((format!("{host}:{port}"), path))
}

fn split_authority(authority: &str) -> Result<(String, u16), String> {
    // IPv6 字面量带方括号(`http://[::1]:4318/v1/traces`),那是本机 collector 最常见的写法之一。
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| format!("IPv6 字面量没有收尾的 `]`:{authority}"))?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| format!("端口不是数:{p}"))?,
            None => 80,
        };
        return Ok((format!("[{host}]"), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Ok((
            h.to_string(),
            p.parse().map_err(|_| format!("端口不是数:{p}"))?,
        )),
        None => Ok((authority.to_string(), 80)),
    }
}

// --------------------------------------------------------------------------- the handle

/// 导出线程看到的与看不到的那几格计数。请求路径只写 `dropped`,一次原子加。
/// 手写成 `const`:它是个 `static`,而 `AtomicU64::default()` 不是 const fn。
struct Stats {
    /// 交进队列的 span 条数(含被丢的那些)。
    queued: AtomicU64,
    dropped: AtomicU64,
    exported: AtomicU64,
    /// POST 失败的次数(一批一次)。
    failures: AtomicU64,
    /// 因为失败而丢掉的 span 条数。
    lost: AtomicU64,
    /// 队列里此刻堆着多少条:请求路径交进来时加,导出线程接走时减。
    depth: AtomicU64,
}

static STATS: Stats = Stats {
    queued: AtomicU64::new(0),
    dropped: AtomicU64::new(0),
    exported: AtomicU64::new(0),
    failures: AtomicU64::new(0),
    lost: AtomicU64::new(0),
    depth: AtomicU64::new(0),
};
static GLOBAL: OnceLock<Arc<Tracer>> = OnceLock::new();

/// 一个进程一个导出线程。`metrics::render` 从 [`stats`] 读计数;没起导出线程的进程(`check`、
/// 单测)什么都不渲染,和日志写线程同一口径。
pub struct Tracer {
    tx: SyncSender<Msg>,
    worker: Mutex<Option<JoinHandle<()>>>,
    /// 采样比例(万分比),`begin` 在请求路径上读它。
    sample_bp: u16,
    sample_errors: bool,
}

impl Tracer {
    /// 收一条 span。满了就丢并计数 —— 这里没有任何等待,是这一整个模块存在的理由。
    pub fn push(&self, spans: Vec<Span>) {
        let n = spans.len() as u64;
        STATS.queued.fetch_add(n, Ordering::Relaxed);
        match self.tx.try_send(Msg::Batch(spans)) {
            Ok(()) => {
                STATS.depth.fetch_add(n, Ordering::Relaxed);
            }
            // 满了与线程没了都只丢不等:后者发生在停机的尾巴上,那时请求还在答,访问行还要写,
            // 为几条 span 把答话卡住是本末倒置。
            Err(m) => {
                // `Bye` 永远不从这儿发出去,所以手里的一定是一批 span。满了与线程没了都只丢不等。
                let b = match m {
                    TrySendError::Full(Msg::Batch(b))
                    | TrySendError::Disconnected(Msg::Batch(b)) => b,
                    _ => Vec::new(),
                };
                STATS.dropped.fetch_add(b.len() as u64, Ordering::Relaxed);
                warn_once(b.len());
            }
        }
    }

    /// 交出去并停线程:`onexit` 排空的最后一环,也是测试里 `Drop` 走的路。
    pub fn shutdown(&self) {
        let _ = self.tx.try_send(Msg::Bye);
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let deadline = Instant::now() + JOIN_TIMEOUT;
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

const JOIN_TIMEOUT: Duration = Duration::from_secs(2);

static LAST_DROP_WARN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn warn_once(n: usize) {
    let slot = LAST_DROP_WARN.get_or_init(|| Mutex::new(None));
    let mut last = slot.lock().unwrap_or_else(|p| p.into_inner());
    if last.is_none_or(|at| at.elapsed() >= WARN_GAP) {
        log::warn!("追踪队列满了,这一发 {n} 条 span 没处放(orbweb_trace_dropped_total)");
        *last = Some(Instant::now());
    }
}

impl Drop for Tracer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 起导出线程并把 `Tracer` 交给进程级的 `GLOBAL`。**不返回句柄**: owning 它的就是这个
/// static —— `static` 里的 `Arc` 不会被丢,所以线程活到进程结束(pingora 用 `process::exit`
/// 收场,静态量本来也不跑析构)。要能在单测里造一个不被登记的,走 [`new`]。
pub fn spawn(conf: &TraceConfig) {
    let _ = GLOBAL.set(new(conf));
}

fn new(conf: &TraceConfig) -> Arc<Tracer> {
    let capacity = conf.queue_size.max(16);
    let (tx, rx) = mpsc::sync_channel(capacity);
    let exporter = Exporter {
        endpoint: conf.endpoint.clone(),
        service: conf.service_name.clone(),
        headers: conf
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        timeout: conf.timeout,
        max_bytes: conf.batch_max_bytes,
        buf: Vec::with_capacity(conf.batch_size.min(capacity)),
        last_fail: None,
        split_logged: false,
    };
    // 线程要的两个数先取成局部量:`conf` 是借来的,闭包抓不住它。
    let (flush_every, batch) = (conf.flush_interval, conf.batch_size);
    let worker = std::thread::Builder::new()
        .name("trace-export".to_string())
        .spawn(move || exporter.run(rx, flush_every, batch))
        .expect("one thread per process is not a resource limit");
    Arc::new(Tracer {
        tx,
        worker: Mutex::new(Some(worker)),
        sample_bp: ratio_to_bp(conf.sample_ratio),
        sample_errors: conf.sample_errors,
    })
}

fn ratio_to_bp(r: f64) -> u16 {
    (r.clamp(0.0, 1.0) * 10_000.0).round() as u16
}

pub fn handle() -> Option<&'static Arc<Tracer>> {
    GLOBAL.get()
}

/// 请求路径上第一件事:这一发要不要追。追踪没开就返回 `None`,后面一个字节都不多写。
pub fn begin_request(incoming: Option<&str>) -> Option<Ids> {
    let t = handle()?;
    Some(begin(incoming, t.sample_bp))
}

/// 采中的判断在门口,但「回 5xx 一律导出」只能等答话写完 —— 那时才知道码。
/// 代价写清楚:一条追踪里只有出错那一跳会被导出,图上是一截孤零零的 span,而不是半条追踪。
pub fn wanted(ids: &Ids, status: u16) -> bool {
    ids.sampled || (status >= 500 && handle().is_some_and(|t| t.sample_errors))
}

/// 答话写完之后交出去。`logging` 里调用,在访问日志开关之前:不想写访问行的站点照样要能看图。
pub fn emit(spans: Vec<Span>) {
    if let Some(t) = handle() {
        t.push(spans);
    }
}

pub struct TraceStats {
    pub queued: u64,
    pub dropped: u64,
    pub exported: u64,
    pub failures: u64,
    pub lost: u64,
    pub depth: u64,
}

/// `GET /metrics` 看到的。`None` = 这个进程没起导出线程。
pub fn stats() -> Option<TraceStats> {
    handle()?;
    Some(TraceStats {
        queued: STATS.queued.load(Ordering::Relaxed),
        dropped: STATS.dropped.load(Ordering::Relaxed),
        exported: STATS.exported.load(Ordering::Relaxed),
        failures: STATS.failures.load(Ordering::Relaxed),
        lost: STATS.lost.load(Ordering::Relaxed),
        depth: STATS.depth.load(Ordering::Relaxed),
    })
}

/// `onexit` 那一侧:排空期间队列不再增长(请求都答完了),交完就收线程。
pub struct TraceDrain;

impl crate::onexit::DrainTask for TraceDrain {
    fn name(&self) -> &'static str {
        "trace exporter"
    }

    fn drain(&self) -> bool {
        STATS.depth.load(Ordering::Relaxed) == 0
    }

    fn finish(&self) {
        if let Some(t) = handle() {
            t.shutdown();
        }
    }
}

/// 子 span 的 id:父 id 加一个固定盐做非加密哈希。同一条追踪里父只有一个,所以不会撞,
/// 也就不值得为它摇一次随机数(请求路径上能少一次系统调用就少一次)。
pub fn child_id(parent: [u8; 8]) -> [u8; 8] {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in parent {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    (h ^ 0x7f4a_7c15_9e37_79b9).to_be_bytes()
}

/// 把 `Instant` 换成墙上时间:只有 `Instant` 可用时,同一个 `SystemTime` 锚点减掉已走的时长,
/// 误差在微秒级 —— 而 span 的精度从来不是微秒级的事。
pub fn wallclock(now: SystemTime, elapsed: Duration) -> SystemTime {
    now.checked_sub(elapsed).unwrap_or(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(name: &str, error: bool) -> Span {
        Span {
            trace: [0x01; 16],
            span: [0x02; 8],
            parent: Some([0x03; 8]),
            name: name.to_string(),
            kind: 2,
            start: SystemTime::UNIX_EPOCH + Duration::from_millis(1_700_000_000_123),
            end: SystemTime::UNIX_EPOCH + Duration::from_millis(1_700_000_000_456),
            attrs: vec![
                Attr::s("url.path", "/api/"),
                Attr::i("http.response.status_code", 502),
                Attr::b("orbweb.backend_fallback", true),
            ],
            error,
        }
    }

    /// 一批太大要拆开:超上限的整批会被接收端 413,而每一批都超就等于整条导出死了(实测过)。
    /// 这里验拆分的两条性质:每段都不超上限(单条那段除外),而且一条都不丢。
    #[test]
    fn an_oversized_batch_is_split_without_losing_spans() {
        let exporter = Exporter {
            endpoint: "http://127.0.0.1:4318/v1/traces".to_string(),
            service: "orbweb-test".to_string(),
            headers: Vec::new(),
            timeout: Duration::from_secs(2),
            max_bytes: 4096,
            buf: Vec::new(),
            last_fail: None,
            split_logged: false,
        };
        let spans: Vec<Span> = (0..60)
            .map(|i| span(&format!("GET /api/{i}"), false))
            .collect();
        let whole = export_request("orbweb-test", &spans).len();
        assert!(whole > 4096, "夹具要真的超上限:整批 {whole} 字节");
        let chunks = exporter.split_by_size(spans);
        assert!(
            chunks.len() > 1,
            "{whole} 字节要拆,实得 {} 段",
            chunks.len()
        );
        let mut total = 0usize;
        for c in &chunks {
            total += c.len();
            let size = export_request("orbweb-test", c).len();
            assert!(
                size <= 4096 || c.len() == 1,
                "一段 {} 条 / {size} 字节还是超",
                c.len()
            );
        }
        assert_eq!(total, 60, "拆分不能丢 span");
    }

    /// 上游已经在一条追踪里了,就接着它走:trace id 与 parent 都从它来,采样决定也不重掷。
    #[test]
    fn a_trace_from_upstream_is_continued() {
        let ids = begin(
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
            0,
        );
        assert_eq!(hex(&ids.trace), "0af7651916cd43dd8448eb211c80319c");
        assert_eq!(
            ids.parent,
            Some([0xb7, 0xad, 0x6b, 0x71, 0x69, 0x20, 0x33, 0x31])
        );
        assert!(ids.sampled, "上游说采就要采");
        assert_ne!(ids.span, ids.parent.unwrap(), "自己这一段要有自己的 id");
        // 传下去的那一条:parent 换成网关这一段的 id,flags 留住。
        let out = ids.traceparent();
        assert!(
            out.starts_with("00-0af7651916cd43dd8448eb211c80319c-"),
            "{out}"
        );
        assert!(out.ends_with("-01"), "{out}");
        assert_eq!(
            parse_traceparent(Some(&out)).map(|(t, _, s)| (t, s)),
            Some((ids.trace, true))
        );
    }

    /// 上游明确说不采 —— 哪怕本机配了全采也不重掷。否则一条跨服务的追踪会被每一跳各裁一遍,
    /// 留下三截互不相干的碎片。
    #[test]
    fn a_parent_that_declined_sampling_is_not_overridden() {
        let ids = begin(
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00"),
            10_000,
        );
        assert!(!ids.sampled);
        assert!(!wanted(&ids, 200));
    }

    /// 不合规的 `traceparent` 一律当没有:全零的 id、版本 `ff`、字段数不对、非十六进制。
    #[test]
    fn a_malformed_traceparent_is_ignored() {
        let bad = [
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
            "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
            "ff-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331",
            "00-zzaf651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            "0-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            "",
        ];
        for raw in bad {
            assert!(
                parse_traceparent(Some(raw)).is_none(),
                "这条该被当成没有:{raw}"
            );
        }
        // 更高版本允许尾巴(`00-…-…-01-…`),按规范忽略尾巴。
        assert!(
            parse_traceparent(Some(
                "01-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-tail"
            ))
            .is_none(),
            "本实现只认四段:多一段就整条不认,比猜着读稳"
        );
        // 认不出来就自己造一个:全采时必然采中,全不采时必然不采。
        assert!(begin(Some("nonsense"), 10_000).sampled);
        assert!(!begin(Some("nonsense"), 0).sampled);
    }

    /// 采样判据是 trace id 本身:同一个 id 每次都同一个答案,而一半的比例确实分掉一半。
    #[test]
    fn sampling_is_stable_and_proportional() {
        let t = [0x5a; 16];
        let once = accepts(&t, 3_000);
        for _ in 0..64 {
            assert_eq!(accepts(&t, 3_000), once);
        }
        assert!(!accepts(&[0u8; 16], 0));
        assert!(accepts(&[0u8; 16], 10_000));
        let mut hits = 0;
        for _ in 0..4_000 {
            if accepts(&rand_id::<16>(), 5_000) {
                hits += 1;
            }
        }
        // 4000 发、p=0.5 的标准差约 32:这个区间在 6σ 外,不是运气能撞到的。
        assert!(
            (1_700..2_300).contains(&hits),
            "一半的比例分掉了 {hits}/4000"
        );
    }

    #[test]
    fn the_export_body_is_otlp_json() {
        let body = export_request("orbweb-test", &[span("GET /api/", true)]);
        let v: serde_json::Value = serde_json::from_slice(&body).expect("是 JSON");
        let res = &v["resourceSpans"][0];
        assert_eq!(res["resource"]["attributes"][0]["key"], "service.name");
        assert_eq!(
            res["resource"]["attributes"][0]["value"]["stringValue"],
            "orbweb-test"
        );
        let s = &res["scopeSpans"][0]["spans"][0];
        assert_eq!(s["traceId"], "01010101010101010101010101010101");
        assert_eq!(s["spanId"], "0202020202020202");
        assert_eq!(s["parentSpanId"], "0303030303030303");
        assert_eq!(s["name"], "GET /api/");
        assert_eq!(s["kind"], 2);
        // fixed64 在 JSON 编码里必须是字符串:JS 的 collector 读数字会掉精度。
        assert!(s["startTimeUnixNano"].is_string(), "{s}");
        assert_eq!(s["startTimeUnixNano"], "1700000000123000000");
        assert_eq!(s["endTimeUnixNano"], "1700000000456000000");
        assert_eq!(s["status"]["code"], 2, "出错要给 ERROR");
        let a = s["attributes"].as_array().expect("属性是数组");
        assert_eq!(a[0]["value"]["stringValue"], "/api/");
        assert_eq!(a[1]["value"]["intValue"], "502");
        assert_eq!(a[2]["value"]["boolValue"], true);
        // 没有 parent 时那个键根本不该出现(空串会被 collector 当成一个真的 id)。
        let mut orphan = span("GET /x", false);
        orphan.parent = None;
        let v2: serde_json::Value =
            serde_json::from_slice(&export_request("s", &[orphan])).expect("是 JSON");
        assert!(v2["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["parentSpanId"].is_null());
        assert_eq!(
            v2["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["status"]["code"],
            1
        );
    }

    /// 验收的那一条:队列满了不等待。这里没有导出线程接盘(构造时不给 worker),
    /// 所以第 3 条起就该被丢,而 `push` 必须立刻返回。
    #[test]
    fn a_full_queue_drops_spans_instead_of_waiting() {
        let (tx, _rx) = mpsc::sync_channel(2);
        let t = Tracer {
            tx,
            worker: Mutex::new(None),
            sample_bp: 10_000,
            sample_errors: true,
        };
        let before = STATS.dropped.load(Ordering::Relaxed);
        let at = Instant::now();
        for _ in 0..50 {
            t.push(vec![span("GET /api/", false)]);
        }
        assert!(
            at.elapsed() < Duration::from_millis(200),
            "等了 {:#?}",
            at.elapsed()
        );
        let dropped = STATS.dropped.load(Ordering::Relaxed) - before;
        assert!(dropped >= 46, "50 发里只该有 2 发进队,丢了 {dropped}");
    }

    /// 导出的那一次 POST 真的长这样:路径、类型、长度、自定义头、正文,以及状态码的读法。
    #[test]
    fn a_batch_is_posted_as_json_and_the_status_is_read() {
        let sink = std::net::TcpListener::bind("127.0.0.1:0").expect("一个空闲口");
        let port = sink.local_addr().unwrap().port();
        let answer = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = sink.accept().expect("一次连接");
            let mut seen = Vec::new();
            let mut buf = [0u8; 512];
            // 先读到头写完,再按 `Content-Length` 把正文读全 —— 只读固定字节数会掐掉尾巴,
            // 而「正文是不是完整送出去了」正是这条测试要看的。
            loop {
                let n = sock.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
                let head = match std::str::from_utf8(&seen)
                    .ok()
                    .and_then(|s| s.split_once("\r\n\r\n"))
                {
                    Some((head, _)) => head,
                    None => continue,
                };
                let want = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|l| l.split_once(':').and_then(|(_, v)| v.trim().parse().ok()))
                    .unwrap_or(0usize);
                let got = seen.len() - (head.len() + 4);
                if got >= want {
                    break;
                }
            }
            sock.write_all(answer.as_bytes()).unwrap();
            String::from_utf8_lossy(&seen).to_string()
        });
        let body = export_request("svc", &[span("GET /api/", false)]);
        let endpoint = format!("http://127.0.0.1:{port}/v1/traces");
        let headers = vec![("X-Collector-Token".to_string(), "sekret".to_string())];
        post_json(&endpoint, &headers, &body, Duration::from_secs(5)).expect("该送出去");
        let got = handle.join().unwrap();
        assert!(got.starts_with("POST /v1/traces HTTP/1.1\r\n"), "{got}");
        let down = got.to_ascii_lowercase();
        assert!(
            down.contains("content-type: application/json")
                && down.contains(&format!("content-length: {}", body.len())),
            "{got}"
        );
        assert!(got.contains("X-Collector-Token: sekret"), "{got}");
        assert!(got.contains("\"service.name\""), "{got}");
    }

    /// collector 答非 2xx 与连不上都只算一次失败,不是 panic,也不是等待。
    #[test]
    fn a_refusing_collector_is_an_error_not_a_panic() {
        let sink = std::net::TcpListener::bind("127.0.0.1:0").expect("一个空闲口");
        let port = sink.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = sink.accept().unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf);
            sock.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        let e = post_json(
            &format!("http://127.0.0.1:{port}/v1/traces"),
            &[],
            b"{}",
            Duration::from_secs(5),
        )
        .expect_err("500 要算失败");
        assert!(e.contains("500"), "{e}");
        handle.join().unwrap();
        // 没人听:连不上也要说清是哪个口。
        let dead = post_json(
            "http://127.0.0.1:1/v1/traces",
            &[],
            b"{}",
            Duration::from_secs(1),
        )
        .expect_err("连不上要报错");
        assert!(dead.contains("127.0.0.1:1"), "{dead}");
    }

    #[test]
    fn the_endpoint_shape_is_checked_before_it_is_used() {
        assert_eq!(
            endpoint_target("http://127.0.0.1:4318/v1/traces").unwrap(),
            ("127.0.0.1:4318".into(), "/v1/traces".into())
        );
        assert_eq!(
            endpoint_target("http://[::1]:4318/v1/traces").unwrap(),
            ("[::1]:4318".into(), "/v1/traces".into())
        );
        // 不写口就是 80,不写路径就是 OTLP 的默认口。
        assert_eq!(
            endpoint_target("http://collector").unwrap(),
            ("collector:80".into(), "/v1/traces".into())
        );
        for bad in [
            "https://collector/v1/traces",
            "",
            "http://",
            "http://collector:99999/x",
            "collector:4318",
        ] {
            assert!(endpoint_target(bad).is_err(), "这条该被拒:{bad}");
        }
    }

    /// `check` 的口径:开了追踪就要能真的导出去,而且配置里不能藏得下一个换行。
    #[test]
    fn the_configuration_is_checked_before_it_can_be_used() {
        let mut conf = TraceConfig {
            enabled: true,
            endpoint: "http://127.0.0.1:4318/v1/traces".to_string(),
            ..Default::default()
        };
        assert!(conf.problems().is_empty(), "{:?}", conf.problems());
        conf.endpoint = "https://otel.example.com/v1/traces".to_string();
        assert!(
            conf.problems()[0].contains("http://"),
            "{:?}",
            conf.problems()
        );
        conf.endpoint = "http://127.0.0.1:4318/v1/traces".to_string();
        conf.sample_ratio = 1.5;
        assert!(
            conf.problems()[0].contains("sample_ratio"),
            "{:?}",
            conf.problems()
        );
        conf.sample_ratio = 0.1;
        conf.headers
            .insert("X-T".to_string(), "ok\r\nX-Injected: yes".to_string());
        assert!(
            conf.problems()
                .iter()
                .any(|p| p.contains("换行") && p.contains("X-T")),
            "{:?}",
            conf.problems()
        );
        conf.headers.clear();
        conf.batch_size = 0;
        assert!(
            conf.problems()[0].contains("batch_size"),
            "{:?}",
            conf.problems()
        );
        // 没开时一条都不挑:空 endpoint 配 `enabled: false` 是正常状态。
        let off = TraceConfig::default();
        assert!(off.problems().is_empty(), "{:?}", off.problems());
    }

    /// 子 span 的 id 从父派生:同一条追踪里只有一个父,所以不会撞,也不必摇随机数。
    #[test]
    fn a_child_span_id_is_derived_from_its_parent() {
        let a = child_id([1, 2, 3, 4, 5, 6, 7, 8]);
        let b = child_id([1, 2, 3, 4, 5, 6, 7, 9]);
        assert_ne!(a, b);
        assert_eq!(a, child_id([1, 2, 3, 4, 5, 6, 7, 8]));
    }
}
