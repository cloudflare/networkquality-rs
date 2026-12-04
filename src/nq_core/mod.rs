// Copyright (c) 2023-2024 Cloudflare, Inc.
// Licensed under the BSD-3-Clause license found in the LICENSE file or at https://opensource.org/licenses/BSD-3-Clause

//! The core abstraction for networkquality.
//!
//! Defines the main traits:
//! - [`Network`]: for abstracting over connections and http requests.
//! - [`Time`]: for abstracting over different implementations of time.

#![deny(missing_docs)]

mod body;
pub mod client;
mod connection;
mod network;
mod scoped_headers;
mod time;
mod util;

pub use self::{
    body::{BodyEvent, InflightBody, NqBody},
    connection::{
        Alpn, BoxFuture, ConnectionManager, ConnectionTiming, ConnectionType,
        EstablishedConnection, TlsConnect, TlsHandshake, TlsVersion,
    },
    network::Network,
    scoped_headers::ScopedHeaders,
    time::{Time, Timestamp, TokioTime},
    util::{ByteStream, OneshotResult, ResponseFuture, oneshot_result},
};

#[cfg(feature = "tls-boring")]
pub use self::connection::{BoringConnector, set_insecure_tls};

pub use anyhow::Result;
