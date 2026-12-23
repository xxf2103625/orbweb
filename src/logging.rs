//! Access-log line building and per-site log files.
//!
//! [`line`] renders one finished request into one line per configured format — nginx
//! `combined`-like text and/or a JSON object — and [`LogFiles`] appends those lines to one
//! file per path, keeping the handles open for the life of the process.
//!
//! Flush policy: a file is buffered in memory and handed to the OS once [`FLUSH_BYTES`] has
//! piled up for it, the same trade nginx makes with `access_log … buffer=64k`. A `kill -9`
//! can therefore lose at most the bytes still sitting in that in-memory buffer — the last
//! ≤ 64 KiB of that one file, and only for it. The registry is a `static`, so it is never
//! dropped: the maintenance service flushes every second and drains once more on shutdown.
//! Nothing is `fsync`ed, so a kernel crash can lose whatever the OS had not written back.
//! A caller can cap that loss by time instead of by bytes with [`LogFiles::flush`] (nginx's
//! `flush=…`); [`LogFiles::reopen`] flushes and reopens every path, which is what logrotate
//! needs after it moves a log away (nginx's `USR1`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;
use serde_json::{Map, Number, Value};

use crate::config::LogFormat;

/// nginx's `$time_local`, e.g. `23/Dec/2026:10:11:12 +0800`.
const TIME_LOCAL: &str = "%d/%b/%Y:%H:%M:%S %z";

/// Bytes buffered per file before its lines are handed to the OS.
const FLUSH_BYTES: usize = 64 * 1024;

/// Everything a finished request knows. The caller fills it; this module only formats it.
pub struct AccessFields<'a> {
    pub listener: &'a str,
    /// `ip:port` of the downstream connection.
    pub client: &'a str,
    pub site: &'a str,
    /// Matched location pattern.
    pub location: &'a str,
    pub method: &'a str,
    /// Path plus query as requested.
    pub path: &'a str,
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

/// nginx's `$request_time`: seconds with millisecond resolution.
fn secs(ms: u128) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// nginx `combined`: `client - user [time] "METHOD path proto" status sent "referer" "ua"`,
/// then a `key=value` tail (`listener= site= location= upstream= backend= rt= ut= recv=
/// attempts=`, plus `err="…"` when the request failed). One line, no trailing newline; the
/// timestamp is taken here, i.e. when the request finished.
pub fn format_text(f: &AccessFields<'_>) -> String {
    let mut line = String::with_capacity(192);
    line.push_str(f.client);
    line.push_str(" - ");
    push_escaped(&mut line, f.user.unwrap_or("-"));
    line.push_str(" [");
    let stamp = Local::now().format(TIME_LOCAL).to_string();
    line.push_str(&stamp);
    line.push_str("] ");
    push_quoted(&mut line, &format!("{} {} {}", f.method, f.path, f.proto));
    let _ = write!(&mut line, " {} {} ", f.status, f.sent);
    push_quoted(&mut line, f.referer.unwrap_or("-"));
    line.push(' ');
    push_quoted(&mut line, f.user_agent.unwrap_or("-"));
    push_kv(&mut line, "listener", f.listener);
    push_kv(&mut line, "site", f.site);
    push_kv(&mut line, "location", f.location);
    push_kv(&mut line, "upstream", f.upstream);
    push_kv(&mut line, "backend", f.backend);
    let _ = write!(
        &mut line,
        " rt={rt} ut={ut} recv={recv} attempts={attempts}",
        rt = secs(f.total_ms),
        ut = secs(f.upstream_ms),
        recv = f.recv,
        attempts = f.attempts,
    );
    if let Some(err) = f.err {
        line.push_str(" err=");
        push_quoted(&mut line, err);
    }
    line
}

fn put_str(entry: &mut Map<String, Value>, key: &str, value: &str) {
    entry.insert(key.to_owned(), Value::String(value.to_owned()));
}

fn put_num(entry: &mut Map<String, Value>, key: &str, value: impl Into<Number>) {
    entry.insert(key.to_owned(), Value::Number(value.into()));
}

/// JSON integers past `u64::MAX` need serde_json's `arbitrary_precision`, which is not on;
/// a request that ran for `u64::MAX` milliseconds (~580 million years) saturates.
fn millis(ms: u128) -> u64 {
    ms.try_into().unwrap_or(u64::MAX)
}

/// Absent optional fields become `null` so every line has the same shape for shippers.
fn put_opt(entry: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    let value = match value {
        Some(v) => Value::String(v.to_owned()),
        None => Value::Null,
    };
    entry.insert(key.to_owned(), value);
}

/// One JSON object, no pretty printing, no trailing newline: every [`AccessFields`] key plus
/// an RFC 3339 `time` with the local offset. Key order is fixed by `serde_json`'s map, and
/// escaping (control characters included) is `serde_json`'s, not ours.
pub fn format_json(f: &AccessFields<'_>) -> String {
    let mut entry = Map::with_capacity(20);
    entry.insert("time".to_owned(), Value::String(Local::now().to_rfc3339()));
    put_str(&mut entry, "listener", f.listener);
    put_str(&mut entry, "client", f.client);
    put_str(&mut entry, "site", f.site);
    put_str(&mut entry, "location", f.location);
    put_str(&mut entry, "method", f.method);
    put_str(&mut entry, "path", f.path);
    put_str(&mut entry, "proto", f.proto);
    put_num(&mut entry, "status", f.status);
    put_str(&mut entry, "upstream", f.upstream);
    put_str(&mut entry, "backend", f.backend);
    put_num(&mut entry, "upstream_ms", millis(f.upstream_ms));
    put_num(&mut entry, "total_ms", millis(f.total_ms));
    put_num(&mut entry, "sent", f.sent);
    put_num(&mut entry, "recv", f.recv);
    put_num(&mut entry, "attempts", f.attempts);
    put_opt(&mut entry, "user", f.user);
    put_opt(&mut entry, "referer", f.referer);
    put_opt(&mut entry, "user_agent", f.user_agent);
    put_opt(&mut entry, "err", f.err);

    serde_json::to_string(&Value::Object(entry)).unwrap_or_else(|err| {
        // A map of strings and integers cannot fail to serialize; still emit one line.
        format!("{{\"error\":\"{err}\"}}")
    })
}

/// The name the configuration uses for a format.
fn name_of(format: LogFormat) -> &'static str {
    match format {
        LogFormat::Text => "text",
        LogFormat::Json => "json",
    }
}

/// The access lines for one finished request as `(name, line)` pairs, in the order the
/// configuration asked for them, duplicates collapsed to their first occurrence. An empty
/// list renders the default `text` line, so the result is never empty.
pub fn format_lines(formats: &[LogFormat], f: &AccessFields<'_>) -> Vec<(&'static str, String)> {
    let mut rendered: Vec<(&'static str, String)> = Vec::with_capacity(formats.len().max(1));
    for &format in formats {
        let name = name_of(format);
        if rendered.iter().any(|(have, _)| *have == name) {
            continue;
        }
        let line = match format {
            LogFormat::Text => format_text(f),
            LogFormat::Json => format_json(f),
        };
        rendered.push((name, line));
    }
    if rendered.is_empty() {
        rendered.push(("text", format_text(f)));
    }
    rendered
}

/// The access lines for one finished request, one per configured format, in configuration
/// order (text only when nothing was configured).
pub fn line(formats: &[LogFormat], f: &AccessFields<'_>) -> Vec<String> {
    format_lines(formats, f)
        .into_iter()
        .map(|(_, line)| line)
        .collect()
}

/// One open append handle per path. `Arc` so the map lock is only held long enough to look
/// the handle up, never while a request writes to the disk.
///
/// `dirty` lets the per-request [`LogFiles::flush`] skip the file's mutex entirely for a file
/// with nothing buffered. It is only ever set while holding that mutex, so it cannot lag
/// behind the buffer: `dirty == false` always means the buffer is empty.
struct Entry {
    writer: Mutex<BufWriter<File>>,
    dirty: AtomicBool,
}

type Handle = Arc<Entry>;

/// Append-only access-log files: one mutex-guarded `BufWriter` per path, shared by every
/// worker thread and kept open across requests.
///
/// A write failure is returned, never panicked into — a full or rotated-away log file must
/// not fail the request that tripped over it. [`LogFiles::warn_failure`] turns it into the
/// warning, spaced out so a full disk cannot fill the error log with one line per request.
pub struct LogFiles {
    files: Mutex<HashMap<PathBuf, Handle>>,
    /// Last failure per path, so a broken path is retried on [`RETRY_GAP`] instead of on
    /// every request, and so the warning above has something to space itself against.
    failures: Mutex<HashMap<PathBuf, Failure>>,
}

struct Failure {
    last_try: Instant,
    /// `None` until the first warning goes out for this path.
    last_warn: Option<Instant>,
    message: String,
}

/// How long a path that failed to write is left alone before it is opened again.
const RETRY_GAP: Duration = Duration::from_secs(1);

/// Minimum spacing between two warnings about the same path.
const WARN_GAP: Duration = Duration::from_secs(10);

impl Default for LogFiles {
    fn default() -> Self {
        LogFiles::new()
    }
}

impl LogFiles {
    /// An empty registry; files are opened on their first write.
    pub fn new() -> Self {
        LogFiles {
            files: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        }
    }

    /// Append `line` plus a newline to `path`, creating the file and its parent directories
    /// on first use. Buffered per the module docs; the error is the caller's to report.
    pub fn write(&self, path: &Path, line: &str) -> std::io::Result<()> {
        if let Some(last) = self.retry_now(path) {
            return Err(std::io::Error::other(last));
        }
        let handle = match self.handle(path) {
            Ok(handle) => handle,
            Err(e) => {
                self.note_failure(path, &e);
                return Err(e);
            }
        };
        // A writer poisoned by some other thread's panic still owns a usable file.
        let mut writer = handle
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut result = writer
            .write_all(line.as_bytes())
            .and_then(|()| writer.write_all(b"\n"));
        if result.is_ok() && writer.buffer().len() >= FLUSH_BYTES {
            result = writer.flush();
        }
        // Anything still unflushed has to be picked up by `flush` or by the drop.
        handle.dirty.store(
            result.is_err() || !writer.buffer().is_empty(),
            Ordering::Relaxed,
        );
        drop(writer);
        if let Err(e) = &result {
            self.discard(path, &handle);
            self.note_failure(path, e);
        }
        result
    }

    /// Report a failed write, at most once per [`WARN_GAP`] for this path. The error log is
    /// the only diagnostic left when the disk is full or the log directory went away; one
    /// line per request would bury everything else in it.
    pub fn warn_failure(&self, path: &Path, error: &std::io::Error) {
        let mut failures = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        let fresh = failures
            .get(path)
            .and_then(|f| f.last_warn)
            .is_some_and(|at| at.elapsed() < WARN_GAP);
        if fresh {
            return;
        }
        log::warn!("{}: access log write failed: {error}", path.display());
        failures
            .entry(path.to_path_buf())
            .and_modify(|f| f.last_warn = Some(now))
            .or_insert(Failure {
                last_try: now,
                last_warn: Some(now),
                message: error.to_string(),
            });
    }

    /// `Some(last message)` while a failure is too recent to retry; marks the path as tried
    /// again once the gap has passed, so the next write touches the file system.
    fn retry_now(&self, path: &Path) -> Option<String> {
        let mut failures = self
            .failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = failures.get_mut(path)?;
        if entry.last_try.elapsed() < RETRY_GAP {
            return Some(entry.message.clone());
        }
        entry.last_try = Instant::now();
        None
    }

    /// Remember that `path` failed, keeping `last_warn` so a stream of failing requests does
    /// not reset the spacing [`warn_failure`] is meant to hold.
    fn note_failure(&self, path: &Path, error: &std::io::Error) {
        self.failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(path.to_path_buf())
            .and_modify(|failure| {
                failure.last_try = Instant::now();
                failure.message = error.to_string();
            })
            .or_insert_with(|| Failure {
                last_try: Instant::now(),
                last_warn: None,
                message: error.to_string(),
            });
    }

    /// Whether any file still holds buffered lines. The shutdown drain uses it to stop as
    /// soon as the proxy has gone quiet instead of waiting out a fixed window.
    pub fn dirty(&self) -> bool {
        self.snapshot()
            .iter()
            .any(|entry| entry.dirty.load(Ordering::Relaxed))
    }

    /// Hand every buffered line to the OS, keeping the handles open: nginx's `flush=…` for
    /// the buffering policy described in the module docs, so a caller can cap how much a
    /// `kill -9` loses by time instead of by bytes. Cheap enough to call per request — a file
    /// with nothing buffered costs one atomic load. Failures are swallowed; the request that
    /// writes to that file next gets the error.
    pub fn flush(&self) {
        for entry in self.snapshot() {
            if !entry.dirty.load(Ordering::Relaxed) {
                continue;
            }
            if let Ok(mut writer) = entry.writer.lock()
                && writer.flush().is_ok()
            {
                entry.dirty.store(false, Ordering::Relaxed);
            }
        }
    }

    /// Flush and forget every handle so the next write reopens each path — what logrotate
    /// needs after it has moved an access log away (nginx's `kill -USR1`). Requests already
    /// holding a handle finish on the old inode; append mode means nothing written so far is
    /// lost, and each fd closes when its last in-flight writer is done.
    pub fn reopen(&self) {
        let mut guard = self
            .files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for entry in std::mem::take(&mut *guard).into_values() {
            if let Ok(mut writer) = entry.writer.lock() {
                let _ = writer.flush();
            }
        }
    }

    /// Distinct log files opened so far.
    pub fn len(&self) -> usize {
        self.files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// The handle for `path`, opening it if this is the first write to that path.
    fn handle(&self, path: &Path) -> std::io::Result<Handle> {
        let mut files = self
            .files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = files.get(path) {
            return Ok(Arc::clone(handle));
        }
        let file = open_append(path)?;
        let handle = Arc::new(Entry {
            writer: Mutex::new(BufWriter::with_capacity(FLUSH_BYTES, file)),
            dirty: AtomicBool::new(false),
        });
        files.insert(path.to_path_buf(), Arc::clone(&handle));
        Ok(handle)
    }

    /// The open handles, so a flush does not hold the map lock across disk writes.
    fn snapshot(&self) -> Vec<Handle> {
        self.files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Forget a handle whose write failed: the file was probably rotated or unlinked, so the
    /// next request must reopen the path instead of appending to a detached inode forever.
    fn discard(&self, path: &Path, handle: &Handle) {
        let mut files = self
            .files
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if files
            .get(path)
            .is_some_and(|current| Arc::ptr_eq(current, handle))
        {
            files.remove(path);
        }
    }
}

impl Drop for LogFiles {
    fn drop(&mut self) {
        // Hand over the buffered tail; a log that cannot be flushed must not panic on exit.
        self.flush();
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

/// Process-wide registry, so log files stay open across requests.
static FILES: LazyLock<LogFiles> = LazyLock::new(LogFiles::new);

/// The process-wide [`LogFiles`] the proxy writes through.
pub fn files() -> &'static LogFiles {
    &FILES
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fixed request: every formatting test asserts on this exact data.
    fn fields() -> AccessFields<'static> {
        AccessFields {
            listener: "http",
            client: "203.0.113.7:52134",
            site: "example.com",
            location: "/api",
            method: "GET",
            path: "/api/v1/items?page=2",
            proto: "HTTP/1.1",
            status: 200,
            upstream: "api",
            backend: "10.0.0.2:8080",
            upstream_ms: 100,
            total_ms: 123,
            sent: 1234,
            recv: 42,
            attempts: 2,
            user: Some("bob"),
            referer: Some("https://example.com/"),
            user_agent: Some("curl/8.0"),
            err: None,
        }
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
    fn text_line_has_the_nginx_combined_shape() {
        let line = line(&[LogFormat::Text], &fields()).pop().expect("one line");
        // The timestamp is the only non-deterministic part: assert around it, exactly.
        let (head, tail) = line.split_once("] ").expect("bracketed timestamp");
        let (identity, stamp) = head.split_once(" [").expect("timestamp is bracketed");
        assert_eq!(identity, "203.0.113.7:52134 - bob");
        chrono::NaiveDateTime::parse_from_str(stamp, TIME_LOCAL)
            .expect("timestamp parses as nginx $time_local");
        assert_eq!(
            tail,
            "\"GET /api/v1/items?page=2 HTTP/1.1\" 200 1234 \"https://example.com/\" \
             \"curl/8.0\" listener=http site=example.com location=/api upstream=api \
             backend=10.0.0.2:8080 rt=0.123 ut=0.100 recv=42 attempts=2"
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
        assert!(line.starts_with("203.0.113.7:52134 - - ["));
        assert!(line.contains("\"-\" \"-\" listener=http"));
        assert!(line.ends_with(" attempts=2 err=\"upstream timed out\""));
    }

    #[test]
    fn text_line_escapes_quotes_and_backslashes_like_nginx() {
        let mut f = fields();
        f.user_agent = Some("Gecko/1.0 (win\\3.1) \"test\"");
        f.err = Some("read timeout");
        let line = format_text(&f);
        assert!(
            line.contains(" \"Gecko/1.0 (win\\\\3.1) \\\"test\\\"\" listener=http"),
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
    fn format_lines_follows_the_configured_order() {
        let names = |formats: &[LogFormat]| -> Vec<&str> {
            format_lines(formats, &fields())
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(
            names(&[LogFormat::Text, LogFormat::Json]),
            vec!["text", "json"]
        );
        assert_eq!(
            names(&[LogFormat::Json, LogFormat::Text]),
            vec!["json", "text"]
        );
        assert_eq!(names(&[LogFormat::Json]), vec!["json"]);
        // Duplicates collapse, and nothing configured means the default text line.
        assert_eq!(
            names(&[LogFormat::Json, LogFormat::Json, LogFormat::Text]),
            vec!["json", "text"]
        );
        assert_eq!(names(&[]), vec!["text"]);
    }

    #[test]
    fn every_format_line_is_one_line_and_well_formed() {
        let rendered = format_lines(&[LogFormat::Text, LogFormat::Json], &fields());
        assert!(rendered[0].1.starts_with("203.0.113.7:52134 - bob ["));
        let entry: Value = serde_json::from_str(&rendered[1].1).expect("json line");
        assert_eq!(entry["site"], Value::String("example.com".into()));
        for (_, line) in &rendered {
            assert_eq!(line.lines().count(), 1, "one line per format");
        }
    }

    #[test]
    fn json_line_parses_back_with_the_expected_fields() {
        let raw = line(&[LogFormat::Json], &fields()).pop().expect("one line");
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
        let time = want_str("time");
        chrono::DateTime::parse_from_rfc3339(time).expect("time is RFC 3339 with an offset");
        assert_eq!(entry.len(), 20);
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
        files.write(&path, "first").expect("first write");
        files.write(&path, "second").expect("second write");
        assert_eq!(files.len(), 1);
        // Buffered lines reach the file when the registry is dropped.
        drop(files);
        assert_eq!(
            std::fs::read_to_string(&path).expect("log file"),
            "first\nsecond\n"
        );

        // A fresh registry appends instead of truncating.
        let files = LogFiles::new();
        files.write(&path, "third").expect("append after reopen");
        drop(files);
        assert_eq!(
            std::fs::read_to_string(&path).expect("log file"),
            "first\nsecond\nthird\n"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn log_files_flush_hands_the_buffer_to_the_os() {
        let dir = temp_dir("flush");
        let path = dir.join("flush.log");
        let files = LogFiles::new();
        files.write(&path, "buffered").expect("write");
        assert_eq!(std::fs::metadata(&path).map_or(0, |m| m.len()), 0);
        files.flush();
        assert_eq!(
            std::fs::read_to_string(&path).expect("log file"),
            "buffered\n"
        );
        // Nothing is dirty after a successful flush, so a second one changes nothing.
        files.flush();
        assert_eq!(
            std::fs::read_to_string(&path).expect("log file"),
            "buffered\n"
        );
        drop(files);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn log_files_reopen_reopens_paths_for_logrotate() {
        let dir = temp_dir("reopen");
        let path = dir.join("access.log");
        let files = LogFiles::new();
        files.write(&path, "before").expect("write");
        files.reopen();
        assert_eq!(files.len(), 0, "reopen must forget every handle");
        std::fs::rename(&path, dir.join("access.log.1")).expect("rotate the log away");
        files.write(&path, "after").expect("write after rotation");
        drop(files);
        assert_eq!(
            std::fs::read_to_string(dir.join("access.log.1")).expect("rotated log"),
            "before\n"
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
        files.write(&path, &big).expect("oversized line");
        // The writer never holds more than the buffer for one file: with a line as big as
        // the buffer, those bytes are already on disk while the handle is still open.
        let on_disk = std::fs::metadata(&path).expect("log file").len();
        assert!(
            on_disk >= FLUSH_BYTES as u64,
            "only {on_disk} bytes reached the file"
        );
        drop(files);
        let total = std::fs::metadata(&path).expect("log file").len();
        assert_eq!(
            total,
            FLUSH_BYTES as u64 + 1,
            "the newline must survive the flush"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn log_files_reports_a_write_error_instead_of_panicking() {
        let dir = temp_dir("error");
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let blocker = dir.join("not-a-directory");
        std::fs::write(&blocker, b"x").expect("placeholder file");
        let files = LogFiles::new();
        let err = files
            .write(&blocker.join("access.log"), "line")
            .expect_err("parent is a file");
        assert!(!err.to_string().is_empty(), "the caller reports: {err}");
        assert_eq!(
            files.len(),
            0,
            "a path that never opened must not be cached"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
