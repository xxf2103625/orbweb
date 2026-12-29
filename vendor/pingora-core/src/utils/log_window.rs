// Copyright 2026 Cloudflare, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! One line per window for events a client can cause at will.
//!
//! A TLS handshake that never completes, a connection that dies halfway through its request
//! headers, an h2 stream abandoned before the preface: the server did nothing wrong in any of
//! them, and a client — or a thousand of them, or one script with a spoofed source — can produce
//! as many per second as it likes. Written per event such a line is not a diagnostic, it is the
//! flood itself: a distributed scan put 4 726 handshake failures in six minutes on a production
//! host (peak 453 a minute), and every line written pushes a real one out of the admin log's
//! 500-entry ring, so the flood deletes the evidence that made the page worth opening.
//!
//! So the per-event line goes to `debug`, which production does not even evaluate, and what the
//! operator sees at warning level is one line per *window* — the first event verbatim, carrying how
//! many it stands in for. The key chooses what one line is about: a phase of the handshake, a
//! session type, a site name. Key it by client address and a distributed scan still writes one line
//! per address; key it by what happened and a scan writes one line per minute, which is the
//! difference between a signal and a wall of text.
//!
//! A count is lost only when a key goes completely silent mid-window.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long one key's first line stands in for the rest of its window.
pub const WINDOW: Duration = Duration::from_secs(60);

/// Keys held at once. Above this only keys with a live window survive the prune: a flood of
/// distinct keys must not turn this map into the thing that runs out of memory.
const MAX_KEYS: usize = 4096;

struct Window {
    opened: Instant,
    unwritten: u32,
}

/// Should a line for `key` be written now?
///
/// `None` means: do not write this one. `Some(suffix)` means: write it, with this text appended to
/// say what it stands in for (empty when it is the first of a window that had nothing to swallow).
pub fn note(key: &str) -> Option<String> {
    note_at(key, Instant::now())
}

/// The window logic, with the clock handed in so it can be tested without waiting a minute.
fn note_at(key: &str, now: Instant) -> Option<String> {
    static WINDOWS: OnceLock<Mutex<HashMap<String, Window>>> = OnceLock::new();
    let windows = WINDOWS.get_or_init(Default::default);
    let mut windows = windows.lock().unwrap_or_else(|e| e.into_inner());
    if windows.len() > MAX_KEYS {
        windows.retain(|_, window| now.saturating_duration_since(window.opened) < WINDOW);
    }
    match windows.get_mut(key) {
        // A key nobody has seen in a minute (or ever): write it, with nothing to report.
        None => {
            windows.insert(
                key.to_string(),
                Window {
                    opened: now,
                    unwritten: 0,
                },
            );
            Some(String::new())
        }
        Some(window) => {
            if now.saturating_duration_since(window.opened) < WINDOW {
                window.unwritten = window.unwritten.saturating_add(1);
                return None;
            }
            // The window expired: this one is written, and says how many it stands in for.
            let unwritten = std::mem::replace(&mut window.unwritten, 0);
            window.opened = now;
            Some(if unwritten == 0 {
                String::new()
            } else {
                format!(" (+{unwritten} more in the last {}s, not written)", WINDOW.as_secs())
            })
        }
    }
}

#[cfg(test)]
mod log_window_tests {
    use super::{note_at, WINDOW};

    #[test]
    fn one_key_writes_its_first_line_per_window_and_counts_the_rest() {
        let t0 = std::time::Instant::now();
        let step = std::time::Duration::from_secs(1);
        let key = "test:first-window";
        // The first line of a window is written with nothing to report.
        assert_eq!(note_at(key, t0), Some(String::new()));
        // The rest of that minute is swallowed.
        assert_eq!(note_at(key, t0 + step), None);
        assert_eq!(note_at(key, t0 + step + step), None);
        // The next window says how many it is standing in for.
        assert_eq!(
            note_at(key, t0 + WINDOW + step),
            Some(" (+2 more in the last 60s, not written)".to_string())
        );
        // And a window that swallowed nothing says so plainly.
        assert_eq!(note_at(key, t0 + 2 * WINDOW + step), Some(String::new()));
    }

    /// The point of keying by what happened rather than by who caused it: a thousand addresses
    /// scanning one phase is one line, not a thousand.
    #[test]
    fn distinct_keys_do_not_share_a_window_and_neither_do_phases() {
        let t0 = std::time::Instant::now();
        let step = std::time::Duration::from_secs(1);
        assert_eq!(note_at("test:phase-a", t0), Some(String::new()));
        assert_eq!(note_at("test:phase-b", t0 + step), Some(String::new()));
        assert_eq!(note_at("test:phase-a", t0 + step), None);
    }

    /// A flood of distinct keys prunes dead windows instead of growing without bound.
    #[test]
    fn a_flood_of_keys_prunes_the_dead_ones() {
        let t0 = std::time::Instant::now();
        for i in 0..super::MAX_KEYS + 10 {
            note_at(&format!("test:many:{i}"), t0);
        }
        // Every one of those windows is live, so nothing is pruned yet; a minute later they all go.
        assert_eq!(note_at("test:many:0", t0 + WINDOW + step_secs(1)), Some(String::new()));
    }

    fn step_secs(n: u64) -> std::time::Duration {
        std::time::Duration::from_secs(n)
    }
}
