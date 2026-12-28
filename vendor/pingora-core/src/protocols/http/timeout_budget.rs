// Copyright 2026 Cloudflare, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::{Duration, Instant};

/// Time spent actually waiting for the peer, excluding application backpressure.
/// Dropping a pending read future preserves the unspent budget for the next poll.
#[derive(Default)]
pub(crate) struct TimeoutBudget(Option<Duration>);

impl TimeoutBudget {
    pub(crate) fn start(&mut self, limit: Duration) -> TimeoutGuard<'_> {
        self.0.get_or_insert(limit);
        TimeoutGuard { remaining: &mut self.0, started: Instant::now() }
    }

    pub(crate) fn reset(&mut self) {
        self.0 = None;
    }
}

pub(crate) struct TimeoutGuard<'a> {
    remaining: &'a mut Option<Duration>,
    started: Instant,
}

impl TimeoutGuard<'_> {
    pub(crate) fn remaining(&self) -> Duration {
        self.remaining.expect("budget initialized before starting a read")
    }

    pub(crate) fn remaining_now(&self) -> Duration {
        self.remaining().saturating_sub(self.started.elapsed())
    }

    pub(crate) fn restart(&mut self, limit: Duration) {
        *self.remaining = Some(limit);
        self.started = Instant::now();
    }

    /// A read completed, so the next body read starts with the full budget.
    pub(crate) fn complete(self) {
        *self.remaining = None;
    }
}

impl Drop for TimeoutGuard<'_> {
    fn drop(&mut self) {
        if let Some(remaining) = self.remaining.as_mut() {
            *remaining = remaining.saturating_sub(self.started.elapsed());
        }
    }
}
