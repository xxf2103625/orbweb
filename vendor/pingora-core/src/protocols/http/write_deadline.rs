// Copyright 2026 Cloudflare, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::future::Future;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

use crate::protocols::digest::{
    GetProxyDigest, GetSocketDigest, GetTimingDigest, SocketDigest, TimingDigest,
};
use crate::protocols::raw_connect::ProxyDigest;
use crate::protocols::tls::{SslDigest, TlsRef};
use crate::protocols::{Peek, Shutdown, Ssl, Stream, UniqueID, UniqueIDType, ALPN};

/// Bounds incomplete inbound HTTP/2 frames and blocked shared-transport writes.
#[derive(Debug)]
pub(crate) struct H2DeadlineStream {
    inner: Stream,
    timeout: Option<Duration>,
    timer: Option<Pin<Box<Sleep>>>,
    headers: HeaderFrames,
}

/// Tracks frame boundaries only; the h2 codec remains responsible for protocol validation.
#[derive(Debug)]
struct HeaderFrames {
    timeout: Option<Duration>,
    timer: Option<Pin<Box<Sleep>>>,
    preface_left: usize,
    header: [u8; 9],
    header_len: usize,
    payload_left: usize,
    in_headers: bool,
    end_headers: bool,
}

impl HeaderFrames {
    fn new(timeout: Option<Duration>) -> Self {
        Self {
            timeout,
            timer: None,
            preface_left: 24,
            header: [0; 9],
            header_len: 0,
            payload_left: 0,
            in_headers: false,
            end_headers: false,
        }
    }

    fn start(&mut self) {
        if self.timer.is_none() {
            self.timer = self
                .timeout
                .map(|timeout| Box::pin(tokio::time::sleep(timeout)));
        }
    }

    fn finish_frame(&mut self) {
        if self.in_headers && self.end_headers {
            self.in_headers = false;
            self.timer = None;
        }
        self.end_headers = false;
    }

    fn consume(&mut self, mut bytes: &[u8]) {
        if self.timeout.is_none() {
            return;
        }
        while !bytes.is_empty() {
            if self.preface_left != 0 {
                let n = self.preface_left.min(bytes.len());
                self.preface_left -= n;
                bytes = &bytes[n..];
            } else if self.payload_left != 0 {
                let n = self.payload_left.min(bytes.len());
                self.payload_left -= n;
                bytes = &bytes[n..];
                if self.payload_left == 0 {
                    self.finish_frame();
                }
            } else {
                let n = (9 - self.header_len).min(bytes.len());
                self.header[self.header_len..self.header_len + n].copy_from_slice(&bytes[..n]);
                self.header_len += n;
                bytes = &bytes[n..];
                if self.header_len < 9 {
                    self.start();
                } else {
                    self.payload_left = ((self.header[0] as usize) << 16)
                        | ((self.header[1] as usize) << 8)
                        | self.header[2] as usize;
                    let kind = self.header[3];
                    if kind == 1 {
                        if self.header[4] & 4 == 0 || self.payload_left > bytes.len() {
                            self.start();
                        }
                        self.in_headers = true;
                    } else if !self.in_headers {
                        self.timer = None;
                    }
                    self.end_headers =
                        self.in_headers && (kind == 1 || kind == 9) && self.header[4] & 4 != 0;
                    self.header_len = 0;
                    if self.payload_left == 0 {
                        self.finish_frame();
                    }
                }
            }
        }
    }

    fn timed_out(&mut self, cx: &mut Context<'_>) -> bool {
        self.timer
            .as_mut()
            .is_some_and(|timer| timer.as_mut().poll(cx).is_ready())
    }
}

impl H2DeadlineStream {
    pub(crate) fn new(
        inner: Stream,
        header_timeout: Option<Duration>,
        write_timeout: Option<Duration>,
    ) -> Self {
        Self {
            inner,
            timeout: write_timeout,
            timer: None,
            headers: HeaderFrames::new(header_timeout),
        }
    }

    fn pending<T>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        let Some(timeout) = self.timeout else {
            return Poll::Pending;
        };
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        if timer.as_mut().poll(cx).is_ready() {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "downstream HTTP/2 socket write timed out",
            )))
        } else {
            Poll::Pending
        }
    }

    fn progress<T>(&mut self, result: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if matches!(result, Poll::Ready(_)) {
            self.timer = None;
        }
        result
    }
}

impl AsyncRead for H2DeadlineStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.headers.timed_out(cx) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "downstream HTTP/2 headers timed out",
            )));
        }
        let before = buf.filled().len();
        let result = Pin::new(&mut *self.inner).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) {
            self.headers.consume(&buf.filled()[before..]);
        }
        if self.headers.timed_out(cx) {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "downstream HTTP/2 headers timed out",
            )))
        } else {
            result
        }
    }
}

impl AsyncWrite for H2DeadlineStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut *self.inner).poll_write(cx, buf) {
            Poll::Pending => self.pending(cx),
            result => self.progress(result),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut *self.inner).poll_write_vectored(cx, bufs) {
            Poll::Pending => self.pending(cx),
            result => self.progress(result),
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut *self.inner).poll_flush(cx) {
            Poll::Pending => self.pending(cx),
            result => self.progress(result),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match Pin::new(&mut *self.inner).poll_shutdown(cx) {
            Poll::Pending => self.pending(cx),
            result => self.progress(result),
        }
    }
}

#[async_trait]
impl Shutdown for H2DeadlineStream {
    async fn shutdown(&mut self) {
        Shutdown::shutdown(&mut *self.inner).await;
    }
}

impl UniqueID for H2DeadlineStream {
    fn id(&self) -> UniqueIDType {
        self.inner.id()
    }
}

impl Ssl for H2DeadlineStream {
    fn get_ssl(&self) -> Option<&TlsRef> {
        self.inner.get_ssl()
    }
    fn get_ssl_digest(&self) -> Option<Arc<SslDigest>> {
        self.inner.get_ssl_digest()
    }
    fn selected_alpn_proto(&self) -> Option<ALPN> {
        self.inner.selected_alpn_proto()
    }
}

impl GetTimingDigest for H2DeadlineStream {
    fn get_timing_digest(&self) -> Vec<Option<TimingDigest>> {
        self.inner.get_timing_digest()
    }
    fn get_read_pending_time(&self) -> Duration {
        self.inner.get_read_pending_time()
    }
    fn get_write_pending_time(&self) -> Duration {
        self.inner.get_write_pending_time()
    }
}

impl GetProxyDigest for H2DeadlineStream {
    fn get_proxy_digest(&self) -> Option<Arc<ProxyDigest>> {
        self.inner.get_proxy_digest()
    }
    fn set_proxy_digest(&mut self, digest: ProxyDigest) {
        self.inner.set_proxy_digest(digest);
    }
}

impl GetSocketDigest for H2DeadlineStream {
    fn get_socket_digest(&self) -> Option<Arc<SocketDigest>> {
        self.inner.get_socket_digest()
    }
    fn set_socket_digest(&mut self, digest: SocketDigest) {
        self.inner.set_socket_digest(digest);
    }
}

#[async_trait]
impl Peek for H2DeadlineStream {
    async fn try_peek(&mut self, buf: &mut [u8]) -> io::Result<bool> {
        self.inner.try_peek(buf).await
    }
}
