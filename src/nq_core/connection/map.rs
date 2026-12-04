// Copyright (c) 2023-2024 Cloudflare, Inc.
// Licensed under the BSD-3-Clause license found in the LICENSE file or at https://opensource.org/licenses/BSD-3-Clause

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::nq_core::connection::http::{EstablishedConnection, start_h1_conn, start_h2_conn};
use crate::nq_core::connection::tls::{Alpn, TlsConnect, check_alpn, server_name};
use crate::nq_core::util::ByteStream;
use crate::nq_core::{ConnectionTiming, ConnectionType, Time};

/// Creates and holds [`EstablishedConnection`]s in a VecDeque.
#[derive(Debug)]
pub struct ConnectionManager {
    connections: RwLock<VecDeque<Arc<RwLock<EstablishedConnection>>>>,
    tls: Arc<dyn TlsConnect>,
}

#[cfg(feature = "tls-boring")]
impl Default for ConnectionManager {
    /// Creates a [`ConnectionManager`] that uses the BoringSSL connector.
    fn default() -> Self {
        Self::new(Arc::new(crate::nq_core::connection::BoringConnector))
    }
}

impl ConnectionManager {
    /// Creates a [`ConnectionManager`] whose TLS connections use `tls`.
    pub fn new(tls: Arc<dyn TlsConnect>) -> Self {
        Self {
            connections: Default::default(),
            tls,
        }
    }

    /// Creates a new connection on the given io.
    #[allow(clippy::too_many_arguments)]
    pub async fn new_connection(
        &self,
        mut timing: ConnectionTiming,
        remote_addr: SocketAddr,
        domain: String,
        conn_type: ConnectionType,
        io: Box<dyn ByteStream>,
        time: &dyn Time,
        shutdown: CancellationToken,
    ) -> Result<Arc<RwLock<EstablishedConnection>>> {
        let connection = match conn_type {
            ConnectionType::H1 { use_tls } => {
                if use_tls {
                    let stream = self
                        .tls_connection(Alpn::Http11, &domain, &mut timing, io, time)
                        .await?;
                    start_h1_conn(domain, timing, stream, time, shutdown).await?
                } else {
                    start_h1_conn(domain, timing, io, time, shutdown).await?
                }
            }
            ConnectionType::H2 => {
                let stream = self
                    .tls_connection(Alpn::H2, &domain, &mut timing, io, time)
                    .await?;
                start_h2_conn(remote_addr, domain, timing, stream, time, shutdown).await?
            }
            ConnectionType::H3 => todo!(),
        };

        let connection = Arc::new(RwLock::new(connection));
        self.connections.write().await.push_back(connection.clone());
        Ok(connection)
    }

    /// Makes a TLS connection with the connector, checks the ALPN result
    /// and records the TLS timing.
    async fn tls_connection(
        &self,
        alpn: Alpn,
        domain: &str,
        timing: &mut ConnectionTiming,
        io: Box<dyn ByteStream>,
        time: &dyn Time,
    ) -> Result<Box<dyn ByteStream>> {
        let (stream, handshake) = self.tls.connect(alpn, server_name(domain), io).await?;
        timing.set_secure(time.now());
        check_alpn(alpn, handshake.alpn)?;

        let tls_round_trips = handshake.round_trips();
        timing.set_tls_round_trips(tls_round_trips);
        debug!(?handshake, tls_round_trips, "created tls connection");

        Ok(stream)
    }

    /// Drop all `SendRequest` structs, effectively cancelling all connections.
    pub async fn shutdown(&self) {
        for connection in self.connections.write().await.iter_mut() {
            let mut conn = connection.write().await;
            conn.drop_send_request();
        }
    }
}
