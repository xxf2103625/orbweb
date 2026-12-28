// Copyright 2026 Cloudflare, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::AsyncWrite;
use tokio::time::Sleep;

use super::timeout_budget::{TimeoutBudget, TimeoutGuard};

/// Bound only periods when an actual write is blocked. Positive writes restart
/// the clock; dropping a pending operation preserves the remaining budget.
pub(crate) struct IdleWriter<'a, W> {
    inner: &'a mut W,
    guard: Option<TimeoutGuard<'a>>,
    limit: Option<Duration>,
    timer: Option<Pin<Box<Sleep>>>,
    timed_out: bool,
}

impl<'a, W> IdleWriter<'a, W> {
    pub(crate) fn new(inner: &'a mut W, budget: &'a mut TimeoutBudget, limit: Option<Duration>) -> Self {
        Self { inner, guard: limit.map(|t| budget.start(t)), limit, timer: None, timed_out: false }
    }

    pub(crate) fn timed_out(&self) -> bool {
        self.timed_out
    }

    pub(crate) fn complete(self) {
        if let Some(guard) = self.guard {
            guard.complete();
        }
    }

    fn progress(&mut self) {
        if let (Some(guard), Some(limit)) = (&mut self.guard, self.limit) {
            guard.restart(limit);
        }
        self.timer = None;
    }

    fn pending<T>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        let Some(guard) = &self.guard else { return Poll::Pending; };
        let remaining = guard.remaining_now();
        if remaining.is_zero() {
            self.timed_out = true;
            return Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "downstream write timed out")));
        }
        let timer = self.timer.get_or_insert_with(|| Box::pin(tokio::time::sleep(remaining)));
        if timer.as_mut().poll(cx).is_ready() {
            self.timed_out = true;
            Poll::Ready(Err(io::Error::new(io::ErrorKind::TimedOut, "downstream write timed out")))
        } else {
            Poll::Pending
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for IdleWriter<'_, W> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut *this.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                if n != 0 { this.progress(); }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => this.pending(cx),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut *this.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => { this.progress(); Poll::Ready(Ok(())) }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => this.pending(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut *this.inner).poll_shutdown(cx) {
            Poll::Ready(result) => Poll::Ready(result),
            Poll::Pending => this.pending(cx),
        }
    }
}
