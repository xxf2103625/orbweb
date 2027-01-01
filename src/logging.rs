//! Access-log line building and the asynchronous log writer.
//!
//! [`line`] renders one finished request into one line in the site's configured format - nginx
//! `combined`-like text or a JSON object - and [`LogFiles`] hands those lines (and every
//! error-log line, through `logger`) to one dedicated writer thread, which appends them to one
//! file per path and to stderr, keeping the handles open for the life of the process.
//!
//! Flush policy: a line is buffered and handed to the OS when [`FLUSH_BYTES`] has piled up for
//! its file, when the queue has just drained (idle latency ≈ 0, so `tail -f` never waits for a
//! timer), or after the `server.log_flush` interval — nginx's `access_log … buffer=64k flush=…`.
//! A `kill -9` can therefore lose the queued lines plus the last ≤ 64 KiB of each file. Nothing
//! is `fsync`ed, so a kernel crash can lose whatever the OS had not written back.
//! [`LogFiles::shutdown`] drains the queue and flushes once more before a graceful exit or an
//! upgrade handover, driven by the `onexit` registry; pingora ends the process with
//! `process::exit`, which runs no destructors, so `Drop` is only the guarantee for tests and
//! `--test`.
//! A request never waits for a disk: a full queue drops the newest line and counts it, a broken
//! path cools for [`RETRY_GAP`] with a warning every [`WARN_GAP`], and every drop shows up on
//! `GET /metrics`. [`LogFiles::reopen`] flushes and reopens every path, which is what logrotate
//! needs after it moves a log away (nginx's `USR1`). Design rationale: `docs/12-async-log-writer.md`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::Local;

use crate::config::LogFormat;

/// `2026-12-26 22:24:07 +0800` -- year, month, day, then the clock, which is how a date is written
/// here, and what a log line wants: plain `sort` orders it, and no month name has to be looked up in
/// a table that only exists in English. nginx's `$time_local` (`26/Dec/2026:22:24:07 +0800`) is what
/// the rest of the line is shaped after, but its stamp is not what anyone reads first.
const TIME_STAMP: &str = "%Y-%m-%d %H:%M:%S %z";

/// Bytes buffered per file before its lines are handed to the OS. Also the ceiling on what one
/// failed write can lose, so it stays even with the timer below it covering the same ground.
const FLUSH_BYTES: usize = 64 * 1024;

/// Longest a buffered line waits when traffic keeps the queue from ever draining.
/// `server.log_flush` overrides it; nginx's `flush=…`.
const DEFAULT_FLUSH: Duration = Duration::from_secs(1);
/// How long the writer stays awake after the queue drains. Sized against the inter-line
/// gap of a busy proxy (~16 µs at 60k lines/s), not against human latency; an idle process
/// pays it once per burst.
const SPIN_WINDOW: Duration = Duration::from_micros(200);

/// Queue depth in lines. 32 K lines of ~500 bytes is ~16 MiB: enough to ride out a disk stall
/// without dropping, small enough that a disk that never comes back cannot grow the process.
const QUEUE_LINES: usize = 32 * 1024;

/// Byte ceiling for the error log's buffer. The per-file writers are capped by [`FLUSH_BYTES`];
/// stderr has to be capped by hand, or an error log written to a full disk becomes an OOM.
const ERR_BUF_CAP: usize = 1024 * 1024;

/// How long a path that failed to write is left alone before it is opened again.
const RETRY_GAP: Duration = Duration::from_secs(1);

/// Minimum spacing between two warnings about the same failure.
const WARN_GAP: Duration = Duration::from_secs(10);

/// Longest a `flush`/`reopen` caller waits for the writer — and the longest `Bye` waits to be
/// taken. A writer stuck in a hung `write(2)` must not add its stall to the caller's thread.
const ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest [`LogFiles::shutdown`] waits for the writer thread before leaving it alone: a log
/// writer stuck in the kernel must not hold the whole process past its exit deadline.
const JOIN_TIMEOUT: Duration = Duration::from_secs(3);

/// Everything a finished request knows. The caller fills it; this module only formats it.
pub struct AccessFields<'a> {
    /// This request's id, written as 16 hex digits. It is the same number the client was handed in
    /// `X-Orbweb-Request-Id` whenever orbweb answered the request itself, which is what makes a
    /// reported `500` findable: without it there is time + address + UA to guess a line from, and on
    /// a shared address (a proxy, a NAT, a scanner fleet) that is no line at all.
    pub rid: u64,
    pub listener: &'a str,
    /// `ip:port` of the downstream connection.
    pub client: &'a str,
    /// The authority the client asked for: the `Host` header, or the URI authority when there was
    /// no `Host` to read, as sent; `-` when the request carried neither. Routing chose the site
    /// from exactly this, so a line reading `site=catchall` says nothing without it -- every
    /// unmatched name would otherwise look like every other 404.
    pub host: &'a str,
    /// Whether the client's name reached a site of its own: `name` (an exact, wildcard or regex
    /// `server_names` entry matched), `catchall` (this listener's `default_site`, or a site named
    /// `*`, took it), or `-` when no site answered at all -- answered before the lookup (header
    /// limits, ACME challenge) or refused at the edge by `unknown_host_action: reject`.
    ///
    /// The catchall's whole job is "a name nobody configured", so this is what tells a 404 from the
    /// site that owns the domain apart from a 404 handed to the catchall: without it a line reading
    /// `site=catchall` and one reading `site=catchall` because the name was never configured look
    /// identical, and "did the fallback site get involved?" is not answerable from the log.
    pub hostmatch: &'static str,
    pub site: &'a str,
    /// Matched location pattern.
    pub location: &'a str,
    pub method: &'a str,
    /// Path plus query as requested.
    pub path: &'a str,
    /// The target as the client sent it, present only when URI normalisation rewrote it. `path` is
    /// what every gate, the file lookup and the backend acted on; this is the one place `//` and
    /// `%2e` survive into the log, which is where an operator goes to ask what was actually sent.
    pub raw_target: Option<&'a str>,
    /// `HTTP/1.1`, `HTTP/2.0`, …
    pub proto: &'a str,
    pub status: u16,
    /// Upstream name or `-`.
    pub upstream: &'a str,
    /// `ip:port` or `-`.
    pub backend: &'a str,
    pub upstream_ms: u128,
    pub total_ms: u128,
    pub sent: u64,
    pub recv: u64,
    pub attempts: usize,
    /// Basic auth user, when the request was authenticated.
    pub user: Option<&'a str>,
    /// What `auth_request` made of this request: `ok` when the auth service said yes, the status it
    /// answered with when it said no, `502` when it could not be reached at all. `None` when this
    /// location asks nobody, which is most locations -- so the text line leaves the field off rather
    /// than writing a `-` on every request that never heard of an auth service.
    ///
    /// `status` already carries the number on a refusal; this says which gate produced it. `auth=ok`
    /// next to a 200 is the one that cannot be read off anything else: it means an external service
    /// vouched for this request.
    pub auth: Option<&'a str>,
    /// What the handshake did with a client certificate: `-` when this endpoint never asks, `none`
    /// when it asked and nothing arrived, `ok` when a certificate that chains to the listener's
    /// `client_ca` was accepted. A certificate that does not chain never becomes a request at all --
    /// openssl ends the handshake -- so there is no `fail` to write: the witness is the error log.
    pub mtls: &'static str,
    /// The subject of that certificate in RFC 2253 form (`CN=bot,O=lab`), which is the identity
    /// `X-SSL-Client-DN` carries to the backend. Here because a backend that logs it and a log that
    /// does not are two different answers to "who called".
    pub client_dn: Option<&'a str>,
    pub referer: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub err: Option<&'a str>,
}

/// Append `src` to `dst` with nginx's quoting for the `"$request"`-style fields, plus the
/// control characters nginx leaves raw: `"` and `\` become `\"` and `\\`, CR/LF/TAB become
/// `\r`, `\n`, `\t`, any other ASCII control byte becomes `\xHH`. The result never contains
/// a line break, so one request is always one line.
fn push_escaped(dst: &mut String, src: &str) {
    for ch in src.chars() {
        match ch {
            '"' => dst.push_str("\\\""),
            '\\' => dst.push_str("\\\\"),
            '\n' => dst.push_str("\\n"),
            '\r' => dst.push_str("\\r"),
            '\t' => dst.push_str("\\t"),
            c if c.is_ascii_control() => {
                let _ = write!(dst, "\\x{:02x}", c as u32);
            }
            c => dst.push(c),
        }
    }
}

/// `src` as a `"…"` field, escaped with [`push_escaped`].
fn push_quoted(dst: &mut String, src: &str) {
    dst.push('"');
    push_escaped(dst, src);
    dst.push('"');
}

/// ` key=<value>` for the unquoted `key=value` tail: the separator stays visible, quotes
/// and control characters in the value stay escaped.
fn push_kv(dst: &mut String, key: &str, value: &str) {
    dst.push(' ');
    dst.push_str(key);
    dst.push('=');
    push_escaped(dst, value);
}

/// `src` with the space written as `\x20` on top of [`push_escaped`]'s escapes -- for a value that
/// has to stay *one* field.
fn push_escaped_oneshot(dst: &mut String, src: &str) {
    for (i, part) in src.split(' ').enumerate() {
        if i > 0 {
            dst.push_str("\\x20");
        }
        push_escaped(dst, part);
    }
}

/// ` key=<value>` where the value must occupy exactly one field: the escapes of [`push_kv`] plus the
/// space -- the field separator itself -- as `\x20`.
///
/// `host=` is why this exists: a `Host` header may legally carry a space (`Host: a b` reaches us
/// verbatim, and it is not a name any site serves), so an unescaped one would shift every field
/// after it for anything reading the line by position -- `awk '{print $9}'` and `cut -d' ' -f…`
/// both silently start reading the wrong column. `location=` shares the treatment because a
/// configured path may contain a space too (`/sub dir/`), and the format is only worth reading
/// positionally if no field ever does this.
fn push_kv_oneshot(dst: &mut String, key: &str, value: &str) {
    dst.push(' ');
    dst.push_str(key);
    dst.push('=');
    push_escaped_oneshot(dst, value);
}

/// `[time] client - user "METHOD path proto" status sent "referer" "ua"`, then a `key=value`
/// tail (`rid= raw_target= listener= host= hostmatch= site= location= upstream= backend= rt= ut= recv=
/// attempts=`, plus `err="…"` when the request failed). `raw_target=` is only there when
/// normalisation changed the target. One line, no trailing newline; the timestamp is taken here,
/// i.e. when the request finished.
///
/// The timestamp leads, which is the one place the line leaves nginx's `combined` order: the
/// JSON format's `time` is the first key too, and a log file is read, `tail`ed and `sort`ed by
/// time — leading with it means `cut -d' ' -f1-2` and a plain `sort` need no field arithmetic.
pub fn format_text(f: &AccessFields<'_>) -> String {
    text_line(f, true)
}

/// The same fields, with the leading `[clock] ` optional. One function because the two shapes
/// must never drift apart: the repeat is the same request, not a second record of it.
fn text_line(f: &AccessFields<'_>, clock: bool) -> String {
    let mut line = String::with_capacity(192);
    if clock {
        line.push('[');
        // The timestamp goes straight into the line: `DelayedFormat` is `Display`, so building
        // the stamp as its own `String` was one allocation per logged request for nothing.
        let _ = write!(&mut line, "{}", Local::now().format(TIME_STAMP));
        line.push_str("] ");
    }
    line.push_str(f.client);
    line.push_str(" - ");
    push_escaped(&mut line, f.user.unwrap_or("-"));
    line.push(' ');
    push_quoted_request(&mut line, f.method, f.path, f.proto);
    let _ = write!(&mut line, " {} {} ", f.status, f.sent);
    push_quoted(&mut line, f.referer.unwrap_or("-"));
    line.push(' ');
    push_quoted(&mut line, f.user_agent.unwrap_or("-"));
    // `rid=` leads the tail because it is what a line is looked up by, and it is written from the
    // number: formatting a 16-character `String` per request to hand `push_kv` a `&str` would be one
    // allocation the line does not need.
    let _ = write!(&mut line, " rid={:016x}", f.rid);
    // Next: it belongs to the request line just quoted, and a reader scanning for
    // "what did the client send" finds it next to the answer.
    if let Some(raw) = f.raw_target {
        push_kv(&mut line, "raw_target", raw);
    }
    push_kv(&mut line, "listener", f.listener);
    // Next to the entrance it came through: this is the name the client asked for, and the site
    // two fields later is what we made of it.
    push_kv_oneshot(&mut line, "host", f.host);
    push_kv(&mut line, "hostmatch", f.hostmatch);
    push_kv(&mut line, "site", f.site);
    push_kv_oneshot(&mut line, "location", f.location);
    push_kv(&mut line, "upstream", f.upstream);
    push_kv(&mut line, "backend", f.backend);
    line.push_str(" rt=");
    push_secs(&mut line, f.total_ms);
    line.push_str(" ut=");
    push_secs(&mut line, f.upstream_ms);
    let _ = write!(&mut line, " recv={} attempts={}", f.recv, f.attempts);
    // Who the client certificate said this was, next to the anomaly it may explain, and only the
    // subject when there is one: `mtls=ok` without a `mdn=` would be a contradiction, and `mtls=-`
    // on the plain listeners would be 100 % of the traffic.
    // Next to the client certificate: both answer "who said this request may pass", one from the
    // handshake and one from a service that saw the request itself.
    if let Some(auth) = f.auth {
        line.push_str(" auth=");
        line.push_str(auth);
    }
    push_kv(&mut line, "mtls", f.mtls);
    if let Some(dn) = f.client_dn {
        line.push_str(" mdn=");
        push_quoted(&mut line, dn);
    }
    if let Some(err) = f.err {
        line.push_str(" err=");
        push_quoted(&mut line, err);
    }
    line
}

/// The quoted `"METHOD path proto"` of nginx's combined format, escaped into the line itself.
fn push_quoted_request(dst: &mut String, method: &str, path: &str, proto: &str) {
    dst.push('"');
    for field in [method, path, proto] {
        push_escaped(dst, field);
        dst.push(' ');
    }
    dst.pop();
    dst.push('"');
}

/// nginx's `$request_time`: seconds with millisecond resolution, written in place.
fn push_secs(dst: &mut String, ms: u128) {
    let _ = write!(dst, "{}.{:03}", ms / 1000, ms % 1000);
}

/// JSON integers past `u64::MAX` need serde_json's `arbitrary_precision`, which is not on;
/// a request that ran for `u64::MAX` milliseconds (~580 million years) saturates.
fn millis(ms: u128) -> u64 {
    ms.try_into().unwrap_or(u64::MAX)
}

/// One JSON object, no pretty printing, no trailing newline: every [`AccessFields`] key plus
/// an RFC 3339 `time` with the local offset, in the order [the field table](docs/04-features.md)
/// lists them. Escaping (control characters included) is `serde_json`'s, not ours.
///
/// The entries are written straight into the output buffer. A `serde_json::Map` has to own every
/// key and every value before the first byte of text exists — 20 key strings, 20 value strings,
/// the tree that holds them, then the serialization pass over all of it — and this runs once per
/// logged request.
pub fn format_json(f: &AccessFields<'_>) -> String {
    let mut buf = Vec::with_capacity(512);
    match serde_json::to_writer(&mut buf, &Line(f)) {
        Ok(()) => String::from_utf8(buf)
            .unwrap_or_else(|_| "{\"error\":\"json is not utf-8\"}".to_string()),
        Err(err) => {
            // A map of strings and integers cannot fail to serialize; still emit one line.
            format!("{{\"error\":\"{err}\"}}")
        }
    }
}

/// [`AccessFields`] as the twenty-seven-key object, written as it is walked.
struct Line<'a>(&'a AccessFields<'a>);

impl serde::Serialize for Line<'_> {
    /// An absent optional field is `null`, so every line has the same shape for shippers.
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let f = self.0;
        let mut map = serializer.serialize_map(Some(27))?;
        map.serialize_entry("time", &Local::now().to_rfc3339())?;
        // The id is a number here too, but a shipper maps it as text: 16 hex digits never overflow
        // and never lose leading zeroes.
        map.serialize_entry("rid", &format!("{:016x}", f.rid))?;
        map.serialize_entry("listener", f.listener)?;
        map.serialize_entry("host", f.host)?;
        map.serialize_entry("hostmatch", f.hostmatch)?;
        map.serialize_entry("client", f.client)?;
        map.serialize_entry("site", f.site)?;
        map.serialize_entry("location", f.location)?;
        map.serialize_entry("method", f.method)?;
        map.serialize_entry("path", f.path)?;
        map.serialize_entry("raw_target", &f.raw_target)?;
        map.serialize_entry("proto", f.proto)?;
        map.serialize_entry("status", &f.status)?;
        map.serialize_entry("upstream", f.upstream)?;
        map.serialize_entry("backend", f.backend)?;
        map.serialize_entry("upstream_ms", &millis(f.upstream_ms))?;
        map.serialize_entry("total_ms", &millis(f.total_ms))?;
        map.serialize_entry("sent", &f.sent)?;
        map.serialize_entry("recv", &f.recv)?;
        map.serialize_entry("attempts", &f.attempts)?;
        map.serialize_entry("user", &f.user)?;
        map.serialize_entry("auth", &f.auth)?;
        map.serialize_entry("mtls", f.mtls)?;
        map.serialize_entry("client_dn", &f.client_dn)?;
        map.serialize_entry("referer", &f.referer)?;
        map.serialize_entry("user_agent", &f.user_agent)?;
        map.serialize_entry("err", &f.err)?;
        map.end()
    }
}

/// The access line for one finished request in one format.
///
/// A site has exactly one `format` ([`AccessLog`][crate::config::AccessLog] is a single value, not
/// a list), so the request path renders one line and hands it over by value — no `Vec` of lines,
/// no second pass to pick the format out.
pub fn line(format: LogFormat, f: &AccessFields<'_>) -> String {
    match format {
        LogFormat::Text => format_text(f),
        LogFormat::Json => format_json(f),
    }
}

/// The access line as the `slow` repeat prints it: every field, minus the leading `[clock] `.
/// The logger's own prefix carries the clock for every line it writes, so a bracketed stamp at
/// the head of the payload answered "when" twice, in two shapes, for the same second. JSON has
/// no such duplicate -- `time` is one key among the rest -- so it comes back as it is.
pub fn line_repeat(format: LogFormat, f: &AccessFields<'_>) -> String {
    match format {
        LogFormat::Json => format_json(f),
        LogFormat::Text => text_line(f, false),
    }
}

/// Where a queued line is headed. `Stderr` is the error log — and the access log of a site
/// with no `file`: one target, one buffer, one order, and the single writer thread keeps that
/// order across both kinds.
enum Sink {
    File(PathBuf),
    Stderr,
}

/// What the writer thread understands. Control messages ride the same channel as lines, which
/// is what makes `Reopen` land *after* the lines buffered before it — logrotate's whole
/// contract is queue order.
enum Msg {
    Line {
        sink: Sink,
        text: String,
    },
    /// Hand every buffered byte to the OS, then ack. The ack is what makes `flush`
    /// deterministic for tests; the writer's own timer covers production, so only tests
    /// construct this one.
    #[cfg(test)]
    Flush(mpsc::Sender<()>),
    /// Flush and forget every handle so the next write reopens each path.
    Reopen(mpsc::Sender<()>),
    /// Drain what is queued, flush, exit. The last message a shutting-down process sends.
    Bye,
}

/// The counters the writer thread owns. Separate from `LogFiles` so the thread holds an `Arc`
/// to *this* rather than to the registry that joins it: registry → thread → registry is a
/// cycle whose `Drop` never runs, and `Drop` is how tests flush.
#[derive(Default)]
struct Stats {
    /// Handles the writer currently holds open.
    open_files: AtomicUsize,
    /// Messages accepted and not yet applied. `SyncSender::len` reads as unstable here, and
    /// the exit drain needs this number anyway, so the producer counts in and the writer
    /// counts out.
    queued: AtomicUsize,
    /// Whether any buffer — a file's or stderr's — still holds bytes the OS has not been given.
    dirty: AtomicBool,
    /// Lines accepted and then thrown away, by why.
    dropped_queue: AtomicU64,
    dropped_disk: AtomicU64,
    dropped_stderr: AtomicU64,
}

/// The one registry the process logs through, once [`spawn`] has run. `metrics::render` reads
/// the counters through it; a process that never spawned one (tests, `--test`) renders nothing.
static GLOBAL: OnceLock<Arc<LogFiles>> = OnceLock::new();

/// One scrape's worth of writer counters.
pub struct LogStats {
    pub dropped_queue: u64,
    pub dropped_disk: u64,
    pub dropped_stderr: u64,
    pub queue_depth: usize,
    pub open_files: usize,
}

/// What a scrape sees of the log writer. `None` before [`spawn`] — and when the disk the logs
/// go to is the thing that failed, these series are the only signal left that says so.
pub fn stats() -> Option<LogStats> {
    let files = GLOBAL.get()?;
    Some(LogStats {
        dropped_queue: files.stats.dropped_queue.load(Ordering::Relaxed),
        dropped_disk: files.stats.dropped_disk.load(Ordering::Relaxed),
        dropped_stderr: files.stats.dropped_stderr.load(Ordering::Relaxed),
        queue_depth: files.stats.queued.load(Ordering::Relaxed),
        open_files: files.stats.open_files.load(Ordering::Relaxed),
    })
}

/// The access- and error-log writer: a bounded queue, one dedicated thread, and one
/// `BufWriter` per path living on that thread. Every public method is safe to call from a
/// request; none of them touches a disk, and none of them blocks on one.
///
/// A write failure can no longer reach the request that tripped over it — the request is long
/// gone by the time the bytes are — so failures are the writer's to report: [`RETRY_GAP`]
/// cools a path that failed, [`WARN_GAP`] spaces the warnings, and every discarded line is
/// counted for `GET /metrics`. A line the disk refused still reaches `GET /logs`, because the
/// live ring is published at acceptance.
pub struct LogFiles {
    tx: SyncSender<Msg>,
    stats: Arc<Stats>,
    /// Taken by [`LogFiles::shutdown`] or `Drop` so only one caller joins the thread.
    worker: Mutex<Option<JoinHandle<()>>>,
    /// Spacing state for the queue-full warning, which the *producer* side has to own.
    last_drop_warn: Mutex<Option<Instant>>,
    last_reopen_warn: Mutex<Option<Instant>>,
}

struct Failure {
    last_try: Instant,
    /// `None` until the first warning goes out for this path.
    last_warn: Option<Instant>,
    message: String,
}

/// Start the writer thread and return the registry every logger writes through.
///
/// Spawn *after* pingora has daemonized (`Server::bootstrap`): daemonization forks, and a
/// thread that existed before the fork does not exist after it.
pub fn spawn(flush_every: Option<Duration>) -> Arc<LogFiles> {
    let files = spawn_with(flush_every.unwrap_or(DEFAULT_FLUSH), QUEUE_LINES);
    let _ = GLOBAL.set(Arc::clone(&files));
    files
}

impl LogFiles {
    /// A writer on the production defaults, not registered as the global one. Tests use
    /// this; `cmd_run` uses [`spawn`] so `server.log_flush` applies and the counters reach
    /// `GET /metrics`.
    #[cfg(test)]
    pub fn new() -> Arc<LogFiles> {
        spawn_with(DEFAULT_FLUSH, QUEUE_LINES)
    }

    /// Accept one access line for `path` — "accepted", not "written": the disk is somebody
    /// else's problem now, see the struct docs. The `String` moves in; the request has no
    /// further use for it, and the writer must never look at a buffer a request thread owns.
    pub fn write(&self, path: &Path, line: String) {
        self.send(Sink::File(path.to_path_buf()), line);
    }

    /// Accept one error-log line. `Logger::log` calls this once `logger::attach` has run;
    /// before that the error log goes to the terminal directly, which is where a line written
    /// before daemonization belongs.
    pub fn write_stderr(&self, line: String) {
        self.send(Sink::Stderr, line);
    }

    fn send(&self, sink: Sink, text: String) {
        // Counted *before* the hand-off. The writer's `fetch_sub` is the first thing `apply`
        // does, so an increment after `try_send` can land after that decrement -- and
        // `fetch_sub` on an `AtomicUsize` wraps, which would put 18446744073709551615 into
        // `orbweb_log_queue_depth` for a moment.
        self.stats.queued.fetch_add(1, Ordering::Relaxed);
        match self.tx.try_send(Msg::Line { sink, text }) {
            Ok(()) => {}
            Err(TrySendError::Full(msg)) => {
                self.stats.queued.fetch_sub(1, Ordering::Relaxed);
                // Full means the disk is slower than the traffic. Dropping the newest line is
                // the nginx contract — a log never delays a request — and the counter is what
                // an operator finds on `GET /metrics` when the files come up short.
                self.stats.dropped_queue.fetch_add(1, Ordering::Relaxed);
                self.warn_queue_full();
                let _ = msg;
            }
            Err(TrySendError::Disconnected(msg)) => {
                // Only reachable after `Bye`, while the process is on its way out: a line a
                // finishing proxy still produces is written where it stands rather than lost.
                self.stats.queued.fetch_sub(1, Ordering::Relaxed);
                if let Msg::Line { sink, text } = msg {
                    match sink {
                        Sink::File(path) => {
                            let _ = sync_append(&path, &text);
                        }
                        Sink::Stderr => eprintln!("{text}"),
                    }
                }
            }
        }
    }

    /// Say "the queue is full" at most once per [`WARN_GAP`]. Direct to fd 2 plus the live
    /// ring, for the same reason the writer's own warnings are: the ring is memory, and when
    /// the disk is the failure it is the only reader left.
    fn warn_queue_full(&self) {
        let mut last = self
            .last_drop_warn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        if last.is_some_and(|at| now.duration_since(at) < WARN_GAP) {
            return;
        }
        *last = Some(now);
        let line = format!(
            "orbweb: log queue full ({} lines dropped so far): the disk cannot keep up with the traffic",
            self.stats.dropped_queue.load(Ordering::Relaxed)
        );
        // Prefixed like every other line on fd 2: under journald this is the one warning that
        // says the disk cannot keep up, and an unprefixed line is invisible to a monitor
        // built on `journalctl -p warning`.
        eprintln!(
            "{}",
            crate::logger::stderr_line(log::Level::Warn, &line, crate::logger::under_journal())
        );
        crate::live::publish(crate::live::ERROR, &line);
    }

    /// Whether any line is still waiting — in the queue or in a buffer. The exit drain polls
    /// this to stop as soon as the proxy has gone quiet instead of waiting out a fixed window.
    pub fn dirty(&self) -> bool {
        self.stats.dirty.load(Ordering::Relaxed) || self.stats.queued.load(Ordering::Relaxed) > 0
    }

    /// Hand every buffered line to the OS, keeping the handles open. Blocks until the writer
    /// has acked (or [`ACK_TIMEOUT`] passed against a hung disk); the ack round trip is what
    /// makes the writer's async behavior testable. Production flushing is the writer
    /// thread's own timer's job (`server.log_flush`), so this is a test seam.
    #[cfg(test)]
    pub fn flush(&self) {
        let _ = self.control(Msg::Flush);
    }

    /// Flush and forget every handle so the next write reopens each path — what logrotate
    /// needs after it has moved an access log away (nginx's `kill -USR1`). The ack means the
    /// old inode's bytes are the OS's by the time this returns; a rotation racing that window
    /// loses nothing append mode would not have lost anyway.
    pub fn reopen(&self) {
        if self.control(Msg::Reopen) {
            return;
        }
        // The queue was full or the writer never acked, and a saturated queue is exactly the
        // moment a rotation is likely to be running. Silent failure here means appending to the
        // moved-away inode forever, so this is said where the writer's own warnings are said.
        let mut last = self
            .last_reopen_warn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        if last.is_some_and(|at| now.duration_since(at) < WARN_GAP) {
            return;
        }
        *last = Some(now);
        let line = "orbweb: a log reopen did not reach the writer thread within 5s: log files may \
                    still be appended to descriptors logrotate has moved away";
        eprintln!(
            "{}",
            crate::logger::stderr_line(log::Level::Warn, line, crate::logger::under_journal())
        );
        crate::live::publish(crate::live::ERROR, line);
    }

    /// Hand a control message to the writer and wait for its ack; whether that completed.
    fn control(&self, make: impl FnOnce(mpsc::Sender<()>) -> Msg) -> bool {
        let (ack, done) = mpsc::channel();
        if !self.send_with_deadline(make(ack)) {
            return false;
        }
        done.recv_timeout(ACK_TIMEOUT).is_ok()
    }

    /// `SyncSender::send_timeout` is not a stable method; this is one with a `try_send`
    /// loop. A control message that cannot get in within [`ACK_TIMEOUT`] is a writer stuck
    /// on a hung disk, and its caller goes back to what it was doing.
    fn send_with_deadline(&self, msg: Msg) -> bool {
        let deadline = Instant::now() + ACK_TIMEOUT;
        let mut msg = msg;
        loop {
            // Counted before the hand-off, for the reason spelled out in [`LogWriterHandle::send`].
            self.stats.queued.fetch_add(1, Ordering::Relaxed);
            match self.tx.try_send(msg) {
                Ok(()) => return true,
                Err(TrySendError::Full(m)) => {
                    self.stats.queued.fetch_sub(1, Ordering::Relaxed);
                    if Instant::now() >= deadline {
                        return false;
                    }
                    msg = m;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TrySendError::Disconnected(m)) => {
                    // The writer is gone; dropping the ack releases the waiter at once.
                    self.stats.queued.fetch_sub(1, Ordering::Relaxed);
                    drop(m);
                    return false;
                }
            }
        }
    }

    /// Distinct log files the writer holds open. Test seam; `GET /metrics` publishes the
    /// same number through [`stats`].
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.stats.open_files.load(Ordering::Relaxed)
    }

    /// Lines dropped since start-up: (queue full, disk, stderr). Test seam for the same
    /// counters [`stats`] exposes.
    #[cfg(test)]
    pub fn dropped(&self) -> (u64, u64, u64) {
        (
            self.stats.dropped_queue.load(Ordering::Relaxed),
            self.stats.dropped_disk.load(Ordering::Relaxed),
            self.stats.dropped_stderr.load(Ordering::Relaxed),
        )
    }

    /// Hand over the tail and stop the writer: the last act of the `onexit` drain task, and
    /// what `Drop` does for the processes that *do* run destructors (tests, `--test`) —
    /// pingora's `process::exit` does not.
    pub fn shutdown(&self) {
        let _ = self.send_with_deadline(Msg::Bye);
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
            // `join` on a finished thread is immediate; a hung one is left alone — a writer
            // stuck in a kernel write must not hold the process past its exit deadline.
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for LogFiles {
    fn drop(&mut self) {
        // Hand over the buffered tail; a log that cannot be flushed must not panic on exit.
        self.shutdown();
    }
}

/// The exit registry's half of the writer: keep flushing while the proxy finishes its last
/// requests, then send `Bye` and wait for the thread.
pub struct LogDrain {
    files: Arc<LogFiles>,
}

impl LogDrain {
    pub fn new(files: Arc<LogFiles>) -> LogDrain {
        LogDrain { files }
    }
}

impl crate::onexit::DrainTask for LogDrain {
    fn name(&self) -> &'static str {
        "log writer"
    }

    fn drain(&self) -> bool {
        !self.files.dirty()
    }

    fn finish(&self) {
        self.files.shutdown();
    }
}

fn spawn_with(every: Duration, capacity: usize) -> Arc<LogFiles> {
    let (tx, rx) = mpsc::sync_channel(capacity);
    let stats = Arc::new(Stats::default());
    let writer = Writer {
        files: HashMap::new(),
        failures: HashMap::new(),
        err_buf: Vec::with_capacity(FLUSH_BYTES),
        err_lines: 0,
        stats: Arc::clone(&stats),
    };
    let worker = std::thread::Builder::new()
        .name("log-writer".to_string())
        .spawn(move || writer.run(rx, every))
        .expect("one thread per process is not a resource limit");
    Arc::new(LogFiles {
        tx,
        stats,
        worker: Mutex::new(Some(worker)),
        last_drop_warn: Mutex::new(None),
        last_reopen_warn: Mutex::new(None),
    })
}

/// One line, straight to the path, for the window after `Bye` where a finishing proxy still
/// logs. Append mode, no buffer: this is a last word, not a stream.
fn sync_append(path: &Path, line: &str) -> std::io::Result<()> {
    let mut file = open_append(path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")
}

/// The writer thread's half: everything the disk touches, reachable only from that thread.
/// The failure bookkeeping that used to sit behind two global locks — one lock per request to
/// answer "no" for a disk that never failed — is thread-local state now.
struct Writer {
    files: HashMap<PathBuf, BufWriter<File>>,
    /// Last failure per path: a broken path cools for [`RETRY_GAP`] instead of seeing one
    /// `open` per line, and [`WARN_GAP`] spaces its warnings.
    failures: HashMap<PathBuf, Failure>,
    err_buf: Vec<u8>,
    /// Lines inside `err_buf`, so a dropped buffer can be counted in lines, not bytes.
    err_lines: usize,
    stats: Arc<Stats>,
}

impl Writer {
    fn run(mut self, rx: Receiver<Msg>, every: Duration) {
        let mut bye = false;
        while !bye {
            // One message, or one tick of the flush timer. The timer is what bounds the age
            // of buffered bytes when traffic keeps the queue from ever draining.
            match rx.recv_timeout(every) {
                Ok(msg) => bye = self.apply(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // Then everything already queued, so a busy producer feeds one big batch per
            // syscall round instead of one line at a time.
            loop {
                match rx.try_recv() {
                    Ok(msg) => bye |= self.apply(msg),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        bye = true;
                        break;
                    }
                }
            }
            // Queue empty: hand over what is buffered. Idle latency is ≈ 0 — `tail -f` never
            // waits for the timer; batching only kicks in under sustained load, which is
            // exactly nginx's `buffer=… flush=…` split.
            self.flush_all();
            if !bye {
                // Sleeping here is free once per burst and expensive once per line: the
                // wake costs the first producer of the next batch a futex syscall, and
                // under sustained logging the gap between lines is only microseconds
                // wide. Spin the gap out on the producer's counter — an atomic load, not
                // the queue's lock, so spinning never delays a sender — and sleep only
                // once traffic has actually stopped.
                let until = Instant::now() + SPIN_WINDOW;
                while self.stats.queued.load(Ordering::Relaxed) == 0 && Instant::now() < until {
                    std::hint::spin_loop();
                }
            }
        }
        // After `Bye` the lines accepted before it are already ahead in the channel; a line a
        // finishing proxy adds behind it still gets this one last pass.
        while let Ok(msg) = rx.try_recv() {
            self.apply(msg);
        }
        self.flush_all();
    }

    /// One message. Returns whether this was `Bye`.
    fn apply(&mut self, msg: Msg) -> bool {
        self.stats.queued.fetch_sub(1, Ordering::Relaxed);
        match msg {
            Msg::Line { sink, text } => self.write_line(sink, &text),
            #[cfg(test)]
            Msg::Flush(ack) => {
                self.flush_all();
                let _ = ack.send(());
            }
            Msg::Reopen(ack) => {
                self.flush_all();
                self.files.clear();
                // A rotation usually fixes the thing that failed — the directory came back,
                // the disk found space. The next write must try the fresh path, not sit out a
                // cooldown inherited from the file that just moved away.
                self.failures.clear();
                self.stats.open_files.store(0, Ordering::Relaxed);
                let _ = ack.send(());
            }
            Msg::Bye => return true,
        }
        false
    }

    fn write_line(&mut self, sink: Sink, text: &str) {
        match sink {
            Sink::Stderr => {
                if self.err_buf.len() + text.len() + 1 > ERR_BUF_CAP {
                    // The disk the error log lives on is the thing that failed; growing the
                    // buffer without bound for a disk that may never come back trades a stall
                    // for an OOM. Oldest lines go first — the newest ones are the diagnosis.
                    self.stats
                        .dropped_stderr
                        .fetch_add(self.err_lines as u64, Ordering::Relaxed);
                    self.err_buf.clear();
                    self.err_lines = 0;
                }
                self.err_buf.extend_from_slice(text.as_bytes());
                self.err_buf.push(b'\n');
                self.err_lines += 1;
            }
            Sink::File(path) => {
                if self
                    .failures
                    .get(&path)
                    .is_some_and(|f| f.last_try.elapsed() < RETRY_GAP)
                {
                    self.stats.dropped_disk.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if !self.files.contains_key(&path) {
                    match open_append(&path) {
                        Ok(file) => {
                            self.files
                                .insert(path.clone(), BufWriter::with_capacity(FLUSH_BYTES, file));
                        }
                        Err(e) => {
                            self.fail(&path, &e.to_string());
                            self.stats.dropped_disk.fetch_add(1, Ordering::Relaxed);
                            return;
                        }
                    }
                }
                let Some(writer) = self.files.get_mut(&path) else {
                    return;
                };
                let mut result = writer
                    .write_all(text.as_bytes())
                    .and_then(|()| writer.write_all(b"\n"));
                if result.is_ok() && writer.buffer().len() >= FLUSH_BYTES {
                    result = writer.flush();
                }
                if let Err(e) = result {
                    // The handle goes away and its buffered bytes with it — a `BufWriter`
                    // whose write failed discards its buffer — which is the same ≤ 64 KiB a
                    // `kill -9` loses. The next write reopens: the file was probably rotated
                    // or unlinked, and appending to a detached inode forever is the worse bug.
                    self.files.remove(&path);
                    self.fail(&path, &e.to_string());
                    self.stats.dropped_disk.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    fn flush_all(&mut self) {
        let mut failed: Vec<(PathBuf, String)> = Vec::new();
        for (path, writer) in self.files.iter_mut() {
            if !writer.buffer().is_empty() && writer.flush().is_err() {
                failed.push((path.clone(), "flush failed".to_string()));
            }
        }
        for (path, message) in failed {
            self.files.remove(&path);
            self.fail(&path, &message);
            self.stats.dropped_disk.fetch_add(1, Ordering::Relaxed);
        }
        if !self.err_buf.is_empty() {
            if std::io::stderr().write_all(&self.err_buf).is_err() {
                // The error log's own target is what failed; there is nobody left to tell.
                // The counter is the report.
                self.stats
                    .dropped_stderr
                    .fetch_add(self.err_lines as u64, Ordering::Relaxed);
            }
            self.err_buf.clear();
            self.err_lines = 0;
        }
        self.stats
            .open_files
            .store(self.files.len(), Ordering::Relaxed);
        self.stats.dirty.store(
            self.files.values().any(|w| !w.buffer().is_empty()),
            Ordering::Relaxed,
        );
    }

    /// Remember that `path` failed and say so, at most once per [`WARN_GAP`]. Not
    /// `log::warn!`: the warning would ride the queue this very thread drains, and when the
    /// error log shares the broken disk every warning fails into another one. fd 2 directly,
    /// plus the live ring so `GET /logs` still sees it when the error log cannot.
    fn fail(&mut self, path: &Path, message: &str) {
        let now = Instant::now();
        let spaced_out = self
            .failures
            .get(path)
            .and_then(|f| f.last_warn)
            .is_some_and(|at| now.duration_since(at) < WARN_GAP);
        self.failures
            .entry(path.to_path_buf())
            .and_modify(|f| {
                f.last_try = now;
                f.message = message.to_string();
            })
            .or_insert_with(|| Failure {
                last_try: now,
                last_warn: None,
                message: message.to_string(),
            });
        if spaced_out {
            return;
        }
        if let Some(failure) = self.failures.get_mut(path) {
            failure.last_warn = Some(now);
        }
        let line = format!("{}: log write failed: {message}", path.display());
        eprintln!(
            "{}",
            crate::logger::stderr_line(log::Level::Warn, &line, crate::logger::under_journal())
        );
        crate::live::publish(crate::live::ERROR, &line);
    }
}

/// Create the configured parent directories lazily, then open in append mode so a restart
/// or a reopen after an error never truncates an existing log.
fn open_append(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    // Only the tests build a parsed copy of a line; the request path never touches `Value`.
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn the_repeat_drops_the_clock_the_access_line_leads_with() {
        let f = fields();
        let full = line(LogFormat::Text, &f);
        let repeat = line_repeat(LogFormat::Text, &f);
        assert!(full.starts_with('['), "{full}");
        assert!(
            !repeat.starts_with('['),
            "the repeat has to leave the clock to the logger's prefix: {repeat}"
        );
        // Same fields, same order: the repeat is the same request, not a second record of it.
        assert!(full.ends_with(&repeat), "{full} vs {repeat}");
        // JSON has no leading clock to drop -- `time` is one key among the rest.
        let j = line_repeat(LogFormat::Json, &f);
        assert!(j.starts_with('{') && j.contains("\"time\""), "{j}");
    }

    /// The client-certificate pair renders in both shapes, and the subject survives a DN full of
    /// commas and spaces -- which is what a real DN is made of, and what would break a line if it
    /// went in unquoted.
    #[test]
    fn an_accepted_client_certificate_is_written_in_both_formats() {
        let mut f = fields();
        f.mtls = "ok";
        f.client_dn = Some("CN=bot,O=lab,DC=example,DC=test");
        let text = line(LogFormat::Text, &f);
        assert!(
            text.contains(r#" mtls=ok mdn="CN=bot,O=lab,DC=example,DC=test" "#)
                || text.ends_with(r#" mdn="CN=bot,O=lab,DC=example,DC=test""#),
            "the subject has to arrive quoted: {text}"
        );
        let entry: Value =
            serde_json::from_str(&line(LogFormat::Json, &f)).expect("one JSON object");
        let entry = entry.as_object().expect("JSON object");
        assert_eq!(entry["mtls"], "ok");
        assert_eq!(entry["client_dn"], "CN=bot,O=lab,DC=example,DC=test");
    }

    /// A listener that never asks is the common case and must not gain a subject, and a client that
    /// sent nothing must not look like an identity: both leave `client_dn` null rather than empty,
    /// so a shipper's `client_dn is null` means "nobody was identified" either way.
    #[test]
    fn an_unasked_or_unanswered_handshake_carries_no_identity() {
        for (mtls, dn) in [("-", None), ("none", None)] {
            let mut f = fields();
            f.mtls = mtls;
            f.client_dn = dn;
            let text = line(LogFormat::Text, &f);
            assert!(text.contains(&format!(" mtls={mtls}")), "{text}");
            assert!(!text.contains("mdn="), "no subject, no field: {text}");
            let entry: Value =
                serde_json::from_str(&line(LogFormat::Json, &f)).expect("one JSON object");
            assert_eq!(entry["client_dn"], Value::Null);
        }
    }

    /// A fixed request: every formatting test asserts on this exact data.
    fn fields() -> AccessFields<'static> {
        AccessFields {
            auth: None,
            rid: 0x0123_4567_89ab_cdef,
            listener: "http",
            client: "203.0.113.7:52134",
            host: "example.com",
            hostmatch: "name",
            site: "example.com",
            location: "/api",
            method: "GET",
            path: "/api/v1/items?page=2",
            raw_target: None,
            proto: "HTTP/1.1",
            status: 200,
            upstream: "api",
            backend: "10.0.0.2:8080",
            upstream_ms: 100,
            total_ms: 123,
            sent: 1234,
            recv: 42,
            attempts: 2,
            mtls: "-",
            client_dn: None,
            user: Some("bob"),
            referer: Some("https://example.com/"),
            user_agent: Some("curl/8.0"),
            err: None,
        }
    }

    /// The log is the only place the client's own spelling can still be read, and only for the
    /// requests where normalisation had something to change -- `//admin` is exactly the spelling an
    /// operator is looking for when a guard did not fire the way they expected.
    #[test]
    fn the_clients_own_spelling_is_reported_only_when_it_was_changed() {
        let plain = line(LogFormat::Text, &fields());
        assert!(!plain.contains("raw_target"), "{plain}");

        let mut f = fields();
        f.raw_target = Some("//api/v1/items?page=2");
        let text = line(LogFormat::Text, &f);
        assert!(
            text.contains(" raw_target=//api/v1/items?page=2 listener=http "),
            "{text}"
        );

        let json: Value = serde_json::from_str(&line(LogFormat::Json, &f)).expect("json");
        assert_eq!(json["raw_target"], "//api/v1/items?page=2");
        let json: Value = serde_json::from_str(&line(LogFormat::Json, &fields())).expect("json");
        assert!(
            json["raw_target"].is_null(),
            "the key is always there, so shippers keep one mapping"
        );
    }

    /// `host=` 是客户端自己要的那个名字:兜底 404 只有配上它才知道是谁要的。而它是客户端可控的串,
    /// 所以换行与引号不能原样落进去 —— 一发请求不能伪造出第二行。
    #[test]
    fn the_requested_host_is_logged_and_escaped() {
        let text = line(LogFormat::Text, &fields());
        assert!(
            text.contains(" listener=http host=example.com hostmatch=name site=example.com "),
            "{text}"
        );
        let json: Value = serde_json::from_str(&line(LogFormat::Json, &fields())).expect("json");
        assert_eq!(json["host"], "example.com");

        // 没有 Host 也没有绝对 URI:一个 `-`,行仍然完整。
        let mut f = fields();
        f.host = "-";
        f.hostmatch = "catchall";
        f.site = "catchall";
        let text = line(LogFormat::Text, &f);
        assert!(
            text.contains(" host=- hostmatch=catchall site=catchall "),
            "{text}"
        );

        // 转义按字符来:CR 与 LF 各自变成两行的可见形式,引号前面加反斜杠。
        f.host = "a\r\nb\"c";
        let text = line(LogFormat::Text, &f);
        assert!(!text.contains("\r\n"), "{text}");
        assert!(
            text.contains(r#" host=a\r\nb\"c hostmatch=catchall site=catchall "#),
            "{text}"
        );
    }

    /// 名字与 location 里的空格写成 `\x20`:空格是这一行的分隔符,原样写出去会把后面每一格都往后挪
    /// 一位(`Host: a b` 是合法报文,而且多半是个没配的名字,正好落在要读 `host=` 的那一类行上)。
    #[test]
    fn a_space_in_a_value_stays_inside_its_own_field() {
        let mut spaced = fields();
        spaced.host = "a b";
        spaced.location = "/sub dir/";
        let line = format_text(&spaced);
        assert!(
            line.contains(r" host=a\x20b hostmatch=name site="),
            "raw: {line}"
        );
        assert!(
            line.contains(r" location=/sub\x20dir/ upstream="),
            "raw: {line}"
        );
        // 按空格切出来的格数不变:多一个空格就多一列,那才是这条断言要拦的东西。
        let mut plain = fields();
        plain.host = "plain";
        plain.location = "/sub/";
        assert_eq!(
            line.split(' ').count(),
            format_text(&plain).split(' ').count(),
            "带空格的两格不许改变列数"
        );
    }

    /// `rid=` 是这一发请求的编号,也是客户端拿到的那个响应头的值:十六进制 16 位定宽,前导零不能丢
    /// —— 对方念一个 `7` 过来,日志里得是 `0000000000000007` 才找得着。
    #[test]
    fn the_request_id_is_a_fixed_width_hex_number_on_both_shapes() {
        let text = line(LogFormat::Text, &fields());
        assert!(text.contains(" rid=0123456789abcdef "), "{text}");

        let mut f = fields();
        f.rid = 7;
        let text = line(LogFormat::Text, &f);
        assert!(text.contains(" rid=0000000000000007 "), "{text}");
        assert!(
            text.contains("\"curl/8.0\" rid=0000000000000007 listener="),
            "the id leads the key=value tail: {text}"
        );
        let json: Value = serde_json::from_str(&line(LogFormat::Json, &f)).expect("json");
        assert_eq!(json["rid"], "0000000000000007");
    }

    /// A unique scratch directory below the system temp dir; tests run in parallel.
    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "orbweb-logging-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn text_line_leads_with_the_timestamp_then_the_combined_tail() {
        let line = line(LogFormat::Text, &fields());
        // The timestamp is the only non-deterministic part: assert around it, exactly.
        let (stamp, rest) = line
            .split_once("] ")
            .expect("the line opens with a bracketed stamp");
        let stamp = stamp.strip_prefix('[').expect("the timestamp is bracketed");
        chrono::NaiveDateTime::parse_from_str(stamp, TIME_STAMP)
            .expect("the stamp is `YYYY-MM-DD HH:MM:SS +HHMM`");
        assert_eq!(
            rest,
            "203.0.113.7:52134 - bob \"GET /api/v1/items?page=2 HTTP/1.1\" 200 1234 \
             \"https://example.com/\" \"curl/8.0\" rid=0123456789abcdef listener=http \
             host=example.com hostmatch=name site=example.com location=/api \
             upstream=api backend=10.0.0.2:8080 rt=0.123 ut=0.100 recv=42 attempts=2 mtls=-"
        );
        assert!(!line.ends_with('\n'));
    }

    #[test]
    fn text_line_shows_absent_fields_as_dash() {
        let mut f = fields();
        f.user = None;
        f.referer = None;
        f.user_agent = None;
        f.err = Some("upstream timed out");
        let line = format_text(&f);
        assert!(line.starts_with('['));
        assert!(line.contains("] 203.0.113.7:52134 - - \""));
        assert!(line.contains("\"-\" \"-\" rid=0123456789abcdef listener=http"));
        assert!(line.ends_with(" attempts=2 mtls=- err=\"upstream timed out\""));
    }

    #[test]
    fn text_line_escapes_quotes_and_backslashes_like_nginx() {
        let mut f = fields();
        f.user_agent = Some("Gecko/1.0 (win\\3.1) \"test\"");
        f.err = Some("read timeout");
        let line = format_text(&f);
        assert!(
            line.contains(
                " \"Gecko/1.0 (win\\\\3.1) \\\"test\\\"\" rid=0123456789abcdef listener=http"
            ),
            "raw: {line}"
        );
        assert!(line.ends_with(" err=\"read timeout\""));
    }

    #[test]
    fn text_line_keeps_a_newline_in_the_user_agent_from_splitting_it() {
        let mut f = fields();
        f.user_agent = Some("curl/8\r\nINJECTED 1 1 \"-\" \"-\"");
        f.referer = Some("a\x01b");
        let line = format_text(&f);
        assert_eq!(line.lines().count(), 1);
        assert!(!line.contains('\n') && !line.contains('\r'));
        assert!(line.contains("curl/8\\r\\nINJECTED"));
        // Other control characters become visible hex escapes.
        assert!(line.contains("\"a\\x01b\""));
    }

    #[test]
    fn every_format_line_is_one_line_and_well_formed() {
        let text = line(LogFormat::Text, &fields());
        assert!(text.starts_with('['));
        assert!(text.contains("] 203.0.113.7:52134 - bob "));
        let entry: Value =
            serde_json::from_str(&line(LogFormat::Json, &fields())).expect("json line");
        assert_eq!(entry["site"], Value::String("example.com".into()));
        for line in [text, line(LogFormat::Json, &fields())] {
            assert_eq!(line.lines().count(), 1, "one line per format");
        }
    }

    #[test]
    fn json_line_parses_back_with_the_expected_fields() {
        let raw = line(LogFormat::Json, &fields());
        assert_eq!(raw.lines().count(), 1);
        let entry: Value = serde_json::from_str(&raw).expect("one JSON object");
        let entry = entry.as_object().expect("JSON object");
        let want = |k: &str| entry.get(k).and_then(Value::as_u64).unwrap_or_default();
        assert_eq!(want("status"), 200);
        assert_eq!(want("sent"), 1234);
        assert_eq!(want("recv"), 42);
        assert_eq!(want("attempts"), 2);
        assert_eq!(want("total_ms"), 123);
        assert_eq!(want("upstream_ms"), 100);
        let want_str = |k: &str| entry.get(k).and_then(Value::as_str).unwrap_or_default();
        assert_eq!(want_str("listener"), "http");
        assert_eq!(want_str("client"), "203.0.113.7:52134");
        assert_eq!(want_str("site"), "example.com");
        assert_eq!(want_str("hostmatch"), "name");
        assert_eq!(want_str("location"), "/api");
        assert_eq!(want_str("method"), "GET");
        assert_eq!(want_str("path"), "/api/v1/items?page=2");
        assert_eq!(want_str("proto"), "HTTP/1.1");
        assert_eq!(want_str("upstream"), "api");
        assert_eq!(want_str("backend"), "10.0.0.2:8080");
        assert_eq!(want_str("user"), "bob");
        assert_eq!(want_str("referer"), "https://example.com/");
        assert_eq!(want_str("user_agent"), "curl/8.0");
        assert_eq!(entry["err"], Value::Null);
        // 这个夹具没有 `auth_request`,所以这一格是 `null` 而不是被省掉:每一行的形状对得上,
        // 收日志的那边才敢按固定映射走。
        assert_eq!(entry["auth"], Value::Null);
        let time = want_str("time");
        chrono::DateTime::parse_from_rfc3339(time).expect("time is RFC 3339 with an offset");
        assert_eq!(entry.len(), 27);

        // The keys come out in the order the field table in `docs/04-features.md` lists them, not
        // in the order a `Map` sorts them into, so the line read left to right matches the table an
        // operator configured the shipper against.
        let mut at = 0usize;
        for key in [
            "time",
            "rid",
            "listener",
            "host",
            "hostmatch",
            "client",
            "site",
            "location",
            "method",
            "path",
            "proto",
            "status",
            "upstream",
            "backend",
            "upstream_ms",
            "total_ms",
            "sent",
            "recv",
            "attempts",
            "user",
            "auth",
            "referer",
            "user_agent",
            "err",
        ] {
            let pat = format!("\"{key}\":");
            let found = raw[at..]
                .find(&pat)
                .unwrap_or_else(|| panic!("`{key}` is missing or out of order in {raw}"));
            at += found + pat.len();
        }
    }

    #[test]
    fn json_line_round_trips_hostile_header_bytes() {
        let mut f = fields();
        f.user_agent = Some("a\"b\\c\n\x01\x7f\u{1f600}");
        f.referer = Some("\ttabbed");
        let raw = format_json(&f);
        assert_eq!(raw.lines().count(), 1, "raw: {raw}");
        let entry: Value = serde_json::from_str(&raw).expect("still valid JSON");
        assert_eq!(
            entry["user_agent"],
            Value::String("a\"b\\c\n\x01\x7f\u{1f600}".into())
        );
        assert_eq!(entry["referer"], Value::String("\ttabbed".into()));
    }

    #[test]
    fn log_files_appends_and_creates_missing_parents() {
        let dir = temp_dir("append");
        let path = dir.join("sites").join("example.com").join("access.log");
        let files = LogFiles::new();
        assert_eq!(files.len(), 0);
        files.write(&path, "first".into());
        files.write(&path, "second".into());
        // The ack round trip is the synchronization: when `flush` returns, the bytes are the
        // OS's, and what the file holds is what the writer promised.
        files.flush();
        assert_eq!(files.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&path).expect("log file"),
            "first\nsecond\n"
        );
        drop(files);

        // A fresh registry appends instead of truncating, and `Drop` hands the tail over
        // without an explicit flush.
        let files = LogFiles::new();
        files.write(&path, "third".into());
        drop(files);
        assert_eq!(
            std::fs::read_to_string(&path).expect("log file"),
            "first\nsecond\nthird\n"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn log_files_reopen_reopens_paths_for_logrotate() {
        let dir = temp_dir("reopen");
        let path = dir.join("access.log");
        let files = LogFiles::new();
        files.write(&path, "before".into());
        files.reopen();
        assert_eq!(files.len(), 0, "reopen must forget every handle");
        std::fs::rename(&path, dir.join("access.log.1")).expect("rotate the log away");
        files.write(&path, "after".into());
        drop(files);
        assert_eq!(
            std::fs::read_to_string(dir.join("access.log.1")).expect("rotated log"),
            "before\n",
            "the ack means the old inode's bytes were the OS's before the rename"
        );
        assert_eq!(std::fs::read_to_string(&path).expect("new log"), "after\n");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn log_files_flushes_a_line_bigger_than_the_buffer() {
        let dir = temp_dir("big");
        let path = dir.join("big.log");
        let files = LogFiles::new();
        let big = "x".repeat(FLUSH_BYTES);
        files.write(&path, big);
        files.flush();
        // The writer never holds more than the buffer for one file: with a line as big as
        // the buffer, those bytes are on disk while the handle is still open.
        let total = std::fs::metadata(&path).expect("log file").len();
        assert_eq!(
            total,
            FLUSH_BYTES as u64 + 1,
            "the oversized line and its newline both reach the file"
        );
        drop(files);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_broken_path_drops_lines_and_counts_them_instead_of_failing_the_writer() {
        let dir = temp_dir("error");
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let blocker = dir.join("not-a-directory");
        std::fs::write(&blocker, b"x").expect("placeholder file");
        let path = blocker.join("access.log");
        let files = LogFiles::new();
        files.write(&path, "line".into());
        files.flush();
        assert!(!path.exists(), "a path whose parent is a file never opens");
        assert_eq!(
            files.len(),
            0,
            "a path that never opened must not be cached"
        );
        assert_eq!(
            files.dropped(),
            (0, 1, 0),
            "the line was accepted, then dropped with its path, and counted"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn shutdown_hands_the_queued_tail_over() {
        let dir = temp_dir("bye");
        let path = dir.join("access.log");
        let files = LogFiles::new();
        for i in 0..100 {
            files.write(&path, format!("line {i}"));
        }
        // `Bye` rides the queue behind everything accepted before it, and the join inside
        // `shutdown` means the tail is on disk by the time it returns.
        files.shutdown();
        let text = std::fs::read_to_string(&path).expect("log file");
        assert_eq!(text.lines().count(), 100);
        assert!(
            text.starts_with("line 0\n") && text.ends_with("line 99\n"),
            "queue order survives the drain"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
