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

//! TLS server specific implementation

use crate::listeners::TlsAccept;
use crate::protocols::tls::SslStream;
use crate::protocols::{Shutdown, IO};
use crate::tls::ext;
use crate::tls::ext::ssl_from_acceptor;
use crate::tls::ssl;
use crate::tls::ssl::SslAcceptor;

use async_trait::async_trait;
use log::{debug, warn};
use pingora_error::{ErrorType::*, OrErr, Result};
use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

/// Prepare a TLS stream for handshake
pub fn prepare_tls_stream<S: IO>(ssl_acceptor: &SslAcceptor, io: S) -> Result<SslStream<S>> {
    let ssl = ssl_from_acceptor(ssl_acceptor)
        .explain_err(TLSHandshakeFailure, |e| format!("ssl_acceptor error: {e}"))?;
    SslStream::new(ssl, io).explain_err(TLSHandshakeFailure, |e| format!("ssl stream error: {e}"))
}

/// Perform TLS handshake for the given connection with the given configuration
pub async fn handshake<S: IO>(ssl_acceptor: &SslAcceptor, io: S) -> Result<SslStream<S>> {
    let mut stream = prepare_tls_stream(ssl_acceptor, io)?;
    let accepted = stream.accept().await;
    accepted.explain_err(TLSHandshakeFailure, |e| {
        format!("TLS accept() failed{}: {e}", sni_note(&stream))
    })?;
    Ok(stream)
}

/// The name this peer asked for, spelled the way the failure line wants it.
///
/// `SSL_get_servername` reads `sc->ext.hostname`, which openssl fills while it parses the
/// ClientHello's extensions -- before the certificate callback, and not undone by whatever failure
/// ends the handshake -- so a handshake that died after the hello was parsed still says which name
/// it died for. That is the difference between "someone asked for a name we do not serve" and
/// "someone sent no name at all", and on a public listener the second one is usually a scanner
/// dialling the address while the first one is an operator's typo in a `server_names`.
///
/// Only the failure paths call this, so the string it builds costs nothing to a handshake that
/// works. A name is filtered to printable ASCII and cut at 253 bytes: the value comes off the wire,
/// and a log line that a peer can split in two is worse than a name reported one character short.
fn sni_note<S: IO>(stream: &SslStream<S>) -> String {
    let Some(name) = stream.ssl().servername(ssl::NameType::HOST_NAME) else {
        return " (no sni)".to_string();
    };
    let mut safe = String::with_capacity(name.len().min(253) + 8);
    for ch in name.chars() {
        if safe.len() >= 253 {
            break;
        }
        safe.push(if ch.is_ascii_graphic() { ch } else { '?' });
    }
    format!(" (sni {safe})")
}

/// Perform TLS handshake for the given connection with the given configuration and callbacks
pub async fn handshake_with_callback<S: IO>(
    ssl_acceptor: &SslAcceptor,
    io: S,
    callbacks: &(dyn TlsAccept + Send + Sync),
) -> Result<SslStream<S>> {
    let mut tls_stream = prepare_tls_stream(ssl_acceptor, io)?;
    // Name the phase the handshake died in, because the two phases are two different faults.
    //
    // `start_accept` fails before openssl reaches the certificate callback: the peer never handed
    // over a ClientHello it could act on. `resume_accept` fails after the callback ran, which means
    // a ClientHello *was* parsed and [`TlsAccept`] already chose (or refused) a certificate -- so
    // whatever the error is, the peer walked away from an answer we had already made. The line that
    // makes this worth having is `error:0A000126 … unexpected eof while reading`: a peer that hangs
    // up mid-handshake. Without the split, the probe that never spoke and the client that read our
    // certificate and left are one and the same sentence, and on a public listener that sentence is
    // the loudest one in the log.
    //
    // That the callback did or did not run is knowable rather than guessable:
    // `suspend_when_need_ssl_cert` makes `accept()` return the moment the callback is due, so
    // "start_accept returned `Ok(false)`" and "the callback is about to run" are the same fact --
    // and an acceptor with no certificate on it is due for one on every handshake.
    // The name goes at the end of each sentence: `services/listening.rs` keys its per-window
    // warning on the words `after the certificate callback`, and `src/tls.rs` asserts each half is
    // byte-identical inside, so nothing that is matched on may move.
    let started = Pin::new(&mut tls_stream).start_accept().await;
    let done = started.explain_err(TLSHandshakeFailure, |e| {
        format!(
            "TLS accept() failed before the certificate callback{}: {e}",
            sni_note(&tls_stream)
        )
    })?;
    if !done {
        // safety: we do hold a mut ref of tls_stream
        let ssl_mut = unsafe { ext::ssl_mut(tls_stream.ssl()) };
        callbacks.certificate_callback(ssl_mut).await;
        let resumed = Pin::new(&mut tls_stream).resume_accept().await;
        resumed.explain_err(TLSHandshakeFailure, |e| {
            format!(
                "TLS accept() failed after the certificate callback{}: {e}",
                sni_note(&tls_stream)
            )
        })?;
    }
    {
        let ssl = tls_stream.ssl();
        if let Some(extension) = callbacks.handshake_complete_callback(ssl).await {
            if let Some(digest_mut) = tls_stream.ssl_digest_mut() {
                digest_mut.extension.set(extension);
            }
        }
    }
    Ok(tls_stream)
}

#[async_trait]
impl<S> Shutdown for SslStream<S>
where
    S: AsyncRead + AsyncWrite + Sync + Unpin + Send,
{
    async fn shutdown(&mut self) {
        match <Self as AsyncWriteExt>::shutdown(self).await {
            Ok(()) => {}
            Err(e) => {
                // orbweb: a downstream that disappears before reading the close_notify makes this
                // fire once per connection, which is one line per request a client is free to
                // make; per event debug, one warning per window -- `crate::utils::log_window`.
                let line = format!("TLS shutdown failed, {e}");
                debug!("{line}");
                if let Some(note) = crate::utils::log_window::note("tls:shutdown") {
                    warn!("{line}{note}");
                }
            }
        }
    }
}

/// Resumable TLS server side handshake.
#[async_trait]
pub trait ResumableAccept {
    /// Start a resumable TLS accept handshake.
    ///
    /// * `Ok(true)` when the handshake is finished
    /// * `Ok(false)`` when the handshake is paused midway
    ///
    /// For now, the accept will only pause when a certificate is needed.
    async fn start_accept(self: Pin<&mut Self>) -> Result<bool, ssl::Error>;

    /// Continue the TLS handshake
    ///
    /// This function should be called after the certificate is provided.
    async fn resume_accept(self: Pin<&mut Self>) -> Result<(), ssl::Error>;
}

#[async_trait]
impl<S: AsyncRead + AsyncWrite + Send + Unpin> ResumableAccept for SslStream<S> {
    async fn start_accept(mut self: Pin<&mut Self>) -> Result<bool, ssl::Error> {
        // safety: &mut self
        let ssl_mut = unsafe { ext::ssl_mut(self.ssl()) };
        ext::suspend_when_need_ssl_cert(ssl_mut);
        let res = self.accept().await;

        match res {
            Ok(()) => Ok(true),
            Err(e) => {
                if ext::is_suspended_for_cert(&e) {
                    Ok(false)
                } else {
                    Err(e)
                }
            }
        }
    }

    async fn resume_accept(mut self: Pin<&mut Self>) -> Result<(), ssl::Error> {
        // safety: &mut ssl
        let ssl_mut = unsafe { ext::ssl_mut(self.ssl()) };
        ext::unblock_ssl_cert(ssl_mut);
        self.accept().await
    }
}

#[cfg(test)]
mod tests {
    use super::handshake_with_callback;

    use crate::listeners::{TlsAccept, TlsAcceptCallbacks};
    use crate::protocols::tls::SslStream;
    use crate::protocols::tls::TlsRef;
    use crate::tls::ext;
    use crate::tls::ssl;

    use async_trait::async_trait;
    use std::pin::Pin;
    use std::sync::Arc;
    use tokio::io::DuplexStream;

    async fn client_task(client: DuplexStream) {
        use tokio::io::AsyncReadExt;
        let ssl_context = ssl::SslContext::builder(ssl::SslMethod::tls())
            .unwrap()
            .build();
        let mut ssl = ssl::Ssl::new(&ssl_context).unwrap();
        ssl.set_hostname("pingora.org").unwrap();
        ssl.set_verify(ssl::SslVerifyMode::NONE); // we don have a valid cert
        let mut stream = SslStream::new(ssl, client).unwrap();
        Pin::new(&mut stream).connect().await.unwrap();
        let mut buf = [0; 1];
        let _ = stream.read(&mut buf).await;
    }

    #[tokio::test]
    #[cfg(feature = "any_tls")]
    async fn test_async_cert() {
        let acceptor = ssl::SslAcceptor::mozilla_intermediate_v5(ssl::SslMethod::tls())
            .unwrap()
            .build();

        struct Callback;
        #[async_trait]
        impl TlsAccept for Callback {
            async fn certificate_callback(&self, ssl: &mut TlsRef) -> () {
                assert_eq!(
                    ssl.servername(ssl::NameType::HOST_NAME).unwrap(),
                    "pingora.org"
                );
                let cert = format!("{}/tests/keys/server.crt", env!("CARGO_MANIFEST_DIR"));
                let key = format!("{}/tests/keys/key.pem", env!("CARGO_MANIFEST_DIR"));

                let cert_bytes = std::fs::read(cert).unwrap();
                let cert = crate::tls::x509::X509::from_pem(&cert_bytes).unwrap();

                let key_bytes = std::fs::read(key).unwrap();
                let key = crate::tls::pkey::PKey::private_key_from_pem(&key_bytes).unwrap();
                ext::ssl_use_certificate(ssl, &cert).unwrap();
                ext::ssl_use_private_key(ssl, &key).unwrap();
            }
        }

        let cb: TlsAcceptCallbacks = Box::new(Callback);

        let (client, server) = tokio::io::duplex(1024);

        tokio::spawn(client_task(client));

        handshake_with_callback(&acceptor, server, cb.as_ref())
            .await
            .unwrap();
    }

    #[tokio::test]
    #[cfg(feature = "openssl_derived")]
    async fn test_handshake_complete_callback() {
        use crate::tls::ssl::SslFiletype;

        let cert = format!("{}/tests/keys/server.crt", env!("CARGO_MANIFEST_DIR"));
        let key = format!("{}/tests/keys/key.pem", env!("CARGO_MANIFEST_DIR"));

        let acceptor = {
            let mut builder =
                ssl::SslAcceptor::mozilla_intermediate_v5(ssl::SslMethod::tls()).unwrap();
            builder.set_certificate_chain_file(cert).unwrap();
            builder.set_private_key_file(key, SslFiletype::PEM).unwrap();
            builder.build()
        };

        struct Sni(String);
        struct Callback;
        #[async_trait]
        impl TlsAccept for Callback {
            async fn handshake_complete_callback(
                &self,
                ssl: &TlsRef,
            ) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
                let sni = ssl.servername(ssl::NameType::HOST_NAME)?.to_string();
                Some(Arc::new(Sni(sni)))
            }
        }

        let cb: TlsAcceptCallbacks = Box::new(Callback);

        let (client, server) = tokio::io::duplex(1024);

        tokio::spawn(client_task(client));

        let stream = handshake_with_callback(&acceptor, server, cb.as_ref())
            .await
            .unwrap();
        let ssl_digest = stream.ssl_digest().unwrap();
        let sni = ssl_digest.extension.get::<Sni>().unwrap();
        assert_eq!(sni.0, "pingora.org");
    }
}
