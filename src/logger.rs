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

use chrono::Local;
use log::{LevelFilter, Metadata, Record};

/// The levels `RUST_LOG` and `PUT /log/level` accept, in the order `log` orders them.
pub const LEVEL_NAMES: [&str; 6] = ["off", "error", "warn", "info", "debug", "trace"];

/// The threshold state: one global ceiling plus the per-target overrides `RUST_LOG` named.
///
/// Shared between the logger, which reads it for every line, and the Admin API, which moves it.
/// `log::set_max_level` is kept at the widest rule in here, because the `log` crate drops a call
/// before the logger is ever consulted when its own static threshold is narrower.
struct Levels {
    default: AtomicU8,
    overrides: Mutex<Vec<(String, u8)>>,
}

impl Levels {
    fn new(default: LevelFilter, overrides: Vec<(String, u8)>) -> Levels {
        let levels = Levels {
            default: AtomicU8::new(default as u8),
            overrides: Mutex::new(overrides),
        };
        levels.sort_overrides();
        levels
    }

    /// Longest target first, so the most specific rule is the one that answers for a line.
    fn sort_overrides(&self) {
        if let Ok(mut rules) = self.overrides.lock() {
            rules.sort_by(|a, b| b.0.cmp(&a.0));
        }
    }

    /// Does a line from `target` at `level` get written?
    fn allows(&self, target: &str, level: LevelFilter) -> bool {
        // A panic in the Admin API mid-change leaves the rules readable, not the log silent.
        let rules = self
            .overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let ceiling = rules
            .iter()
            .find(|(name, _)| matches_target(name, target))
            .map(|(_, max)| *max);
        level as u8 <= ceiling.unwrap_or_else(|| self.default.load(Ordering::Relaxed))
    }

    /// The widest threshold in effect, which is what `log`'s own fast path has to allow through.
    fn widest(&self) -> LevelFilter {
        let overrides = self
            .overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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

/// Does the rule written as `rule` cover the log target `target`? A rule names a module, so it
/// covers that module and everything under it — `orbweb::pool` covers `orbweb::pool::health` but
/// not `orbweb::pooling`.
fn matches_target(rule: &str, target: &str) -> bool {
    rule == "*" || target == rule || target.starts_with(&format!("{rule}::"))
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

struct Logger {
    levels: Arc<Levels>,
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
        // The shape `env_logger`'s default wrote, so log files and the greps in the end-to-end
        // scripts keep looking the same.
        let line = format!(
            "[{} {:5} {}] {}",
            Local::now().format("%Y-%m-%dT%H:%M:%S%:z"),
            record.level(),
            record.target(),
            record.args()
        );
        // The error log has no file of its own (stderr, or whatever `server.error_log` is
        // redirected to when daemonised), so this is the one place its lines can be counted and
        // streamed from. An access line with no `file` arrives here too, and stays an access line:
        // the stream follows the log a line belongs to, not the stream it was printed on.
        crate::live::publish(
            if record.target() == "access" {
                crate::live::ACCESS
            } else {
                crate::live::ERROR
            },
            &line,
        );
        eprintln!("{line}");
    }

    fn flush(&self) {}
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
    *shared
        .overrides
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = overrides;
    shared.sort_overrides();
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
            {
                let mut rules = levels
                    .overrides
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match rules.iter_mut().find(|(name, _)| name == target) {
                    Some(rule) => rule.1 = level as u8,
                    None => rules.push((target.to_string(), level as u8)),
                }
            }
            levels.sort_overrides();
        }
    }
    log::set_max_level(levels.widest());
}

/// What the threshold is right now, in the shape `GET /log/level` answers with. Lowercase, like
/// `RUST_LOG` spells it and like `PUT /log/level` takes it back.
pub fn report() -> serde_json::Value {
    let levels = levels();
    let overrides: serde_json::Map<String, serde_json::Value> = levels
        .overrides
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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
}
