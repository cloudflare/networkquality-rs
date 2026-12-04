// Copyright (c) 2023-2024 Cloudflare, Inc.
// Licensed under the BSD-3-Clause license found in the LICENSE file or at https://opensource.org/licenses/BSD-3-Clause

//! The default [`TlsConnect`] implementation, which uses BoringSSL.

use std::sync::atomic::{AtomicBool, Ordering};

use boring::ssl::{SslConnector, SslMethod, SslVerifyMode, SslVersion};
use boring::x509::X509;
use boring::x509::store::X509StoreBuilder;
use tracing::debug;

use crate::nq_core::connection::tls::{Alpn, BoxFuture, TlsConnect, TlsHandshake, TlsVersion};
use crate::nq_core::util::ByteStream;

/// Process-wide switch to skip TLS certificate verification. Off by default.
///
/// This exists only to allow testing against servers presenting self-signed
/// certificates (e.g. a local `wrangler dev` speed-test server). It must never
/// be enabled against production endpoints.
static INSECURE_TLS: AtomicBool = AtomicBool::new(false);

/// Enable or disable skipping TLS certificate verification globally.
pub fn set_insecure_tls(insecure: bool) {
    INSECURE_TLS.store(insecure, Ordering::Relaxed);
}

/// Whether TLS certificate verification is currently being skipped.
pub fn insecure_tls() -> bool {
    INSECURE_TLS.load(Ordering::Relaxed)
}

/// A [`TlsConnect`] that uses BoringSSL with the platform CA certificates.
///
/// [`set_insecure_tls`] turns off certificate verification for all
/// connections of this connector.
#[derive(Debug, Default, Clone, Copy)]
pub struct BoringConnector;

impl TlsConnect for BoringConnector {
    fn connect<'a>(
        &'a self,
        alpn: Alpn,
        server_name: &'a str,
        io: Box<dyn ByteStream>,
    ) -> BoxFuture<'a, anyhow::Result<(Box<dyn ByteStream>, TlsHandshake)>> {
        Box::pin(async move {
            let mut builder = SslConnector::builder(SslMethod::tls())?;

            // Use platform CA certs
            let mut store_builder = X509StoreBuilder::new()?;
            if let Ok(ca_certs) = rustls_native_certs::load_native_certs() {
                for root in ca_certs {
                    let _ = store_builder.add_cert(X509::from_der(&root)?);
                }
            }
            builder.set_verify_cert_store(store_builder.build())?;
            if insecure_tls() {
                debug!("TLS certificate verification disabled (insecure mode)");
                builder.set_verify(SslVerifyMode::NONE);
            } else {
                builder.set_verify(SslVerifyMode::PEER);
            }

            // ALPN wire format: a length byte, then the protocol ID.
            let id = alpn.protocol_id();
            let mut protos = Vec::with_capacity(id.len() + 1);
            protos.push(id.len() as u8);
            protos.extend_from_slice(id);
            builder.set_alpn_protos(&protos)?;
            let config = builder.build().configure()?;

            let ssl_stream = tokio_boring::connect(config, server_name, io)
                .await
                .map_err(|e| anyhow::anyhow!("unable to create tls stream: {e}"))?;

            let ssl = ssl_stream.ssl();
            let version = match ssl.version2() {
                Some(SslVersion::TLS1_2) => TlsVersion::Tls12,
                // TLS 1.3, and other versions that previously counted as
                // 1 round trip.
                _ => TlsVersion::Tls13,
            };
            let handshake = TlsHandshake::new(
                version,
                ssl.session_reused(),
                ssl.selected_alpn_protocol()
                    .and_then(Alpn::from_protocol_id),
            );

            Ok((Box::new(ssl_stream) as Box<dyn ByteStream>, handshake))
        })
    }
}
