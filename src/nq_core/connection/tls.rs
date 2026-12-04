// Copyright (c) 2023-2024 Cloudflare, Inc.
// Licensed under the BSD-3-Clause license found in the LICENSE file or at https://opensource.org/licenses/BSD-3-Clause

//! A pluggable TLS connector, so that a library user can make the TLS
//! connections with its own TLS stack.

use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;

use anyhow::bail;

use crate::nq_core::util::ByteStream;

/// A boxed future, so that `dyn TlsConnect` is possible.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The application protocol that the client offers with ALPN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Alpn {
    /// `http/1.1`
    Http11,
    /// `h2`
    H2,
}

impl Alpn {
    /// The protocol ID that goes on the wire.
    pub fn protocol_id(self) -> &'static [u8] {
        match self {
            Alpn::Http11 => b"http/1.1",
            Alpn::H2 => b"h2",
        }
    }

    /// Returns the [`Alpn`] for a protocol ID, or `None` for other protocols.
    pub fn from_protocol_id(id: &[u8]) -> Option<Alpn> {
        match id {
            b"http/1.1" => Some(Alpn::Http11),
            b"h2" => Some(Alpn::H2),
            _ => None,
        }
    }
}

/// The negotiated TLS version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsVersion {
    /// TLS 1.2
    Tls12,
    /// TLS 1.3
    Tls13,
}

/// The result of a TLS handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TlsHandshake {
    /// The negotiated TLS version.
    pub version: TlsVersion,
    /// Whether the handshake resumed an earlier session.
    pub resumed: bool,
    /// The protocol that the server accepted with ALPN, or `None` if it
    /// accepted none.
    pub alpn: Option<Alpn>,
}

impl TlsHandshake {
    /// Creates a [`TlsHandshake`].
    pub fn new(version: TlsVersion, resumed: bool, alpn: Option<Alpn>) -> Self {
        Self {
            version,
            resumed,
            alpn,
        }
    }

    /// The number of network round trips that the handshake took
    /// (draft-ietf-ippm-responsiveness-09 §5.3): 2 for a full TLS 1.2
    /// handshake, otherwise 1.
    pub fn round_trips(&self) -> u32 {
        match (self.version, self.resumed) {
            (TlsVersion::Tls12, false) => 2,
            _ => 1,
        }
    }
}

/// Makes the TLS connections of a network.
///
/// Give a connector to `TokioNetwork::with_tls_connector`. With the
/// `tls-boring` feature, `TokioNetwork::new` uses a BoringSSL connector.
pub trait TlsConnect: Debug + Send + Sync {
    /// Makes a TLS connection on `io` and offers `alpn`.
    ///
    /// `server_name` is a DNS name or an IP address without brackets. The
    /// caller checks the ALPN result, so the connector does not need to.
    /// The caller can drop the future before it completes, for example at
    /// shutdown.
    ///
    /// For measurements that compare with the BoringSSL connector, do not
    /// resume sessions: the BoringSSL connector always makes a full
    /// handshake.
    fn connect<'a>(
        &'a self,
        alpn: Alpn,
        server_name: &'a str,
        io: Box<dyn ByteStream>,
    ) -> BoxFuture<'a, anyhow::Result<(Box<dyn ByteStream>, TlsHandshake)>>;
}

/// Removes the brackets from an IPv6 host such as `[::1]`. URL hosts keep
/// the brackets, but TLS libraries expect the address without them.
pub(crate) fn server_name(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// Makes sure that the server accepted the protocol that the connection
/// needs. HTTP/2 over TLS requires ALPN `h2` (RFC 9113, section 3.2).
/// HTTP/1.1 does not require ALPN, so no ALPN result is correct for it.
pub(crate) fn check_alpn(offered: Alpn, accepted: Option<Alpn>) -> anyhow::Result<()> {
    match (offered, accepted) {
        (offered, Some(accepted)) if offered == accepted => Ok(()),
        (Alpn::Http11, None) => Ok(()),
        _ => bail!("the server did not accept ALPN {offered:?} (accepted: {accepted:?})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let full12 = TlsHandshake::new(TlsVersion::Tls12, false, None);
        let resumed12 = TlsHandshake::new(TlsVersion::Tls12, true, None);
        let full13 = TlsHandshake::new(TlsVersion::Tls13, false, None);
        assert_eq!(full12.round_trips(), 2);
        assert_eq!(resumed12.round_trips(), 1);
        assert_eq!(full13.round_trips(), 1);
    }

    #[test]
    fn server_name_removes_ipv6_brackets() {
        assert_eq!(server_name("[::1]"), "::1");
        assert_eq!(server_name("[2606:4700::1111]"), "2606:4700::1111");
        assert_eq!(server_name("127.0.0.1"), "127.0.0.1");
        assert_eq!(server_name("example.com"), "example.com");
    }

    #[test]
    fn alpn_rules() {
        assert!(check_alpn(Alpn::H2, Some(Alpn::H2)).is_ok());
        assert!(check_alpn(Alpn::Http11, Some(Alpn::Http11)).is_ok());
        assert!(check_alpn(Alpn::Http11, None).is_ok());
        assert!(check_alpn(Alpn::H2, None).is_err());
        assert!(check_alpn(Alpn::H2, Some(Alpn::Http11)).is_err());
    }

    #[test]
    fn alpn_protocol_ids() {
        for alpn in [Alpn::Http11, Alpn::H2] {
            assert_eq!(Alpn::from_protocol_id(alpn.protocol_id()), Some(alpn));
        }
        assert_eq!(Alpn::from_protocol_id(b"h3"), None);
    }
}
