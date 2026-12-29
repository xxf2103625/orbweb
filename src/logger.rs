//! The error log's threshold, and the one knob that moves it while the process runs.
//!
//! `env_logger` decides once, from `RUST_LOG`, at start-up. `log::set_max_level` can move a
//! threshold afterwards, but the logger's own filter keeps answering for the old one, which is how
//! "I turned debug on and nothing appeared" happens. So this module owns both halves: it reads
//! `RUST_LOG` the way operators expect (a level, plus `target=level` overrides) and it is the only
//! filter there is.
//!
//! That is what makes `PUT /log/level` honest: the threshold moves now, on a running process, and
//! nothing else has to agree with it. A `RUST_LOG=access=info`-style override stays in force as the
//! narrower rule it is — the runtime threshold is the ceiling for everything it does not name.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use arc_swap::ArcSwap;

use chrono::Local;
use log::{Level, LevelFilter, Metadata, Record};

/// The levels `RUST_LOG` and `PUT /log/level` accept, in the order `log` orders them.
pub const LEVEL_NAMES: [&str; 6] = ["off", "error", "warn", "info", "debug", "trace"];

/// The threshold state: one global ceiling plus the per-target overrides `RUST_LOG` named.
///
/// Shared between the logger, which reads it for every line, and the Admin API, which moves it.
/// `log::set_max_level` is kept at the widest rule in here, because the `log` crate drops a call
/// before the logger is ever consulted when its own static threshold is narrower.
/// The rules are read on every log line and written when an operator moves a threshold, so they
/// are an `ArcSwap`: a reader takes no lock, and `PUT /log/level` is rare enough that rebuilding
/// and publishing the whole list is cheaper than a lock every `log::info!` would pay.
struct Levels {
    default: AtomicU8,
    overrides: ArcSwap<Vec<(String, u8)>>,
    /// Writes only. Reading the rules takes no lock, which is the point of the `ArcSwap`; moving a
    /// threshold is a read-modify-write of the whole list, so it needs a lock of its own or two
    /// operators naming two targets lose one of them.
    write_lock: Mutex<()>,
}

impl Levels {
    fn new(default: LevelFilter, overrides: Vec<(String, u8)>) -> Levels {
        Levels {
            default: AtomicU8::new(default as u8),
            overrides: ArcSwap::from_pointee(sorted(overrides)),
            write_lock: Mutex::new(()),
        }
    }

    /// Replace the whole override list, kept longest-target-first so the most specific rule is
    /// the one that answers for a line.
    fn set_overrides(&self, overrides: Vec<(String, u8)>) {
        self.overrides.store(Arc::new(sorted(overrides)));
    }

    /// Does a line from `target` at `level` get written?
    fn allows(&self, target: &str, level: LevelFilter) -> bool {
        let rules = self.overrides.load();
        let ceiling = rules
            .iter()
            .find(|(name, _)| matches_target(name, target))
            .map(|(_, max)| *max);
        level as u8 <= ceiling.unwrap_or_else(|| self.default.load(Ordering::Relaxed))
    }

    /// The widest threshold in effect, which is what `log`'s own fast path has to allow through.
    fn widest(&self) -> LevelFilter {
        let overrides = self.overrides.load();
        let widest = overrides
            .iter()
            .map(|(_, max)| *max)
            .max()
            .unwrap_or(0)
            .max(self.default.load(Ordering::Relaxed));
        // `as` is safe both ways for values `LevelFilter` itself produced.
        to_level(widest)
    }
}

/// Longest target first, so the most specific rule is the one that answers for a line.
fn sorted(mut overrides: Vec<(String, u8)>) -> Vec<(String, u8)> {
    overrides.sort_by(|a, b| b.0.cmp(&a.0));
    overrides
}

/// Does the rule written as `rule` cover the log target `target`? A rule names a module, so it
/// covers that module and everything under it — `orbweb::pool` covers `orbweb::pool::health` but
/// not `orbweb::pooling`. The `::` boundary is compared byte by byte: this runs once per rule per
/// log line, and `format!("{rule}::")` allocated on every one of them.
fn matches_target(rule: &str, target: &str) -> bool {
    rule == "*"
        || target == rule
        || (target.starts_with(rule)
            && target.as_bytes().get(rule.len()) == Some(&b':')
            && target.as_bytes().get(rule.len() + 1) == Some(&b':'))
}

fn to_level(raw: u8) -> LevelFilter {
    match raw {
        0 => LevelFilter::Off,
        1 => LevelFilter::Error,
        2 => LevelFilter::Warn,
        3 => LevelFilter::Info,
        4 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    }
}

static LEVELS: OnceLock<Arc<Levels>> = OnceLock::new();

fn levels() -> Arc<Levels> {
    Arc::clone(LEVELS.get_or_init(|| Arc::new(Levels::new(LevelFilter::Info, Vec::new()))))
}
/// The async writer the error log rides on, installed by [`attach`]. `None` until then --
/// start-up lines (before `Server::bootstrap`, before daemonization) belong on the terminal
/// the operator is watching, not in a queue whose thread a `fork` would drop on the floor.
static SINK: OnceLock<Arc<crate::logging::LogFiles>> = OnceLock::new();

/// Route the error log through the async writer thread. Called from `cmd_run` once the
/// writer exists, which is after daemonization by construction.
pub fn attach(logs: Arc<crate::logging::LogFiles>) {
    let _ = SINK.set(logs);
}

struct Logger {
    levels: Arc<Levels>,
}
/// The `[time LEVEL target]` prefix `env_logger`'s default wrote, so log files and the greps in the
/// end-to-end scripts keep looking the same -- and for every target, `slow` included: what the
/// repeat of an access line drops is the `[clock] ` the access line leads with
/// (`logging::line_repeat`), not this one, so no line answers "when" twice in two shapes.
fn prefix(target: &str, level: Level) -> String {
    format!(
        "[{} {level:5} {target}]",
        Local::now().format("%Y-%m-%dT%H:%M:%S%:z")
    )
}

/// The `<N>` prefix systemd reads off a service's stderr to file the line under a `PRIORITY`
/// (`SyslogLevelPrefix=`, on by default). Written without it every line of ours is filed as
/// `info`: measured on the deploy machine, 263 warning and error lines in three hours, and
/// `journalctl -u orbweb -p warning` -- the filter alerting is usually built on -- matched none of
/// them, only systemd's own lines.
fn journal_priority(level: Level) -> &'static str {
    match level {
        Level::Error => "3",
        Level::Warn => "4",
        Level::Info => "6",
        Level::Debug | Level::Trace => "7",
    }
}

/// Whether stderr is the journal. systemd sets `JOURNAL_STREAM` (the `dev:inode` of its socket)
/// for a service whose stdio it collects; nowhere else does anything strip the prefix -- a
/// terminal, a pipe into a file, `daemon: true`, every test -- so the line keeps starting where
/// the log files and the greps in the end-to-end scripts expect to find it.
pub(crate) fn under_journal() -> bool {
    static JOURNAL: OnceLock<bool> = OnceLock::new();
    *JOURNAL.get_or_init(|| std::env::var_os("JOURNAL_STREAM").is_some())
}

/// The line as the OS gets it: prefixed with [`journal_priority`] for the journal, plain
/// everywhere else. Apart from [`Logger::log`] so the mapping is testable without a journal -- and
/// apart from the ring, which keeps the plain line too: the log page shows operators the text, not
/// the transport.
pub(crate) fn stderr_line(level: Level, line: &str, journal: bool) -> String {
    if journal {
        format!("<{}>{line}", journal_priority(level))
    } else {
        line.to_string()
    }
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.levels
            .allows(metadata.target(), metadata.level().to_level_filter())
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} {}",
            prefix(record.target(), record.level()),
            record.args()
        );
        // The error log has no file of its own (stderr, or whatever `server.error_log` is
        // redirected to when daemonised), so this is the one place its lines can be counted and
        // streamed from. An access line with no `file` arrives here too, and stays an access line:
        // the stream follows the log a line belongs to, not the stream it was printed on.
        if ring_worthy(record.level(), record.target()) {
            crate::live::publish(
                if record.target() == "access" {
                    crate::live::ACCESS
                } else {
                    crate::live::ERROR
                },
                &line,
            );
        }
        // The line is the writer's to hand to the OS from here; before `attach` -- and in
        // every test -- there is no writer, and stderr directly is what there always was.
        let out = stderr_line(record.level(), &line, under_journal());
        match SINK.get() {
            Some(sink) => sink.write_stderr(out),
            None => eprintln!("{out}"),
        }
    }

    fn flush(&self) {}
}

/// Whether a line belongs in the ring the log page reads.
///
/// Third-party `debug` and `trace` is per body chunk: the h1 client logs `Response body: N bytes`
/// for every read, `pingora_proxy::proxy_h1` logs the chunk's bytes at whichever of its two
/// `rx.recv()` sites took it, and h2 logs one line per frame written. Serving the ring is what
/// produces those chunks, so at a global `debug` the log page streams its own logging: every
/// served event logs a chunk, that line is served as the next event, and the text of the previous
/// line rides inside the next one. Measured on the deploy machine with one `tail=1` stream open
/// for two seconds: 10.4 MB moved, 5 554 `Response body` lines, 4 373 h2 `send frame=Data` lines
/// on one stream, and journald suppressed 167 631 lines of it.
///
/// Those lines still go to stderr -- per-chunk tracing belongs there, next to the bytes -- but the
/// ring is the few screens an operator reads, and it keeps the debug this binary writes.
fn ring_worthy(level: Level, target: &str) -> bool {
    !matches!(level, Level::Debug | Level::Trace)
        || target == "access"
        || target == "slow"
        || target == "orbweb"
        || target.starts_with("orbweb::")
}

/// `RUST_LOG`'s shape: `info`, `warn,access=info`, `orbweb::pool=trace`. A part that names no
/// target sets the ceiling for everything else; an unparseable level is skipped and reported by
/// [`init`], because a typo in an environment variable is not a reason not to start serving.
fn parse(spec: &str) -> (LevelFilter, Vec<(String, u8)>, Vec<String>) {
    let mut default = LevelFilter::Info;
    let mut overrides = Vec::new();
    let mut junk = Vec::new();
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, level) = match part.split_once('=') {
            Some((name, level)) => (name.trim(), level.trim()),
            None => ("", part),
        };
        match parse_level(level) {
            Ok(level) if name.is_empty() => default = level,
            Ok(level) => overrides.push((name.to_string(), level as u8)),
            Err(_) => junk.push(part.to_string()),
        }
    }
    (default, overrides, junk)
}

/// The level's name as this interface spells it: lowercase, the way `RUST_LOG` and the request body
/// do, rather than the uppercase `log` prints.
pub fn name(level: LevelFilter) -> &'static str {
    LEVEL_NAMES[level as usize]
}

/// One level name as the operator typed it.
pub fn parse_level(text: &str) -> Result<LevelFilter, String> {
    text.trim()
        .parse::<LevelFilter>()
        .map_err(|_| format!("`{text}` is not a log level"))
}

/// Install the error-log logger and return the threshold it started at. Called from `main`, before
/// anything worth logging happens.
pub fn init() -> Result<LevelFilter, String> {
    let spec = std::env::var("RUST_LOG").unwrap_or_default();
    let (default, overrides, junk) = parse(if spec.is_empty() { "info" } else { &spec });
    let shared = levels();
    shared.default.store(default as u8, Ordering::Relaxed);
    shared.set_overrides(overrides);
    log::set_boxed_logger(Box::new(Logger {
        levels: Arc::clone(&shared),
    }))
    .map_err(|_| "a logger is already installed".to_string())?;
    log::set_max_level(shared.widest());
    for part in junk {
        eprintln!("orbweb: ignoring `{part}` in RUST_LOG (not a level or target=level pair)");
    }
    Ok(default)
}

/// `PUT /log/level`: move the ceiling, globally or for one target. Not persisted — turning debug on
/// is a debugging act, and a process that came back up at debug after a crash would surprise in a
/// different way. `RUST_LOG` stays the start-up answer.
pub fn set(level: LevelFilter, target: Option<&str>) {
    let levels = levels();
    match target {
        None => levels.default.store(level as u8, Ordering::Relaxed),
        Some(target) => {
            let _writing = levels
                .write_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut rules = (**levels.overrides.load()).clone();
            match rules.iter_mut().find(|(name, _)| name == target) {
                Some(rule) => rule.1 = level as u8,
                None => rules.push((target.to_string(), level as u8)),
            }
            levels.set_overrides(rules);
        }
    }
    log::set_max_level(levels.widest());
}

/// What the threshold is right now, in the shape `GET /log/level` answers with. Lowercase, like
/// `RUST_LOG` spells it and like `PUT /log/level` takes it back.
pub fn report() -> serde_json::Value {
    let levels = levels();
    let held = levels.overrides.load();
    let overrides: serde_json::Map<String, serde_json::Value> = held
        .iter()
        .map(|(name, max)| {
            (
                name.clone(),
                serde_json::Value::String(to_level(*max).to_string().to_ascii_lowercase()),
            )
        })
        .collect();
    serde_json::json!({
        "level": to_level(levels.default.load(Ordering::Relaxed))
            .to_string()
            .to_ascii_lowercase(),
        "targets": overrides,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_lines_carry_the_syslog_priority() {
        // RFC 5424's numbers, which is what `SyslogLevelPrefix=` parses.
        assert_eq!(stderr_line(Level::Error, "x", true), "<3>x");
        assert_eq!(stderr_line(Level::Warn, "x", true), "<4>x");
        assert_eq!(stderr_line(Level::Info, "x", true), "<6>x");
        assert_eq!(stderr_line(Level::Debug, "x", true), "<7>x");
        assert_eq!(stderr_line(Level::Trace, "x", true), "<7>x");
        // Off the journal the line starts exactly as it always did: nothing is there to strip a
        // prefix, and the log files and `tmp/*.sh` greps read the line from its first byte.
        assert_eq!(stderr_line(Level::Error, "x", false), "x");
    }

    #[test]
    fn every_target_gets_the_one_prefix() {
        // One shape for every target -- log files, `journalctl` output and the greps in `tmp/*.sh`
        // all read `[ISO 时间 等级 target]`, and a target that skipped the clock made a second
        // shape for the same kind of line.
        for target in ["slow", "access", "orbweb::proxy"] {
            let p = prefix(target, Level::Warn);
            assert!(
                p.ends_with(&format!("{target}]")) && p.contains("WARN  "),
                "{p}"
            );
            let stamp = p[1..].split(' ').next().unwrap_or_default();
            assert!(
                stamp.contains('T') && (stamp.contains('+') || stamp.ends_with('Z')),
                "every prefix has to carry the clock: {p}"
            );
        }
    }

    #[test]
    fn a_bare_level_is_the_ceiling_and_a_target_narrows_it() {
        let (default, overrides, junk) = parse("warn,access=info");
        let levels = Levels::new(default, overrides);
        assert_eq!(junk, Vec::<String>::new());
        assert_eq!(
            to_level(levels.default.load(Ordering::Relaxed)),
            LevelFilter::Warn
        );
        // `access` named itself, so it gets its own ceiling; everything else takes the global one.
        assert!(levels.allows("access", LevelFilter::Info));
        assert!(!levels.allows("access", LevelFilter::Debug));
        assert!(levels.allows("orbweb::reload", LevelFilter::Warn));
        assert!(!levels.allows("orbweb::reload", LevelFilter::Info));
        // The widest rule is what `log`'s own threshold has to let through, or the line never
        // reaches a logger that would have written it: here the `access` override is the more
        // permissive rule, so that is the one the fast path has to allow.
        assert_eq!(levels.widest(), LevelFilter::Info);
    }

    #[test]
    fn a_rule_covers_its_module_and_its_children_only() {
        assert!(matches_target("orbweb::pool", "orbweb::pool"));
        assert!(matches_target("orbweb::pool", "orbweb::pool::health"));
        assert!(!matches_target("orbweb::pool", "orbweb::pooling"));
        assert!(!matches_target("orbweb::pool", "orbweb"));
        assert!(matches_target("*", "anything"));
    }

    #[test]
    fn junk_in_the_spec_is_reported_not_fatal() {
        let (default, overrides, junk) = parse("debug,orbweb::pool=loud");
        assert_eq!(to_level(default as u8), LevelFilter::Debug);
        assert!(overrides.is_empty());
        assert_eq!(junk, vec!["orbweb::pool=loud".to_string()]);
    }

    #[test]
    fn moving_the_ceiling_moves_what_gets_written() {
        let (default, overrides, _) = parse("info");
        let levels = Levels::new(default, overrides);
        assert!(!levels.allows("orbweb::tls", LevelFilter::Debug));
        levels
            .default
            .store(LevelFilter::Debug as u8, Ordering::Relaxed);
        assert!(levels.allows("orbweb::tls", LevelFilter::Debug));
        assert_eq!(levels.widest(), LevelFilter::Debug);
    }

    #[test]
    fn an_override_for_one_target_is_reported_and_narrows_only_it() {
        // `set` moves the process-wide state the logger reads, so this test names a target of its
        // own rather than the global ceiling other tests may be looking at.
        set(LevelFilter::Error, Some("orbweb::harness-only"));
        let report = report();
        assert_eq!(
            report["targets"]["orbweb::harness-only"].as_str(),
            Some("error"),
            "{report}"
        );
        assert!(levels().allows("orbweb::harness-only", LevelFilter::Error));
        assert!(!levels().allows("orbweb::harness-only", LevelFilter::Warn));
    }

    /// Two rules that both match a target: the one naming it more closely answers for the line,
    /// whichever order they were written in. `RUST_LOG=warn,orbweb::pool=trace` and
    /// `RUST_LOG=warn,orbweb::pool::health=debug,orbweb::pool=trace` are the shapes an operator
    /// actually types, and a first-match lookup gets the second one wrong.
    #[test]
    fn a_narrower_override_answers_inside_the_rule_it_sits_under() {
        let error = LevelFilter::Error as u8;
        let trace = LevelFilter::Trace as u8;
        for rules in [
            // broad first, as `RUST_LOG` spells it and as `PUT /log/level` appends it
            vec![
                ("orbweb::pool".to_string(), error),
                ("orbweb::pool::health".to_string(), trace),
            ],
            // narrow first, which is what happens when the operator narrows an existing rule
            vec![
                ("orbweb::pool::health".to_string(), trace),
                ("orbweb::pool".to_string(), error),
            ],
        ] {
            let levels = Levels::new(LevelFilter::Info, rules);
            assert!(
                levels.allows("orbweb::pool::health", LevelFilter::Trace),
                "the narrow rule has to answer for its own module"
            );
            assert!(
                levels.allows("orbweb::pool::health", LevelFilter::Error),
                "and everything below it"
            );
            assert!(
                levels.allows("orbweb::pool::other", LevelFilter::Error),
                "the wider rule still holds for the rest of the module"
            );
            assert!(
                !levels.allows("orbweb::pool::other", LevelFilter::Warn),
                "and no wider than it said"
            );
            // `log`'s own gate drops a call before this filter is consulted, so it has to be
            // opened as wide as the widest rule in here.
            assert_eq!(levels.widest(), LevelFilter::Trace);
        }
    }

    /// `*` is the widest rule there is and the least specific, so it answers last: a `*=warn`
    /// alongside `orbweb::pool=trace` must not silence the pool.
    #[test]
    fn a_wildcard_rule_never_shadows_a_named_one() {
        let levels = Levels::new(
            LevelFilter::Info,
            vec![
                ("*".to_string(), LevelFilter::Warn as u8),
                ("orbweb::pool".to_string(), LevelFilter::Trace as u8),
            ],
        );
        assert!(levels.allows("orbweb::pool::health", LevelFilter::Trace));
        assert!(!levels.allows("something::else", LevelFilter::Info));
    }

    /// The ring is what the log page serves, and serving it produces body chunks, which is what
    /// pingora and h2 log at `debug`. So the third-party debug of the transport layers has to stay
    /// out of the ring or the page streams its own logging: the measured case is in `ring_worthy`.
    #[test]
    fn the_ring_keeps_our_debug_and_drops_the_per_chunk_noise() {
        assert!(ring_worthy(Level::Debug, "orbweb::proxy"));
        assert!(ring_worthy(Level::Trace, "orbweb"));
        assert!(ring_worthy(Level::Debug, "access"));
        assert!(ring_worthy(Level::Debug, "slow"));
        assert!(!ring_worthy(Level::Debug, "h2::codec::framed_write"));
        assert!(!ring_worthy(Level::Debug, "pingora_proxy::proxy_h1"));
        assert!(!ring_worthy(
            Level::Trace,
            "pingora_core::protocols::http::v1::client"
        ));
        // Same targets, a level an operator reads: still in the ring.
        assert!(ring_worthy(
            Level::Warn,
            "pingora_core::services::listening"
        ));
        assert!(ring_worthy(Level::Error, "pingora_proxy"));
        assert!(ring_worthy(Level::Info, "h2::proto::streams::flow_control"));
    }
}
