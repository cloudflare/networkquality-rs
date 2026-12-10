// Copyright (c) 2023-2024 Cloudflare, Inc.
// Licensed under the BSD-3-Clause license found in the LICENSE file or at https://opensource.org/licenses/BSD-3-Clause

//! Tests `TokioNetwork::with_tls_connector` with a rustls connector against
//! local rustls servers.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use cf_mach::nq_core::{
    Alpn, BoxFuture, ByteStream, ConnectionType, EstablishedConnection, Network, NqBody,
    TlsConnect, TlsHandshake, TlsVersion, TokioTime,
};
use cf_mach::nq_tokio_network::TokioNetwork;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use rustls::client::Resumption;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore, ServerConfig, SupportedProtocolVersion};
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

/// A test CA, and a server certificate for localhost, 127.0.0.1 and ::1.
struct Pki {
    roots: RootCertStore,
    chain: Vec<CertificateDer<'static>>,
    key: Vec<u8>,
}

fn pki() -> Pki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();

    let key = KeyPair::generate().unwrap();
    let names = ["localhost", "127.0.0.1", "::1"].map(String::from).to_vec();
    let leaf = CertificateParams::new(names)
        .unwrap()
        .signed_by(&key, &ca, &ca_key)
        .unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    Pki {
        roots,
        chain: vec![leaf.der().clone(), ca.der().clone()],
        key: key.serialize_der(),
    }
}

/// Starts an HTTP server on `addr` that accepts the `alpn` protocols and
/// answers each request with 200. Returns the bound address.
async fn server(pki: &Pki, addr: &str, alpn: &[&[u8]]) -> SocketAddr {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pki.key.clone()));
    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(pki.chain.clone(), key)
        .unwrap();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let listener = TcpListener::bind(addr).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
                let service = service_fn(|_| async {
                    Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(
                        Bytes::from_static(b"ok"),
                    )))
                });
                let io = TokioIo::new(tls);
                let _ = if h2 {
                    hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                        .serve_connection(io, service)
                        .await
                } else {
                    hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, service)
                        .await
                };
            });
        }
    });
    addr
}

/// A rustls connector, as a library user would write it. It records the
/// server names that it gets.
#[derive(Debug)]
struct RustlsConnector {
    http11: Arc<ClientConfig>,
    h2: Arc<ClientConfig>,
    server_names: Mutex<Vec<String>>,
}

impl RustlsConnector {
    fn new(pki: &Pki, versions: &[&'static SupportedProtocolVersion], resume: bool) -> Self {
        let mut base = ClientConfig::builder_with_protocol_versions(versions)
            .with_root_certificates(pki.roots.clone())
            .with_no_client_auth();
        if !resume {
            base.resumption = Resumption::disabled();
        }
        let with_alpn = |alpn: Alpn| {
            let mut config = base.clone();
            config.alpn_protocols = vec![alpn.protocol_id().to_vec()];
            Arc::new(config)
        };
        Self {
            http11: with_alpn(Alpn::Http11),
            h2: with_alpn(Alpn::H2),
            server_names: Mutex::new(Vec::new()),
        }
    }
}

impl TlsConnect for RustlsConnector {
    fn connect<'a>(
        &'a self,
        alpn: Alpn,
        server_name: &'a str,
        io: Box<dyn ByteStream>,
    ) -> BoxFuture<'a, anyhow::Result<(Box<dyn ByteStream>, TlsHandshake)>> {
        Box::pin(async move {
            self.server_names
                .lock()
                .unwrap()
                .push(server_name.to_string());
            let config = match alpn {
                Alpn::H2 => &self.h2,
                _ => &self.http11,
            };
            let name = ServerName::try_from(server_name.to_owned())?;
            let stream = tokio_rustls::TlsConnector::from(Arc::clone(config))
                .connect(name, io)
                .await?;

            let (_, conn) = stream.get_ref();
            let version = match conn.protocol_version() {
                Some(rustls::ProtocolVersion::TLSv1_2) => TlsVersion::Tls12,
                _ => TlsVersion::Tls13,
            };
            let handshake = TlsHandshake::new(
                version,
                conn.handshake_kind() == Some(rustls::HandshakeKind::Resumed),
                conn.alpn_protocol().and_then(Alpn::from_protocol_id),
            );
            Ok((Box::new(stream) as Box<dyn ByteStream>, handshake))
        })
    }
}

fn network(tls: Arc<dyn TlsConnect>) -> TokioNetwork {
    let time = Arc::new(TokioTime::new());
    TokioNetwork::with_tls_connector(time, CancellationToken::new(), tls)
}

async fn connect(
    network: &TokioNetwork,
    addr: SocketAddr,
    domain: &str,
    conn_type: ConnectionType,
) -> anyhow::Result<Arc<RwLock<EstablishedConnection>>> {
    let start = cf_mach::nq_core::Timestamp::now();
    network
        .new_connection(start, addr, domain.to_string(), conn_type)
        .await
}

async fn get(network: &TokioNetwork, conn: Arc<RwLock<EstablishedConnection>>, host: &str) {
    let body: NqBody = Empty::<Bytes>::new().boxed();
    let request = http::Request::get(format!("https://{host}/"))
        .header(http::header::HOST, host)
        .body(body)
        .unwrap();
    let response = network.send_request(conn, request).await.unwrap();
    assert_eq!(response.status(), 200);
}

const ALPN_ALL: &[&[u8]] = &[b"h2", b"http/1.1"];

#[tokio::test]
async fn h2_and_h1_with_a_custom_connector() {
    let pki = pki();
    let addr = server(&pki, "127.0.0.1:0", ALPN_ALL).await;
    let tls = Arc::new(RustlsConnector::new(&pki, rustls::ALL_VERSIONS, false));
    let network = network(tls.clone());

    let conn = connect(&network, addr, "localhost", ConnectionType::H2)
        .await
        .unwrap();
    assert_eq!(conn.read().await.timing().tls_round_trips(), 1);
    get(&network, conn, "localhost").await;

    let conn = connect(&network, addr, "localhost", ConnectionType::h1())
        .await
        .unwrap();
    get(&network, conn, "localhost").await;
}

#[tokio::test]
async fn h2_needs_alpn_but_h1_does_not() {
    let pki = pki();
    let addr = server(&pki, "127.0.0.1:0", &[]).await;
    let network = network(Arc::new(RustlsConnector::new(
        &pki,
        rustls::ALL_VERSIONS,
        false,
    )));

    let error = connect(&network, addr, "localhost", ConnectionType::H2)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("did not accept ALPN H2"),
        "unexpected error: {error:#}"
    );

    let conn = connect(&network, addr, "localhost", ConnectionType::h1())
        .await
        .unwrap();
    get(&network, conn, "localhost").await;
}

#[tokio::test]
async fn ipv6_brackets_are_removed_for_the_connector() {
    let pki = pki();
    let addr = server(&pki, "127.0.0.1:0", ALPN_ALL).await;
    let tls = Arc::new(RustlsConnector::new(&pki, rustls::ALL_VERSIONS, false));
    let network = network(tls.clone());

    let conn = connect(&network, addr, "[::1]", ConnectionType::H2)
        .await
        .unwrap();
    get(&network, conn, "[::1]").await;
    assert_eq!(*tls.server_names.lock().unwrap(), ["::1"]);
}

#[tokio::test]
async fn a_resumed_tls12_handshake_counts_one_round_trip() {
    let pki = pki();
    let addr = server(&pki, "127.0.0.1:0", ALPN_ALL).await;
    let tls12 = &[&rustls::version::TLS12][..];

    let network = network(Arc::new(RustlsConnector::new(&pki, tls12, true)));
    let mut round_trips = Vec::new();
    for _ in 0..2 {
        let conn = connect(&network, addr, "localhost", ConnectionType::H2)
            .await
            .unwrap();
        round_trips.push(conn.read().await.timing().tls_round_trips());
    }
    assert_eq!(round_trips, [2, 1]);
}

#[cfg(feature = "tls-boring")]
#[tokio::test]
async fn boring_connector_checks_alpn() {
    use cf_mach::nq_core::BoringConnector;

    // The test certificate is not in the platform trust store.
    cf_mach::nq_core::set_insecure_tls(true);
    let pki = pki();
    let with_alpn = server(&pki, "127.0.0.1:0", ALPN_ALL).await;
    let without_alpn = server(&pki, "127.0.0.1:0", &[]).await;
    let network = network(Arc::new(BoringConnector));

    let conn = connect(&network, with_alpn, "localhost", ConnectionType::H2)
        .await
        .unwrap();
    assert_eq!(conn.read().await.timing().tls_round_trips(), 1);
    get(&network, conn, "localhost").await;

    let error = connect(&network, without_alpn, "localhost", ConnectionType::H2)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("did not accept ALPN H2"),
        "unexpected error: {error:#}"
    );
}
