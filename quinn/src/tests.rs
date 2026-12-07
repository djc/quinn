#![cfg(feature = "rustls-aws-lc-rs")]

use std::{
    convert::TryInto,
    future::Future,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::{Pin, pin},
    str,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
};

use crate::runtime::{AsyncTimer, AsyncUdpSocket, Runtime as _, TokioRuntime, UdpSender};
use crate::{Duration, Instant};
use bytes::Bytes;
use proto::{
    ConnectionId, RandomConnectionIdGenerator,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    crypto::{Keys, ServerConfig as ProtoServerConfig, Session, UnsupportedVersion},
    transport_parameters::TransportParameters,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use rustls::{
    RootCertStore,
    crypto::Identity,
    enums::ApplicationProtocol,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    server::WebPkiClientVerifier,
};
use tokio::time::{sleep, timeout};
use tokio::{
    join,
    runtime::{Builder, Runtime},
};
use tracing::instrument::Instrument as _;
use tracing::{error_span, info};
use tracing_subscriber::EnvFilter;
use udp::RecvMeta;

use super::{ClientConfig, Endpoint, EndpointConfig, RecvStream, SendStream, TransportConfig};

#[test]
fn handshake_timeout() {
    let _guard = subscribe();
    let runtime = rt_threaded();
    let client = {
        let _guard = runtime.enter();
        Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap()
    };

    // Avoid NoRootAnchors error
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.into()).unwrap();

    let mut client_config = ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    const IDLE_TIMEOUT: Duration = Duration::from_millis(500);
    let mut transport_config = TransportConfig::default();
    transport_config
        .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().unwrap()))
        .initial_rtt(Duration::from_millis(10));
    client_config.transport_config(Arc::new(transport_config));

    let start = Instant::now();
    runtime.block_on(async move {
        match client
            .connect_with(
                client_config,
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1),
                "localhost",
            )
            .unwrap()
            .await
        {
            Err(crate::ConnectionError::TimedOut) => {}
            Err(e) => panic!("unexpected error: {e:?}"),
            Ok(_) => panic!("unexpected success"),
        }
    });
    let dt = start.elapsed();
    assert!(dt > IDLE_TIMEOUT && dt < 2 * IDLE_TIMEOUT);
}

#[tokio::test]
async fn close_endpoint() {
    let _guard = subscribe();

    // Avoid NoRootAnchors error
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.into()).unwrap();

    let endpoint = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    endpoint
        .set_default_client_config(ClientConfig::with_root_certificates(Arc::new(roots)).unwrap());

    let conn = endpoint
        .connect(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234),
            "localhost",
        )
        .unwrap();

    tokio::spawn(async move {
        let _ = conn.await;
    });

    let conn = endpoint
        .connect(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234),
            "localhost",
        )
        .unwrap();
    endpoint.close(0u32.into(), &[]);
    match conn.await {
        Err(crate::ConnectionError::LocallyClosed) => (),
        Err(e) => panic!("unexpected error: {e}"),
        Ok(_) => {
            panic!("unexpected success");
        }
    }
}

#[test]
fn local_addr() {
    let socket = UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
    let addr = socket.local_addr().unwrap();
    let runtime = rt_basic();
    let ep = {
        let _guard = runtime.enter();
        Endpoint::new(Default::default(), None, socket, Arc::new(TokioRuntime)).unwrap()
    };
    assert_eq!(
        addr,
        ep.local_addr()
            .expect("Could not obtain our local endpoint")
    );
}

#[test]
fn read_after_close() {
    let _guard = subscribe();
    let runtime = rt_basic();
    let endpoint = {
        let _guard = runtime.enter();
        endpoint()
    };

    const MSG: &[u8] = b"goodbye!";
    let endpoint2 = endpoint.clone();
    runtime.spawn(async move {
        let new_conn = endpoint2
            .accept()
            .await
            .expect("endpoint")
            .await
            .expect("connection");
        let mut s = new_conn.open_uni().await.unwrap();
        s.write_all(MSG).await.unwrap();
        s.finish().unwrap();
        // Wait for the stream to be closed, one way or another.
        _ = s.stopped().await;
    });
    runtime.block_on(async move {
        let new_conn = endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap()
            .await
            .expect("connect");
        sleep(Duration::from_millis(100)).await;
        let mut stream = new_conn.accept_uni().await.expect("incoming streams");
        let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
        assert_eq!(msg, MSG);
    });
}

#[test]
fn export_keying_material() {
    let _guard = subscribe();
    let runtime = rt_basic();
    let endpoint = {
        let _guard = runtime.enter();
        endpoint()
    };

    runtime.block_on(async move {
        let outgoing_conn_fut = tokio::spawn({
            let endpoint = endpoint.clone();
            async move {
                endpoint
                    .connect(endpoint.local_addr().unwrap(), "localhost")
                    .unwrap()
                    .await
                    .expect("connect")
            }
        });
        let incoming_conn_fut = tokio::spawn({
            let endpoint = endpoint.clone();
            async move {
                endpoint
                    .accept()
                    .await
                    .expect("endpoint")
                    .await
                    .expect("connection")
            }
        });
        let outgoing_conn = outgoing_conn_fut.await.unwrap();
        let incoming_conn = incoming_conn_fut.await.unwrap();
        let mut i_buf = [0u8; 64];
        incoming_conn
            .export_keying_material(&mut i_buf, b"asdf", b"qwer")
            .unwrap();
        let mut o_buf = [0u8; 64];
        outgoing_conn
            .export_keying_material(&mut o_buf, b"asdf", b"qwer")
            .unwrap();
        assert_eq!(&i_buf[..], &o_buf[..]);
    });
}

#[tokio::test]
async fn ip_blocking() {
    let _guard = subscribe();
    let endpoint_factory = EndpointFactory::new();
    let client_1 = endpoint_factory.endpoint();
    let client_1_addr = client_1.local_addr().unwrap();
    let client_2 = endpoint_factory.endpoint();
    let server = endpoint_factory.endpoint();
    let server_addr = server.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        loop {
            let accepting = server.accept().await.unwrap();
            if accepting.remote_address() == client_1_addr {
                accepting.refuse();
            } else if accepting.remote_address_validated() {
                accepting.await.expect("connection");
            } else {
                accepting.retry().unwrap();
            }
        }
    });
    tokio::join!(
        async move {
            let e = client_1
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .expect_err("server should have blocked this");
            assert!(
                matches!(e, crate::ConnectionError::ConnectionClosed(_)),
                "wrong error"
            );
        },
        async move {
            client_2
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .expect("connect");
        }
    );
    server_task.abort();
}

/// Construct an endpoint suitable for connecting to itself
fn endpoint() -> Endpoint {
    EndpointFactory::new().endpoint()
}

fn endpoint_with_config(transport_config: TransportConfig) -> Endpoint {
    EndpointFactory::new().endpoint_with_config(transport_config)
}

#[tokio::test]
async fn incoming_acceptor_selects_crypto_and_transport_config() {
    let _guard = subscribe();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert_der = CertificateDer::from(cert.cert);
    let selected_alpn = b"selected";

    let server_config = |alpn: &[u8], max_uni: u32| {
        let mut crypto = rustls::ServerConfig::builder(Arc::new(default_provider()))
            .with_no_client_auth()
            .with_single_cert(
                Arc::new(Identity::from_cert_chain(vec![cert_der.clone()]).unwrap()),
                PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
            )
            .unwrap();
        crypto.alpn_protocols = vec![alpn.to_vec().into()];
        let mut config =
            crate::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(crypto).unwrap()));
        let mut transport = TransportConfig::default();
        transport.max_concurrent_uni_streams(max_uni.into());
        config.transport_config(Arc::new(transport));
        config
    };

    let default_server_config = server_config(b"default", 0);
    let selected_server_config = Arc::new(server_config(selected_alpn, 1));
    let server = Endpoint::new(
        EndpointConfig::default(),
        Some(default_server_config),
        UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
        Arc::new(TokioRuntime),
    )
    .unwrap();
    let server_addr = server.local_addr().unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(cert_der).unwrap();
    let mut client_crypto = rustls::ClientConfig::builder(Arc::new(default_provider()))
        .with_root_certificates(roots)
        .with_no_client_auth()
        .unwrap();
    client_crypto.alpn_protocols = vec![selected_alpn.as_slice().into()];
    // Require staged Initial ACKs to receive the complete ClientHello before selecting a config
    client_crypto
        .alpn_protocols
        .extend((0..2600u32).map(|i| ApplicationProtocol::from(i.to_be_bytes().to_vec())));
    let client = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    client.set_default_client_config(ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(client_crypto).unwrap(),
    )));

    let server_task = async {
        let accepted = server
            .accept()
            .await
            .unwrap()
            .acceptor()
            .unwrap()
            .await
            .unwrap();
        assert_eq!(
            accepted.client_hello().server_name().map(AsRef::as_ref),
            Some("localhost")
        );
        accepted
            .accept_with(selected_server_config)
            .unwrap()
            .await
            .unwrap()
    };
    let client_task = async {
        client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap()
    };
    let (server_conn, client_conn) = join!(server_task, client_task);

    let mut send = timeout(Duration::from_secs(2), client_conn.open_uni())
        .await
        .expect("selected transport parameters should allow a unidirectional stream")
        .unwrap();
    send.write_all(b"selected").await.unwrap();
    send.finish().unwrap();
    let mut recv = server_conn.accept_uni().await.unwrap();
    assert_eq!(recv.read_to_end(8).await.unwrap(), b"selected");

    client_conn.close(0u32.into(), b"done");
    server_conn.closed().await;
}

/// Constructs endpoints suitable for connecting to themselves and each other
struct EndpointFactory {
    cert: rcgen::CertifiedKey<rcgen::KeyPair>,
    endpoint_config: EndpointConfig,
}

impl EndpointFactory {
    fn new() -> Self {
        Self {
            cert: rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap(),
            endpoint_config: EndpointConfig::default(),
        }
    }

    fn endpoint(&self) -> Endpoint {
        self.endpoint_with_config(TransportConfig::default())
    }

    fn endpoint_with_max_incoming(&self, max_incoming: usize) -> Endpoint {
        let transport_config = Arc::new(TransportConfig::default());
        let mut server_config = self.server_config(transport_config.clone());
        server_config.max_incoming(max_incoming);
        let endpoint = Endpoint::new(
            self.endpoint_config.clone(),
            Some(server_config),
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
            Arc::new(TokioRuntime),
        )
        .unwrap();
        endpoint.set_default_client_config(self.client_config(transport_config));
        endpoint
    }

    fn server_config(&self, transport_config: Arc<TransportConfig>) -> crate::ServerConfig {
        let cert = self.cert.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(self.cert.signing_key.serialize_der().into());
        let mut server_crypto = rustls::ServerConfig::builder(Arc::new(default_provider()))
            .with_no_client_auth()
            .with_single_cert(
                Arc::new(Identity::from_cert_chain(vec![cert.clone()]).unwrap()),
                key,
            )
            .unwrap();
        server_crypto.max_early_data_size = u32::MAX;
        let mut server_config = crate::ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(server_crypto).unwrap(),
        ));
        server_config.transport_config(transport_config);
        server_config
    }

    fn client_config(&self, transport_config: Arc<TransportConfig>) -> ClientConfig {
        let mut roots = RootCertStore::empty();
        roots.add(self.cert.cert.der().clone()).unwrap();
        let mut client_crypto = rustls::ClientConfig::builder(Arc::new(default_provider()))
            .with_root_certificates(roots)
            .with_no_client_auth()
            .unwrap();
        client_crypto.enable_early_data = true;
        let mut client_config =
            ClientConfig::new(Arc::new(QuicClientConfig::try_from(client_crypto).unwrap()));
        client_config.transport_config(transport_config);
        client_config
    }

    fn endpoint_with_config(&self, transport_config: TransportConfig) -> Endpoint {
        let transport_config = Arc::new(transport_config);
        let server_config = self.server_config(transport_config.clone());
        let endpoint = Endpoint::new(
            self.endpoint_config.clone(),
            Some(server_config),
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
            Arc::new(TokioRuntime),
        )
        .unwrap();
        let client_config = self.client_config(transport_config);
        endpoint.set_default_client_config(client_config);

        endpoint
    }
}

fn client_endpoint(client_config: ClientConfig) -> Endpoint {
    let client = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    client.set_default_client_config(client_config);
    client
}

fn fragmented_client_endpoint(factory: &EndpointFactory) -> Endpoint {
    let mut roots = RootCertStore::empty();
    roots.add(factory.cert.cert.der().clone()).unwrap();
    let mut crypto = rustls::ClientConfig::builder(Arc::new(default_provider()))
        .with_root_certificates(roots)
        .with_no_client_auth()
        .unwrap();
    // This stays below the default 16 KiB CRYPTO buffer, but spans more than the client's
    // initial congestion window so the server cannot receive the complete ClientHello before
    // the staged acceptor emits its first ACK.
    crypto.alpn_protocols = (0..3000u32)
        .map(|i| i.to_be_bytes().to_vec().into())
        .collect();
    client_endpoint(ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(crypto).unwrap(),
    )))
}

async fn begin_staged_accept(
    client: &Endpoint,
    server: &Endpoint,
) -> (crate::Accepted, crate::Connecting) {
    let client_addr = client.local_addr().unwrap();
    let connecting = client
        .connect(server.local_addr().unwrap(), "localhost")
        .unwrap();
    let accepted = timeout(Duration::from_secs(5), async {
        loop {
            let incoming = server.accept().await.unwrap();
            if incoming.remote_address() == client_addr {
                break incoming.acceptor().unwrap().await;
            }
            incoming.ignore();
        }
    })
    .await
    .expect("timed out reading ClientHello")
    .unwrap();
    (accepted, connecting)
}

async fn establish_staged_connection(
    client: &Endpoint,
    server: &Endpoint,
) -> (crate::Connection, crate::Connection) {
    let (accepted, client_connecting) = begin_staged_accept(client, server).await;
    let server_connecting = accepted.accept().unwrap();
    let (client_conn, server_conn) = join!(client_connecting, server_connecting);
    (client_conn.unwrap(), server_conn.unwrap())
}

#[tokio::test]
async fn staged_acceptor_buffers_zero_rtt_until_config_selection() {
    let _guard = subscribe();
    const TICKET_CONFIRMED: &[u8] = b"ticket";
    const EARLY_DATA: &[u8] = b"buffered zero rtt";

    let factory = EndpointFactory::new();
    let transport = Arc::new(TransportConfig::default());
    let selected_config = Arc::new(factory.server_config(transport.clone()));
    let server = Endpoint::new(
        factory.endpoint_config.clone(),
        Some((*selected_config).clone()),
        UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
        Arc::new(TokioRuntime),
    )
    .unwrap();
    let client = client_endpoint(factory.client_config(transport));

    // Complete one connection and exchange 1-RTT data so the client processes the session ticket.
    let client_connecting = client
        .connect(server.local_addr().unwrap(), "localhost")
        .unwrap();
    let server_connecting = server.accept().await.unwrap().accept().unwrap();
    let (client_conn, server_conn) = join!(client_connecting, server_connecting);
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();
    let mut ticket_stream = server_conn.open_uni().await.unwrap();
    ticket_stream.write_all(TICKET_CONFIRMED).await.unwrap();
    ticket_stream.finish().unwrap();
    let mut ticket_stream = client_conn.accept_uni().await.unwrap();
    assert_eq!(
        ticket_stream.read_to_end(usize::MAX).await.unwrap(),
        TICKET_CONFIRMED
    );
    client_conn.close(0u32.into(), b"resume");
    let _ = wait_closed(&server_conn).await;
    wait_idle(&server).await;
    wait_idle(&client).await;

    let client_conn = client
        .connect(server.local_addr().unwrap(), "localhost")
        .unwrap()
        .into_0rtt()
        .unwrap_or_else(|_| panic!("missing 0-RTT keys after receiving a session ticket"));
    let accepted = timeout(Duration::from_secs(5), async {
        server.accept().await.unwrap().acceptor().unwrap().await
    })
    .await
    .expect("timed out reading resumed ClientHello")
    .unwrap();

    // Keep `Accepted` alive while the client sends early data. The endpoint must buffer the
    // resulting datagrams until configuration selection creates the connection.
    let mut early_stream = client_conn.open_uni().await.unwrap();
    early_stream.write_all(EARLY_DATA).await.unwrap();
    early_stream.finish().unwrap();
    sleep(Duration::from_millis(25)).await;
    assert_eq!(server.open_connections(), 0);

    let server_conn = accepted
        .accept_with(selected_config)
        .unwrap()
        .into_0rtt()
        .unwrap_or_else(|_| unreachable!("servers always have 0.5-RTT keys"));
    let mut received = timeout(Duration::from_secs(5), server_conn.accept_uni())
        .await
        .expect("buffered 0-RTT stream was not replayed")
        .unwrap();
    assert!(received.is_0rtt());
    assert_eq!(received.read_to_end(usize::MAX).await.unwrap(), EARLY_DATA);
    client_conn.authenticated().await.unwrap();
    early_stream.stopped().await.unwrap();

    client_conn.close(0u32.into(), b"done");
    let _ = wait_closed(&server_conn).await;
    wait_idle(&server).await;
    wait_idle(&client).await;
}

#[tokio::test]
async fn staged_acceptor_verifies_client_identity() {
    let _guard = subscribe();
    let server_identity = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let client_identity = rcgen::generate_simple_self_signed(vec!["client".into()]).unwrap();

    let provider = Arc::new(default_provider());
    let mut client_roots = RootCertStore::empty();
    client_roots
        .add(client_identity.cert.der().clone())
        .unwrap();
    let verifier = WebPkiClientVerifier::builder(Arc::new(client_roots), provider.as_ref())
        .build()
        .unwrap();
    let server_crypto = rustls::ServerConfig::builder(provider)
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(
            Arc::new(Identity::from_cert_chain(vec![server_identity.cert.der().clone()]).unwrap()),
            PrivatePkcs8KeyDer::from(server_identity.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let selected_config = Arc::new(crate::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(server_crypto).unwrap(),
    )));
    let server = Endpoint::new(
        EndpointConfig::default(),
        Some((*selected_config).clone()),
        UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
        Arc::new(TokioRuntime),
    )
    .unwrap();

    let client_config = |identity: Option<&rcgen::CertifiedKey<rcgen::KeyPair>>| {
        let mut roots = RootCertStore::empty();
        roots.add(server_identity.cert.der().clone()).unwrap();
        let builder = rustls::ClientConfig::builder(Arc::new(default_provider()))
            .with_root_certificates(roots);
        let crypto = if let Some(identity) = identity {
            builder
                .with_client_auth_cert(
                    Arc::new(Identity::from_cert_chain(vec![identity.cert.der().clone()]).unwrap()),
                    PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into(),
                )
                .unwrap()
        } else {
            builder.with_no_client_auth().unwrap()
        };
        ClientConfig::new(Arc::new(QuicClientConfig::try_from(crypto).unwrap()))
    };

    let authenticated_client = client_endpoint(client_config(Some(&client_identity)));
    let (accepted, client_connecting) = begin_staged_accept(&authenticated_client, &server).await;
    let server_connecting = accepted.accept_with(selected_config.clone()).unwrap();
    let (client_conn, server_conn) = join!(client_connecting, server_connecting);
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();
    assert!(server_conn.peer_identity().is_some());
    client_conn.close(0u32.into(), b"authenticated");
    let _ = wait_closed(&server_conn).await;
    wait_idle(&server).await;
    wait_idle(&authenticated_client).await;

    let anonymous_client = client_endpoint(client_config(None));
    let (accepted, client_connecting) = begin_staged_accept(&anonymous_client, &server).await;
    let server_connecting = accepted.accept_with(selected_config).unwrap();
    let (client_result, server_result) = join!(client_connecting, server_connecting);
    assert!(
        server_result.is_err(),
        "missing client certificate reached the application"
    );
    if let Ok(client_conn) = client_result {
        assert!(matches!(
            wait_closed(&client_conn).await,
            crate::ConnectionError::ConnectionClosed(_)
                | crate::ConnectionError::ApplicationClosed(_)
        ));
    }
    wait_idle(&server).await;
    wait_idle(&anonymous_client).await;
    assert_eq!(server.open_connections(), 0);
}

#[tokio::test]
async fn dropping_pending_staged_acceptor_releases_incoming_slot() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint_with_max_incoming(1);
    let fragmented_client = fragmented_client_endpoint(&factory);
    let connecting = fragmented_client
        .connect(server.local_addr().unwrap(), "localhost")
        .unwrap();
    let acceptor = server.accept().await.unwrap().acceptor().unwrap();

    assert_eq!(server.open_connections(), 0);
    assert_wait_idle_pending(&server).await;
    drop(acceptor);
    assert!(
        timeout(Duration::from_secs(5), connecting)
            .await
            .unwrap()
            .is_err()
    );
    wait_idle(&server).await;
    wait_idle(&fragmented_client).await;

    // With max_incoming=1, a subsequent successful staged accept proves the dropped future
    // released its reservation.
    let client = factory.endpoint();
    let (client_conn, server_conn) = establish_staged_connection(&client, &server).await;
    client_conn.close(0u32.into(), b"done");
    let _ = wait_closed(&server_conn).await;
    wait_idle(&server).await;
    wait_idle(&client).await;
}

#[tokio::test]
async fn dropping_or_refusing_accepted_releases_incoming_slot() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint_with_max_incoming(1);

    for refuse in [false, true] {
        let client = factory.endpoint();
        let (accepted, connecting) = begin_staged_accept(&client, &server).await;
        assert_eq!(server.open_connections(), 0);
        assert_wait_idle_pending(&server).await;
        if refuse {
            accepted.refuse();
        } else {
            drop(accepted);
        }
        client.close(0u32.into(), b"test cleanup");
        assert!(
            timeout(Duration::from_secs(5), connecting)
                .await
                .unwrap()
                .is_err()
        );
        wait_idle(&server).await;
        wait_idle(&client).await;
    }

    let client = factory.endpoint();
    let (client_conn, server_conn) = establish_staged_connection(&client, &server).await;
    assert_eq!(server.open_connections(), 1);
    client_conn.close(0u32.into(), b"done");
    let _ = wait_closed(&server_conn).await;
    wait_idle(&server).await;
    wait_idle(&client).await;
}

#[tokio::test]
async fn endpoint_close_cancels_pending_staged_acceptor() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint();
    let client = fragmented_client_endpoint(&factory);
    let connecting = client
        .connect(server.local_addr().unwrap(), "localhost")
        .unwrap();
    let acceptor = server.accept().await.unwrap().acceptor().unwrap();
    tokio::pin!(acceptor);

    // Poll once to register the staged acceptor's dedicated notification and confirm the
    // fragmented ClientHello has not completed yet.
    tokio::select! {
        biased;
        result = &mut acceptor => panic!("fragmented ClientHello unexpectedly completed: {}", result.is_ok()),
        _ = std::future::ready(()) => {}
    }
    assert_wait_idle_pending(&server).await;
    server.close(0u32.into(), b"closing");
    let result = timeout(Duration::from_secs(5), &mut acceptor)
        .await
        .expect("endpoint close did not wake staged acceptor");
    let Err(error) = result else {
        panic!("staged acceptor completed after endpoint close");
    };
    assert!(matches!(error, crate::ConnectionError::LocallyClosed));
    client.close(0u32.into(), b"test cleanup");
    assert!(
        timeout(Duration::from_secs(5), connecting)
            .await
            .unwrap()
            .is_err()
    );
    assert_eq!(server.open_connections(), 0);
    wait_idle(&server).await;
    wait_idle(&client).await;
}

#[tokio::test]
async fn endpoint_close_rejects_staged_accept_after_client_hello() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint();
    let client = factory.endpoint();
    let (accepted, connecting) = begin_staged_accept(&client, &server).await;

    assert_eq!(server.open_connections(), 0);
    assert_wait_idle_pending(&server).await;
    server.close(0u32.into(), b"closing");
    let Err(error) = accepted.accept() else {
        panic!("staged accept succeeded after endpoint close");
    };
    assert!(matches!(error, crate::ConnectionError::LocallyClosed));

    client.close(0u32.into(), b"test cleanup");
    assert!(
        timeout(Duration::from_secs(5), connecting)
            .await
            .unwrap()
            .is_err()
    );
    wait_idle(&server).await;
    wait_idle(&client).await;
    assert_eq!(server.open_connections(), 0);
}

#[derive(Default)]
struct HandshakeBlocker {
    state: Mutex<HandshakeBlockerState>,
    changed: Condvar,
}

#[derive(Default)]
struct HandshakeBlockerState {
    started: bool,
    released: bool,
}

impl HandshakeBlocker {
    fn block(&self) {
        let mut state = self.state.lock().unwrap();
        state.started = true;
        self.changed.notify_all();
        while !state.released {
            state = self.changed.wait(state).unwrap();
        }
    }

    fn wait_until_started(&self) {
        let state = self.state.lock().unwrap();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(5), |state| !state.started)
            .unwrap();
        assert!(state.started, "timed out waiting for handshake to start");
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap();
        state.released = true;
        self.changed.notify_all();
    }
}

struct HandshakeReleaseGuard(Arc<HandshakeBlocker>);

impl Drop for HandshakeReleaseGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct BlockingServerConfig {
    inner: Arc<dyn ProtoServerConfig>,
    blocker: Arc<HandshakeBlocker>,
}

impl ProtoServerConfig for BlockingServerConfig {
    fn initial_keys(
        &self,
        version: u32,
        dst_cid: ConnectionId,
    ) -> Result<Keys, UnsupportedVersion> {
        self.inner.initial_keys(version, dst_cid)
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: ConnectionId, packet: &[u8]) -> [u8; 16] {
        self.inner.retry_tag(version, orig_dst_cid, packet)
    }

    fn start_session(
        self: Arc<Self>,
        version: u32,
        params: &TransportParameters,
    ) -> Box<dyn Session> {
        self.blocker.block();
        self.inner.clone().start_session(version, params)
    }
}

/// Wraps a socket so that a test can make its next receive fail, which ends the endpoint driver
#[derive(Debug)]
struct FailingSocket {
    inner: Box<dyn AsyncUdpSocket>,
    failure: Arc<SocketFailure>,
}

#[derive(Debug, Default)]
struct SocketFailure {
    armed: AtomicBool,
    recv_waker: Mutex<Option<Waker>>,
}

impl SocketFailure {
    /// Make the next receive fail, waking the endpoint driver so that it observes the failure
    fn trigger(&self) {
        self.armed.store(true, Ordering::SeqCst);
        if let Some(waker) = self.recv_waker.lock().unwrap().as_ref() {
            waker.wake_by_ref();
        }
    }
}

impl AsyncUdpSocket for FailingSocket {
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        self.inner.create_sender()
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        if self.failure.armed.load(Ordering::SeqCst) {
            return Poll::Ready(Err(io::Error::other("injected socket failure")));
        }
        *self.failure.recv_waker.lock().unwrap() = Some(cx.waker().clone());
        self.inner.poll_recv(cx, bufs, meta)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// Poll a connection driver before its registration returns, once the endpoint has failed.
#[derive(Debug)]
struct DriverLossRuntime {
    failure: Arc<SocketFailure>,
    stopped_on_first_poll: AtomicBool,
}

impl crate::runtime::Runtime for DriverLossRuntime {
    fn new_timer(&self, deadline: Instant) -> Pin<Box<dyn AsyncTimer>> {
        TokioRuntime.new_timer(deadline)
    }

    fn spawn(&self, mut future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        if self.failure.armed.load(Ordering::SeqCst) {
            let mut cx = Context::from_waker(Waker::noop());
            if future.as_mut().poll(&mut cx).is_ready() {
                self.stopped_on_first_poll.store(true, Ordering::SeqCst);
                return;
            }
        }
        TokioRuntime.spawn(future);
    }

    fn wrap_udp_socket(&self, socket: UdpSocket) -> io::Result<Box<dyn AsyncUdpSocket>> {
        TokioRuntime.wrap_udp_socket(socket)
    }

    fn now(&self) -> Instant {
        TokioRuntime.now()
    }
}

fn localhost_socket() -> Box<dyn AsyncUdpSocket> {
    TokioRuntime
        .wrap_udp_socket(
            UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap(),
        )
        .unwrap()
}

fn blocking_server_pair(
    server_alpn: &[u8],
    client_alpn: &[u8],
    server_socket: Box<dyn AsyncUdpSocket>,
    server_runtime: Arc<dyn crate::runtime::Runtime>,
) -> (Endpoint, Endpoint, Arc<HandshakeBlocker>) {
    let factory = EndpointFactory::new();
    let key = PrivateKeyDer::Pkcs8(factory.cert.signing_key.serialize_der().into());
    let mut server_crypto = rustls::ServerConfig::builder(Arc::new(default_provider()))
        .with_no_client_auth()
        .with_single_cert(
            Arc::new(Identity::from_cert_chain(vec![factory.cert.cert.der().clone()]).unwrap()),
            key,
        )
        .unwrap();
    server_crypto.alpn_protocols = vec![ApplicationProtocol::from(server_alpn.to_vec())];
    let mut server_config = crate::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(server_crypto).unwrap(),
    ));
    let blocker = Arc::new(HandshakeBlocker::default());
    server_config.crypto = Arc::new(BlockingServerConfig {
        inner: server_config.crypto.clone(),
        blocker: blocker.clone(),
    });

    let server = Endpoint::new_with_abstract_socket(
        factory.endpoint_config.clone(),
        Some(server_config),
        server_socket,
        server_runtime,
    )
    .unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(factory.cert.cert.der().clone()).unwrap();
    let client = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let mut client_crypto = rustls::ClientConfig::builder(Arc::new(default_provider()))
        .with_root_certificates(roots)
        .with_no_client_auth()
        .unwrap();
    client_crypto.alpn_protocols = vec![ApplicationProtocol::from(client_alpn.to_vec())];
    client.set_default_client_config(ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(client_crypto).unwrap(),
    )));

    (client, server, blocker)
}

async fn wait_for_blocked_handshake(blocker: Arc<HandshakeBlocker>) {
    tokio::task::spawn_blocking(move || blocker.wait_until_started())
        .await
        .unwrap();
}

async fn accept_with_blocked_start_session(
    server: Endpoint,
) -> Result<crate::Connection, crate::ConnectionError> {
    let incoming = server.accept().await.unwrap();
    // The test crypto provider intentionally blocks in `start_session`, so run
    // accept on the blocking pool rather than parking a Tokio worker thread.
    let connecting = tokio::task::spawn_blocking(move || incoming.accept())
        .await
        .unwrap()?;
    connecting.await
}

struct BlockedHandshake {
    client: Endpoint,
    server: Endpoint,
    blocker: Arc<HandshakeBlocker>,
    release_guard: HandshakeReleaseGuard,
    accept: tokio::task::JoinHandle<Result<crate::Connection, crate::ConnectionError>>,
    connect: tokio::task::JoinHandle<Result<crate::Connection, crate::ConnectionError>>,
}

fn blocked_handshake(server_alpn: &[u8], client_alpn: &[u8]) -> BlockedHandshake {
    blocked_handshake_with_socket(server_alpn, client_alpn, localhost_socket())
}

fn blocked_handshake_with_socket(
    server_alpn: &[u8],
    client_alpn: &[u8],
    server_socket: Box<dyn AsyncUdpSocket>,
) -> BlockedHandshake {
    blocked_handshake_with_runtime(
        server_alpn,
        client_alpn,
        server_socket,
        Arc::new(TokioRuntime),
    )
}

fn blocked_handshake_with_runtime(
    server_alpn: &[u8],
    client_alpn: &[u8],
    server_socket: Box<dyn AsyncUdpSocket>,
    server_runtime: Arc<dyn crate::runtime::Runtime>,
) -> BlockedHandshake {
    let (client, server, blocker) =
        blocking_server_pair(server_alpn, client_alpn, server_socket, server_runtime);
    let server_addr = server.local_addr().unwrap();

    let accept = tokio::spawn({
        let server = server.clone();
        async move { accept_with_blocked_start_session(server).await }
    });
    let connect = tokio::spawn({
        let client = client.clone();
        async move { client.connect(server_addr, "localhost").unwrap().await }
    });

    BlockedHandshake {
        client,
        server,
        blocker: blocker.clone(),
        release_guard: HandshakeReleaseGuard(blocker),
        accept,
        connect,
    }
}

async fn await_connection(
    task: tokio::task::JoinHandle<Result<crate::Connection, crate::ConnectionError>>,
) -> Result<crate::Connection, crate::ConnectionError> {
    timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
}

async fn assert_wait_idle_pending(endpoint: &Endpoint) {
    assert!(
        timeout(Duration::from_millis(50), endpoint.wait_idle())
            .await
            .is_err()
    );
}

async fn wait_idle(endpoint: &Endpoint) {
    timeout(Duration::from_secs(5), endpoint.wait_idle())
        .await
        .unwrap();
}

/// A parked `wait_idle` must not hang when the endpoint driver is dropped.
///
/// `EndpointDriver::drop` clears the connection senders, which is what makes
/// the endpoint idle, but it wakes only `incoming`. A caller already parked on
/// `idle` is therefore never woken, and with the driver gone nothing else can
/// wake it. `EndpointInner::accept` already guards this same hazard for accepts
/// that complete after driver loss.
#[test]
fn wait_idle_returns_when_the_driver_is_dropped() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();

    // The endpoint under test owns its runtime, so shutting that runtime down
    // drops its driver.
    let endpoint_runtime = rt_threaded();
    let endpoint_handle = endpoint_runtime.handle().clone();
    let endpoint = {
        let _guard = endpoint_runtime.enter();
        factory.endpoint()
    };
    let endpoint_addr = endpoint.local_addr().unwrap();

    // A peer on a second runtime, so a live connection exists to wait for.
    let peer_runtime = rt_threaded();
    let peer = {
        let _guard = peer_runtime.enter();
        factory.endpoint()
    };
    let peer_handle = peer_runtime.handle().clone();
    // Accept concurrently: the client's handshake cannot complete until the
    // server drives its half, and the accepted handle must stay alive or the
    // connection would close and the endpoint become idle before the assertion.
    let accepted = {
        let handle = endpoint_handle.clone();
        let endpoint = endpoint.clone();
        std::thread::spawn(move || {
            handle.block_on(async {
                let incoming = endpoint.accept().await.expect("incoming");
                incoming.await.expect("accept")
            })
        })
    };
    let connection = peer_handle.block_on(async {
        peer.connect(endpoint_addr, "localhost")
            .expect("connect")
            .await
            .expect("connection")
    });
    let _server_connection = accepted.join().expect("accept thread");

    // Park `wait_idle`; it blocks while that connection is live.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let waiter = {
        let handle = endpoint_handle.clone();
        let endpoint = endpoint.clone();
        std::thread::spawn(move || {
            handle.block_on(endpoint.wait_idle());
            let _ = done_tx.send(());
        })
    };

    // Otherwise a pass below would be vacuous.
    assert!(
        done_rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "wait_idle returned before the driver was dropped"
    );

    // Dropping the runtime drops the endpoint driver.
    endpoint_runtime.shutdown_background();

    let woke = done_rx.recv_timeout(Duration::from_secs(10)).is_ok();
    drop(connection);
    drop(peer);
    drop(peer_runtime);
    assert!(
        woke,
        "wait_idle never returned after the endpoint driver was dropped"
    );
    let _ = waiter.join();
}

async fn wait_closed(conn: &crate::Connection) -> crate::ConnectionError {
    timeout(Duration::from_secs(5), conn.closed())
        .await
        .unwrap()
}

#[tokio::test]
async fn zero_rtt() {
    let _guard = subscribe();
    let endpoint = endpoint();

    const MSG0: &[u8] = b"zero";
    const MSG1: &[u8] = b"one";
    let endpoint2 = endpoint.clone();
    let accept_connection = move |expect_0rtt| {
        let endpoint2 = endpoint2.clone();
        async move {
            let incoming = endpoint2.accept().await.unwrap().accept().unwrap();
            let connection = incoming.into_0rtt().unwrap_or_else(|_| unreachable!());
            let c = connection.clone();
            tokio::spawn(async move {
                while let Ok(mut x) = c.accept_uni().await {
                    assert_eq!(x.is_0rtt(), expect_0rtt);
                    let msg = x.read_to_end(usize::MAX).await.unwrap();
                    assert_eq!(msg, MSG0);
                }
            });
            info!("sending 0.5-RTT");
            let mut s = connection.open_uni().await.expect("open_uni");
            s.write_all(MSG0).await.expect("write");
            s.finish().unwrap();
            connection.authenticated().await.expect("connected");
            info!("sending 1-RTT");
            let mut s = connection.open_uni().await.expect("open_uni");
            s.write_all(MSG1).await.expect("write");
            // The peer might close the connection before ACKing
            let _ = s.finish();
        }
    };

    tokio::spawn(accept_connection(false));

    let connection = endpoint
        .connect(endpoint.local_addr().unwrap(), "localhost")
        .unwrap()
        .into_0rtt()
        .expect_err("0-RTT succeeded without keys")
        .await
        .expect("connect");

    {
        let mut stream = connection.accept_uni().await.expect("incoming streams");
        let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
        assert_eq!(msg, MSG0);
        // Read a 1-RTT message to ensure the handshake completes fully, allowing the server's
        // NewSessionTicket frame to be received.
        let mut stream = connection.accept_uni().await.expect("incoming streams");
        let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
        assert_eq!(msg, MSG1);
        drop(connection);
    }

    info!("initial connection complete");

    let connection = endpoint
        .connect(endpoint.local_addr().unwrap(), "localhost")
        .unwrap()
        .into_0rtt()
        .unwrap_or_else(|_| panic!("missing 0-RTT keys"));

    // Send something before the handshake can make progress, thereby forcing 0-RTT
    let mut stream_0rtt = connection.open_uni().await.expect("0-RTT open uni");
    info!("sending 0-RTT");
    stream_0rtt.write_all(MSG0).await.expect("0-RTT write");
    stream_0rtt.finish().unwrap();

    tokio::spawn(accept_connection(true));

    // Receive 0.5-RTT
    let mut stream = connection.accept_uni().await.expect("incoming streams");
    let msg = stream.read_to_end(usize::MAX).await.expect("read_to_end");
    assert_eq!(msg, MSG0);
    connection.authenticated().await.expect("connected");

    // Ensure 0-RTT was accepted
    stream_0rtt.stopped().await.expect("0-RTT stopped");

    // Allow the connection to close
    drop((stream_0rtt, stream, connection));

    endpoint.wait_idle().await;
}

#[test]
#[cfg_attr(
    any(target_os = "solaris", target_os = "illumos"),
    ignore = "Fails on Solaris and Illumos"
)]
fn echo_v6() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
        nr_streams: 1,
        stream_size: 10 * 1024,
        receive_window: None,
        stream_receive_window: None,
    });
}

#[test]
#[cfg_attr(target_os = "solaris", ignore = "Sometimes hangs in poll() on Solaris")]
fn echo_v4() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 1,
        stream_size: 10 * 1024,
        receive_window: None,
        stream_receive_window: None,
    });
}

#[test]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn echo_dualstack() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 1,
        stream_size: 10 * 1024,
        receive_window: None,
        stream_receive_window: None,
    });
}

#[cfg_attr(
    any(target_os = "solaris", target_os = "illumos"),
    ignore = "Fails on Solaris and Illumos"
)]
#[tokio::test]
async fn specific_v6_addr() {
    let _guard = subscribe();
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0);

    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let server = Endpoint::server(
        crate::ServerConfig::with_single_cert(
            vec![cert.cert.der().clone()],
            PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
        )
        .unwrap(),
        addr,
    )
    .unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let client = Endpoint::client(addr).unwrap();
    client
        .set_default_client_config(ClientConfig::with_root_certificates(Arc::new(roots)).unwrap());

    join!(
        async { server.accept().await.unwrap().await.unwrap() },
        async {
            client
                .connect(server.local_addr().unwrap(), "localhost")
                .unwrap()
                .await
                .unwrap()
        },
    );
}

#[test]
#[ignore]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_receive_window() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 50,
        stream_size: 25 * 1024 + 11,
        receive_window: Some(37),
        stream_receive_window: Some(100 * 1024 * 1024),
    });
}

#[test]
#[ignore]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_stream_receive_window() {
    // Note that there is no point in running this with too many streams,
    // since the window is only active within a stream.
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 2,
        stream_size: 250 * 1024 + 11,
        receive_window: Some(100 * 1024 * 1024),
        stream_receive_window: Some(37),
    });
}

#[test]
#[ignore]
#[cfg_attr(target_os = "solaris", ignore = "Hangs in poll() on Solaris")]
fn stress_both_windows() {
    run_echo(EchoArgs {
        client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        server_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        nr_streams: 50,
        stream_size: 25 * 1024 + 11,
        receive_window: Some(37),
        stream_receive_window: Some(37),
    });
}

fn run_echo(args: EchoArgs) {
    let _guard = subscribe();
    let runtime = rt_basic();
    let handle = {
        // Use small receive windows
        let mut transport_config = TransportConfig::default();
        if let Some(receive_window) = args.receive_window {
            transport_config.receive_window(receive_window.try_into().unwrap());
        }
        if let Some(stream_receive_window) = args.stream_receive_window {
            transport_config.stream_receive_window(stream_receive_window.try_into().unwrap());
        }
        transport_config.max_concurrent_bidi_streams(1_u8.into());
        transport_config.max_concurrent_uni_streams(1_u8.into());
        let transport_config = Arc::new(transport_config);

        // We don't use the `endpoint` helper here because we want two different endpoints with
        // different addresses.
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let cert = CertificateDer::from(cert.cert);
        let mut server_config =
            crate::ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();

        server_config.transport = transport_config.clone();
        let server_sock = UdpSocket::bind(args.server_addr).unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let server = {
            let _guard = runtime.enter();
            let _guard = error_span!("server").entered();
            Endpoint::new(
                Default::default(),
                Some(server_config),
                server_sock,
                Arc::new(TokioRuntime),
            )
            .unwrap()
        };

        let mut roots = RootCertStore::empty();
        roots.add(cert).unwrap();
        let mut client_crypto = rustls::ClientConfig::builder(Arc::new(default_provider()))
            .with_root_certificates(roots)
            .with_no_client_auth()
            .unwrap();
        client_crypto.key_log = Arc::new(rustls_util::KeyLogFile::new());

        let client = {
            let _guard = runtime.enter();
            let _guard = error_span!("client").entered();
            Endpoint::client(args.client_addr).unwrap()
        };
        let mut client_config =
            ClientConfig::new(Arc::new(QuicClientConfig::try_from(client_crypto).unwrap()));
        client_config.transport_config(transport_config);
        client.set_default_client_config(client_config);

        let handle = runtime.spawn(async move {
            let incoming = server.accept().await.unwrap();

            // Note for anyone modifying the platform support in this test:
            // If `local_ip` gets available on additional platforms - which
            // requires modifying this test - please update the list of supported
            // platforms in the doc comment of `quinn_udp::RecvMeta::dst_ip`.
            if cfg!(target_os = "linux")
                || cfg!(target_os = "android")
                || cfg!(target_os = "freebsd")
                || cfg!(target_os = "openbsd")
                || cfg!(target_os = "netbsd")
                || cfg!(target_os = "macos")
                || cfg!(target_os = "windows")
            {
                let local_ip = incoming.local_ip().expect("Local IP must be available");
                assert!(local_ip.is_loopback());
            } else {
                assert_eq!(None, incoming.local_ip());
            }

            let new_conn = incoming.await.unwrap();
            tokio::spawn(async move {
                while let Ok(stream) = new_conn.accept_bi().await {
                    tokio::spawn(echo(stream));
                }
            });
            server.wait_idle().await;
        });

        info!("connecting from {} to {}", args.client_addr, server_addr);
        runtime.block_on(
            async move {
                let new_conn = client
                    .connect(server_addr, "localhost")
                    .unwrap()
                    .await
                    .expect("connect");

                /// This is just an arbitrary number to generate deterministic test data
                const SEED: u64 = 0x12345678;

                for i in 0..args.nr_streams {
                    println!("Opening stream {i}");
                    let (mut send, mut recv) = new_conn.open_bi().await.expect("stream open");
                    let msg = gen_data(args.stream_size, SEED);

                    let send_task = async {
                        send.write_all(&msg).await.expect("write");
                        send.finish().unwrap();
                    };
                    let recv_task = async { recv.read_to_end(usize::MAX).await.expect("read") };

                    let (_, data) = tokio::join!(send_task, recv_task);

                    assert_eq!(data[..], msg[..], "Data mismatch");
                }
                new_conn.close(0u32.into(), b"done");
                client.wait_idle().await;
            }
            .instrument(error_span!("client")),
        );
        handle
    };
    runtime.block_on(handle).unwrap();
}

struct EchoArgs {
    client_addr: SocketAddr,
    server_addr: SocketAddr,
    nr_streams: usize,
    stream_size: usize,
    receive_window: Option<u64>,
    stream_receive_window: Option<u64>,
}

async fn echo((mut send, mut recv): (SendStream, RecvStream)) {
    loop {
        // These are 32 buffers, for reading approximately 32kB at once
        #[rustfmt::skip]
        let mut bufs = [
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
            Bytes::new(), Bytes::new(), Bytes::new(), Bytes::new(),
        ];

        match recv.read_chunks(&mut bufs).await.expect("read chunks") {
            Some(n) => {
                send.write_all_chunks(&mut bufs[..n])
                    .await
                    .expect("write chunks");
            }
            None => break,
        }
    }

    let _ = send.finish();
}

fn gen_data(size: usize, seed: u64) -> Vec<u8> {
    let mut rng: StdRng = SeedableRng::seed_from_u64(seed);
    let mut buf = vec![0; size];
    rng.fill_bytes(&mut buf);
    buf
}

fn subscribe() -> tracing::subscriber::DefaultGuard {
    let sub = tracing_subscriber::FmtSubscriber::builder()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(|| TestWriter)
        .finish();
    tracing::subscriber::set_default(sub)
}

struct TestWriter;

impl io::Write for TestWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        print!(
            "{}",
            str::from_utf8(buf).expect("tried to log invalid UTF-8")
        );
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        io::stdout().flush()
    }
}

fn rt_basic() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

fn rt_threaded() -> Runtime {
    Builder::new_multi_thread().enable_all().build().unwrap()
}

#[tokio::test]
async fn retry_after_rebind() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = factory.endpoint();
    let client = factory.endpoint();
    server
        .rebind(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap())
        .unwrap();

    timeout(Duration::from_secs(5), async {
        let connecting = client
            .connect(server.local_addr().unwrap(), "localhost")
            .unwrap();
        let incoming = server.accept().await.unwrap();
        assert!(!incoming.remote_address_validated());
        incoming.retry().unwrap();

        let incoming = server.accept().await.unwrap();
        assert!(incoming.remote_address_validated());
        let (accepted, connected) = join!(incoming, connecting);
        let _server_connection = accepted.unwrap();
        let _client_connection = connected.unwrap();
        server.close(0u32.into(), b"done");
        client.close(0u32.into(), b"done");
    })
    .await
    .expect("retried handshake must complete using the rebound socket");
}

#[tokio::test]
async fn rebind_recv() {
    let _guard = subscribe();

    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let cert = CertificateDer::from(cert.cert);

    let mut roots = RootCertStore::empty();
    roots.add(cert.clone()).unwrap();

    let client = Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let mut client_config = ClientConfig::with_root_certificates(Arc::new(roots)).unwrap();
    client_config.transport_config(Arc::new({
        let mut cfg = TransportConfig::default();
        cfg.max_concurrent_uni_streams(1u32.into());
        cfg
    }));
    client.set_default_client_config(client_config);

    let server_config =
        crate::ServerConfig::with_single_cert(vec![cert.clone()], key.into()).unwrap();
    let server = {
        let _guard = tracing::error_span!("server").entered();
        Endpoint::server(
            server_config,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .unwrap()
    };
    let server_addr = server.local_addr().unwrap();

    const MSG: &[u8; 5] = b"hello";

    let write_send = Arc::new(tokio::sync::Notify::new());
    let write_recv = write_send.clone();
    let connected_send = Arc::new(tokio::sync::Notify::new());
    let connected_recv = connected_send.clone();
    let server = tokio::spawn(async move {
        let connection = server.accept().await.unwrap().await.unwrap();
        info!("got conn");
        connected_send.notify_one();
        write_recv.notified().await;
        let mut stream = connection.open_uni().await.unwrap();
        stream.write_all(MSG).await.unwrap();
        stream.finish().unwrap();
        // Wait for the stream to be closed, one way or another.
        _ = stream.stopped().await;
    });

    let connection = {
        let _guard = tracing::error_span!("client").entered();
        client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap()
    };
    info!("connected");
    connected_recv.notified().await;
    client
        .rebind(UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap())
        .unwrap();
    info!("rebound");
    write_send.notify_one();
    let mut stream = connection.accept_uni().await.unwrap();
    assert_eq!(stream.read_to_end(MSG.len()).await.unwrap(), MSG);
    server.await.unwrap();
}

/// Verify endpoint behavior while a connection is between `start_accept` and `finish_accept`:
/// `open_connections` must be 0, and `wait_idle` must not complete while `pending_accepts > 0`.
/// After the accept completes and the connection is closed, `wait_idle` must resolve.
#[tokio::test]
async fn split_accept_wait_idle_and_open_connections() {
    let _guard = subscribe();
    let BlockedHandshake {
        client,
        server,
        blocker,
        release_guard: _release_guard,
        accept,
        connect,
    } = blocked_handshake(b"test", b"test");

    wait_for_blocked_handshake(blocker.clone()).await;
    assert_eq!(server.open_connections(), 0);
    assert_wait_idle_pending(&server).await;

    blocker.release();

    let client_conn = await_connection(connect).await.unwrap();
    let server_conn = await_connection(accept).await.unwrap();
    assert_eq!(server.open_connections(), 1);

    client_conn.close(0u32.into(), b"done");
    let _ = wait_closed(&client_conn).await;
    let _ = wait_closed(&server_conn).await;
    wait_idle(&server).await;
    wait_idle(&client).await;
}

/// A failed accept never becomes a connection, so no Drained event will wake idle waiters.
#[tokio::test]
async fn split_accept_failure_wakes_idle_waiter() {
    let _guard = subscribe();
    let BlockedHandshake {
        client,
        server,
        blocker,
        release_guard: _release_guard,
        accept,
        connect,
    } = blocked_handshake(b"server", b"client");

    wait_for_blocked_handshake(blocker.clone()).await;
    assert_eq!(server.open_connections(), 0);

    let mut idle = pin!(server.wait_idle());
    let (waker, wake_counter) = new_count_waker();
    assert!(
        idle.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert_eq!(wake_counter.wakes(), 0);

    blocker.release();
    let error = await_connection(accept).await.unwrap_err();
    assert!(matches!(
        error,
        crate::ConnectionError::TransportError(error)
            if error.code == proto::TransportErrorCode::crypto(0x78)
    ));
    // Repolling wait_idle alone would hide a missing notification now that the endpoint is
    // idle. Verify that the waiter registered before the failure was actually woken.
    assert!(wake_counter.wakes() > 0);
    timeout(Duration::from_secs(5), idle).await.unwrap();
    assert_eq!(server.open_connections(), 0);

    assert!(await_connection(connect).await.is_err());
    wait_idle(&client).await;
}

/// Verify that calling `Endpoint::close` while a connection is in the `Accepting` state
/// (between `start_accept` and `finish_accept`) produces `LocallyClosed` on the server side
/// and `ConnectionClosed` on the client side, and that `wait_idle` resolves afterward.
#[tokio::test]
async fn split_accept_close_during_pending_accept() {
    let _guard = subscribe();
    let BlockedHandshake {
        client,
        server,
        blocker,
        release_guard: _release_guard,
        accept,
        connect,
    } = blocked_handshake(b"test", b"test");

    wait_for_blocked_handshake(blocker.clone()).await;
    server.close(0u32.into(), b"closing");
    assert_wait_idle_pending(&server).await;

    blocker.release();

    match await_connection(accept).await {
        Ok(conn) => {
            let err = wait_closed(&conn).await;
            assert!(matches!(err, crate::ConnectionError::LocallyClosed));
        }
        Err(err) => assert!(matches!(err, crate::ConnectionError::LocallyClosed)),
    }

    match await_connection(connect).await {
        Ok(conn) => {
            let err = wait_closed(&conn).await;
            assert!(matches!(err, crate::ConnectionError::ConnectionClosed(_)));
        }
        Err(err) => {
            assert!(matches!(err, crate::ConnectionError::ConnectionClosed(_)));
        }
    }

    wait_idle(&server).await;
    wait_idle(&client).await;
    assert_eq!(server.open_connections(), 0);
}

/// The endpoint driver may exit while an accept runs without the lock. The connection registered
/// afterwards must still be told that the driver is gone, so that its `Connecting` fails promptly
/// and `wait_idle` does not wait on a connection nobody drives.
#[tokio::test]
async fn split_accept_driver_lost_during_handshake() {
    let _guard = subscribe();
    let failure = Arc::new(SocketFailure::default());
    let socket = Box::new(FailingSocket {
        inner: localhost_socket(),
        failure: failure.clone(),
    });
    let BlockedHandshake {
        client,
        server,
        blocker,
        release_guard: _release_guard,
        accept,
        connect,
    } = blocked_handshake_with_socket(b"test", b"test", socket);

    wait_for_blocked_handshake(blocker.clone()).await;
    // Fail the server socket, which ends the endpoint driver while the handshake is blocked.
    // `accept` yields `None` once the driver is gone.
    failure.trigger();
    assert!(
        timeout(Duration::from_secs(5), server.accept())
            .await
            .unwrap()
            .is_none()
    );

    // Register an idle waiter while the accept is still pending. Nothing but the accept's
    // completion can wake it now that the driver is gone.
    let mut idle = pin!(server.wait_idle());
    let (waker, wake_counter) = new_count_waker();
    assert!(
        idle.as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    assert_eq!(wake_counter.wakes(), 0);

    blocker.release();
    // Without the fix this waits for the handshake timeout, well past `await_connection`'s limit.
    assert!(await_connection(accept).await.is_err());
    assert!(wake_counter.wakes() > 0);
    timeout(Duration::from_secs(5), idle).await.unwrap();

    client.close(0u32.into(), b"done");
    assert!(await_connection(connect).await.is_err());
    wait_idle(&client).await;
}

#[tokio::test]
async fn split_accept_driver_lost_before_connection_spawn() {
    let _guard = subscribe();
    let failure = Arc::new(SocketFailure::default());
    let runtime = Arc::new(DriverLossRuntime {
        failure: failure.clone(),
        stopped_on_first_poll: AtomicBool::new(false),
    });
    let socket = Box::new(FailingSocket {
        inner: localhost_socket(),
        failure: failure.clone(),
    });
    let BlockedHandshake {
        client,
        server,
        blocker,
        release_guard: _release_guard,
        accept,
        connect,
    } = blocked_handshake_with_runtime(b"test", b"test", socket, runtime.clone());

    wait_for_blocked_handshake(blocker.clone()).await;
    failure.trigger();
    assert!(
        timeout(Duration::from_secs(5), server.accept())
            .await
            .unwrap()
            .is_none()
    );

    blocker.release();
    // The runtime polls the connection driver before registration returns. It must observe the
    // closed event channel immediately, before transmitting any handshake packets.
    assert!(await_connection(accept).await.is_err());
    assert!(
        runtime.stopped_on_first_poll.load(Ordering::SeqCst),
        "connection driver ran before its event channel was closed"
    );
    wait_idle(&server).await;

    client.close(0u32.into(), b"done");
    assert!(await_connection(connect).await.is_err());
    wait_idle(&client).await;
}

#[tokio::test]
async fn remote_address_monitoring() {
    let _guard = subscribe();

    let factory = EndpointFactory::new();
    let server = factory.endpoint();
    let server_addr = server.local_addr().unwrap();
    let client = factory.endpoint();

    let trigger_migration = Arc::new(tokio::sync::Notify::new());
    let trigger_migration_clone = trigger_migration.clone();

    let server_task = tokio::spawn(async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        let old_remote = conn.remote_address();
        let mut addr_watch = conn.watch_remote_address();

        trigger_migration_clone.notify_one();

        let addr_a = addr_watch.wait().await.unwrap();
        assert_eq!(addr_a.port(), 23_001);
        assert_ne!(old_remote, addr_a);

        trigger_migration_clone.notify_one();

        let addr_b = addr_watch.wait().await.unwrap();
        assert_eq!(addr_b.port(), 23_003);
        assert_ne!(addr_a, addr_b);
    });

    let client_conn = client
        .connect(server_addr, "localhost")
        .unwrap()
        .await
        .unwrap();

    let mut port = 23_000;
    let mut migrate = async || {
        port += 1;
        client
            .rebind(
                UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)).unwrap(),
            )
            .unwrap();

        // send data from the new socket to trigger migration on the server
        let mut stream = client_conn.open_uni().await.unwrap();
        stream.write_all(b"hello").await.unwrap();
        stream.finish().unwrap();
    };

    trigger_migration.notified().await;
    migrate().await;
    trigger_migration.notified().await;
    migrate().await;
    migrate().await;

    server_task.await.unwrap();
    client_conn.close(0u32.into(), b"done");
}

#[tokio::test]
async fn stream_id_flow_control() {
    let _guard = subscribe();
    let mut cfg = TransportConfig::default();
    cfg.max_concurrent_uni_streams(1u32.into());
    let endpoint = endpoint_with_config(cfg);

    let (client, server) = tokio::join!(
        endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap(),
        async { endpoint.accept().await.unwrap().await }
    );
    let client = client.unwrap();
    let server = server.unwrap();

    // If `open_uni` doesn't get unblocked when the previous stream is dropped, this will time out.
    tokio::join!(
        async {
            client.open_uni().await.unwrap();
        },
        async {
            client.open_uni().await.unwrap();
        },
        async {
            client.open_uni().await.unwrap();
        },
        async {
            server.accept_uni().await.unwrap();
            server.accept_uni().await.unwrap();
        }
    );
}

#[tokio::test]
async fn two_datagram_readers() {
    let _guard = subscribe();
    let endpoint = endpoint();

    let (client, server) = tokio::join!(
        endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap(),
        async { endpoint.accept().await.unwrap().await }
    );
    let client = client.unwrap();
    let server = server.unwrap();

    let done = tokio::sync::Notify::new();
    let (a, b, ()) = tokio::join!(
        async {
            let x = client.read_datagram().await.unwrap();
            done.notify_waiters();
            x
        },
        async {
            let x = client.read_datagram().await.unwrap();
            done.notify_waiters();
            x
        },
        async {
            server.send_datagram(b"one"[..].into()).unwrap();
            done.notified().await;
            server.send_datagram_wait(b"two"[..].into()).await.unwrap();
        }
    );
    assert!(*a == *b"one" || *b == *b"one");
    assert!(*a == *b"two" || *b == *b"two");
}

#[tokio::test]
async fn ping_reaches_peer() {
    let _guard = subscribe();
    let endpoint = endpoint();

    let (client, server) = tokio::join!(
        endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap(),
        async { endpoint.accept().await.unwrap().await }
    );
    let client = client.unwrap();
    let server = server.unwrap();

    let before = server.stats().frame_rx.ping;
    client.ping();
    timeout(Duration::from_secs(5), async {
        while server.stats().frame_rx.ping == before {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("peer received no PING");
}

#[tokio::test]
async fn read_datagrams() {
    let _guard = subscribe();
    let endpoint = endpoint();

    let (client, server) = tokio::join!(
        endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap(),
        async { endpoint.accept().await.unwrap().await }
    );
    let client = client.unwrap();
    let server = server.unwrap();

    assert_eq!(client.read_datagrams(&mut []).await.unwrap(), 0);

    let sent = [&b"one"[..], b"two", b"three"];
    for x in sent {
        server.send_datagram(Bytes::from_static(x)).unwrap();
    }
    let mut bufs = [Bytes::new(), Bytes::new()];
    let mut received = Vec::new();
    while received.len() < sent.len() {
        let n = client.read_datagrams(&mut bufs).await.unwrap();
        assert!((1..=bufs.len()).contains(&n));
        received.extend_from_slice(&bufs[..n]);
    }
    assert_eq!(received, sent);

    server.close(0u32.into(), b"done");
    assert!(matches!(
        client.read_datagrams(&mut bufs).await,
        Err(crate::ConnectionError::ApplicationClosed(_))
    ));
}

#[tokio::test]
async fn multiple_conns_with_zero_length_cids() {
    let _guard = subscribe();
    let mut factory = EndpointFactory::new();
    factory
        .endpoint_config
        .cid_generator(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(0))));
    let server = {
        let _guard = error_span!("server").entered();
        factory.endpoint()
    };
    let server_addr = server.local_addr().unwrap();

    let client1 = {
        let _guard = error_span!("client1").entered();
        factory.endpoint()
    };
    let client2 = {
        let _guard = error_span!("client2").entered();
        factory.endpoint()
    };

    let client1 = async move {
        let conn = client1
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        conn.closed().await;
    }
    .instrument(error_span!("client1"));
    let client2 = async move {
        let conn = client2
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        conn.closed().await;
    }
    .instrument(error_span!("client2"));
    let server = async move {
        let client1 = server.accept().await.unwrap().await.unwrap();
        let client2 = server.accept().await.unwrap().await.unwrap();
        // Both connections are now concurrently live.
        client1.close(42u32.into(), &[]);
        client2.close(42u32.into(), &[]);
    }
    .instrument(error_span!("server"));
    tokio::join!(client1, client2, server);
}

#[tokio::test]
async fn stream_stopped() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = {
        let _guard = error_span!("server").entered();
        factory.endpoint()
    };
    let server_addr = server.local_addr().unwrap();

    let client = {
        let _guard = error_span!("client1").entered();
        factory.endpoint()
    };

    let client = async move {
        let conn = client
            .connect(server_addr, "localhost")
            .unwrap()
            .await
            .unwrap();
        let mut stream = conn.open_uni().await.unwrap();
        let stopped1 = stream.stopped();
        let stopped2 = stream.stopped();
        let stopped3 = stream.stopped();

        stream.write_all(b"hi").await.unwrap();
        // spawn one of the futures into a task
        let stopped1 = tokio::task::spawn(stopped1);
        // verify that both futures resolved
        let (stopped1, stopped2) = tokio::join!(stopped1, stopped2);
        assert!(matches!(stopped1, Ok(Ok(Some(val))) if val == 42u32.into()));
        assert!(matches!(stopped2, Ok(Some(val)) if val == 42u32.into()));
        // drop the stream
        drop(stream);
        // verify that a future also resolves after dropping the stream
        let stopped3 = stopped3.await;
        assert_eq!(stopped3, Ok(Some(42u32.into())));
    };
    let client = timeout(Duration::from_millis(100), client).instrument(error_span!("client"));
    let server = async move {
        let conn = server.accept().await.unwrap().await.unwrap();
        let mut stream = conn.accept_uni().await.unwrap();
        let mut buf = [0u8; 2];
        stream.read_exact(&mut buf).await.unwrap();
        stream.stop(42u32.into()).unwrap();
        conn
    }
    .instrument(error_span!("server"));
    let (client, conn) = tokio::join!(client, server);
    client.expect("timeout");
    drop(conn);
}

#[tokio::test]
async fn stream_stopped_2() {
    let _guard = subscribe();
    let endpoint = endpoint();

    let (conn, _server_conn) = tokio::try_join!(
        endpoint
            .connect(endpoint.local_addr().unwrap(), "localhost")
            .unwrap(),
        async { endpoint.accept().await.unwrap().await }
    )
    .unwrap();
    let send_stream = conn.open_uni().await.unwrap();
    let stopped = timeout(Duration::from_millis(100), send_stream.stopped())
        .instrument(error_span!("stopped"));
    tokio::pin!(stopped);
    // poll the future once so that the waker is registered.
    tokio::select! {
        biased;
        _x = &mut stopped => {},
        _x = std::future::ready(()) => {}
    }
    // drop the send stream
    drop(send_stream);
    // make sure the stopped future still resolves
    let res = stopped.await;
    assert_eq!(res, Ok(Ok(None)));
}

#[tokio::test]
async fn stream_drop_removes_blocked_reader() {
    let _guard = subscribe();

    for drop_stream in [false, true] {
        let endpoint_factory = EndpointFactory::new();
        let server = endpoint_factory.endpoint();
        let server_address = server.local_addr().unwrap();
        let client = endpoint_factory.endpoint();

        let server_task = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let mut stream = conn.accept_uni().await.unwrap();

            // read "hello"
            let mut buf = [0u8; 5];
            stream.read_exact(&mut buf).await.unwrap();

            let (waker, wake_counter) = new_count_waker();
            let mut cx = Context::from_waker(&waker);
            // do a blocking read which will add the stream in conn.blocked_readers
            {
                let mut buf = [0u8; 64];
                let read_fut = stream.read(&mut buf);
                tokio::pin!(read_fut);
                assert!(matches!(read_fut.as_mut().poll(&mut cx), Poll::Pending));
            }

            if !drop_stream {
                assert_eq!(wake_counter.wakes(), 0);
                // We have a blocked reader, closing the connection should wake it. We use this as
                // a proxy to assert that the stream is in conn.blocked_readers.
                conn.close(0u32.into(), b"done");
                assert_eq!(wake_counter.wakes(), 1);
            } else {
                // dropping the stream should remove it from conn.blocked_readers, so we don't
                // expect any wakeups
                drop(stream);
                assert_eq!(wake_counter.wakes(), 0, "no wakeups should have occurred");
                conn.close(0u32.into(), b"done");
                assert_eq!(wake_counter.wakes(), 0, "no wakeups should have occurred");
            }
        });

        let conn = client
            .connect(server_address, "localhost")
            .unwrap()
            .await
            .unwrap();
        let mut stream = conn.open_uni().await.unwrap();
        // need to send some data to actually start the stream
        stream.write_all(b"hello").await.unwrap();

        server_task.await.unwrap();
    }
}

/// Test that dropping a `RecvStream` after cancelling a read and then
/// explicitly `stop`ing it doesn't panic.
#[tokio::test]
async fn recv_stream_cancel_stop_drop() {
    let _guard = subscribe();
    let factory = EndpointFactory::new();
    let server = {
        let _guard = error_span!("server").entered();
        factory.endpoint()
    };
    let server_addr = server.local_addr().unwrap();

    let client = {
        let _guard = error_span!("client").entered();
        factory.endpoint()
    };
    let recv_dropped = tokio::sync::SetOnce::new();
    join!(
        async {
            let conn = server.accept().await.unwrap().await.unwrap();
            let mut recv = conn.accept_uni().await.unwrap();
            // Create a future to read from the stream, poll it once, then immediately drop it
            {
                let fut = pin!(recv.read_to_end(usize::MAX));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(fut.poll(&mut cx).is_pending());
            }
            recv_dropped.set(()).unwrap();
            recv.stop(0u32.into()).unwrap();
        },
        async {
            let conn = client
                .connect(server_addr, "localhost")
                .unwrap()
                .await
                .unwrap();
            let mut send = conn.open_uni().await.unwrap();
            _ = send.write_all(b"hello").await;
            // Don't drop (finish) the send stream until the read has been
            // cancelled by the server, ensuring that read_to_end can't complete
            // immediately.
            recv_dropped.wait().await;
        },
    );
}

#[tokio::test]
async fn connection_handles_drop_after_driver_panic() {
    for unwinding in [false, true] {
        let factory = EndpointFactory::new();
        let server = factory.endpoint();
        let panic_signal = Arc::new(Mutex::new(None));
        let client = Endpoint::new_with_abstract_socket(
            factory.endpoint_config.clone(),
            None,
            Box::new(PanickingSendSocket {
                inner: localhost_socket(),
                panic_signal: panic_signal.clone(),
            }),
            Arc::new(TokioRuntime),
        )
        .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(factory.cert.cert.der().clone()).unwrap();
        client.set_default_client_config(
            ClientConfig::with_root_certificates(Arc::new(roots)).unwrap(),
        );

        let (connection, peer) = join!(
            client
                .connect(server.local_addr().unwrap(), "localhost")
                .unwrap(),
            async { server.accept().await.unwrap().await.unwrap() },
        );
        let connection = connection.unwrap();
        let (send, recv) = connection.open_bi().await.unwrap();
        let mut stopped = Box::pin(send.stopped());
        assert!(
            stopped
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        let (finished_send, mut stopped_recv) = connection.open_bi().await.unwrap();
        stopped_recv.stop(0u32.into()).unwrap();
        drop(finished_send);

        let (signal, panicked) = tokio::sync::oneshot::channel();
        *panic_signal.lock().unwrap() = Some(signal);
        connection
            .send_datagram(Bytes::from_static(b"panic"))
            .unwrap();
        // This test uses a current-thread runtime, so the driver finishes unwinding before
        // the task waiting for its signal can resume.
        timeout(Duration::from_secs(5), panicked)
            .await
            .unwrap()
            .unwrap();

        drop_after_poison((stopped, send, recv, stopped_recv, connection), unwinding);
        drop(peer);
    }
}

#[tokio::test]
async fn incoming_drop_after_endpoint_panic() {
    for unwinding in [false, true] {
        let factory = EndpointFactory::new();
        let client = factory.endpoint();
        let server = factory.endpoint();
        let connecting = client
            .connect(server.local_addr().unwrap(), "localhost")
            .unwrap();
        let incoming = timeout(Duration::from_secs(5), server.accept())
            .await
            .unwrap()
            .unwrap();

        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = server.inner.state.lock().unwrap();
                panic!("endpoint state panic");
            }))
            .is_err()
        );
        assert!(server.inner.state.is_poisoned());
        drop_after_poison(incoming, unwinding);
        drop(connecting);
    }
}

fn drop_after_poison(value: impl Sized, unwinding: bool) {
    let result = catch_unwind(AssertUnwindSafe(move || {
        let _value = value;
        if unwinding {
            panic!("application panic");
        }
    }));
    if unwinding {
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"application panic")
        );
    } else {
        assert!(result.is_ok(), "dropping poisoned handles panicked");
    }
}

#[derive(Debug)]
struct PanickingSendSocket {
    inner: Box<dyn AsyncUdpSocket>,
    panic_signal: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

impl AsyncUdpSocket for PanickingSendSocket {
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        Box::pin(PanickingSender {
            inner: self.inner.create_sender(),
            panic_signal: self.panic_signal.clone(),
        })
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_recv(cx, bufs, meta)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

#[derive(Debug)]
struct PanickingSender {
    inner: Pin<Box<dyn UdpSender>>,
    panic_signal: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
}

impl UdpSender for PanickingSender {
    fn poll_send(
        mut self: Pin<&mut Self>,
        transmit: &udp::Transmit<'_>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let signal = self.panic_signal.lock().unwrap().take();
        if let Some(signal) = signal {
            signal.send(()).unwrap();
            panic!("connection send panic");
        }
        self.inner.as_mut().poll_send(transmit, cx)
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }
}

#[tokio::test(start_paused = true)]
async fn dropped_endpoint_cleans_up() {
    let _guard = subscribe();

    let mut endpoint_factory = EndpointFactory::new();
    let cid_generator = Arc::new(|| -> Box<dyn proto::ConnectionIdGenerator> {
        Box::<proto::HashedConnectionIdGenerator>::default()
    });
    endpoint_factory
        .endpoint_config
        .cid_generator(cid_generator.clone());
    let endpoint = endpoint_factory.endpoint();
    drop(endpoint_factory);
    assert_eq!(Arc::strong_count(&cid_generator), 2);
    drop(endpoint);
    // Let the driver task run; paused runtimes are guaranteed to drain pending work on sleep.
    sleep(Duration::from_millis(1)).await;
    assert_eq!(Arc::strong_count(&cid_generator), 1);
}

#[tokio::test]
async fn dropped_connection_cleans_up() {
    let _guard = subscribe();
    let endpoint = endpoint();
    join!(
        async {
            endpoint
                .connect(endpoint.local_addr().unwrap(), "localhost")
                .unwrap()
                .await
                .unwrap()
        },
        async { endpoint.accept().await.unwrap().await.unwrap() }
    );
    endpoint.wait_idle().await;
}

#[derive(Default)]
struct WakeCounter {
    wakes: AtomicUsize,
}

impl WakeCounter {
    fn wakes(&self) -> usize {
        self.wakes.load(Ordering::SeqCst)
    }
}

fn new_count_waker() -> (Waker, Arc<WakeCounter>) {
    // instance of WakeCounter
    let counter = Arc::new(WakeCounter::default());

    // convert
    let waker = unsafe { Waker::from_raw(raw_waker(counter.clone())) };
    (waker, counter)
}

fn raw_waker(counter: Arc<WakeCounter>) -> RawWaker {
    // Store an Arc<WakeCounter> behind the raw pointer.
    let ptr = Arc::into_raw(counter) as *const ();
    RawWaker::new(ptr, &VTABLE)
}

static VTABLE: RawWakerVTable =
    RawWakerVTable::new(clone_waker, wake_waker, wake_by_ref_waker, drop_waker);

unsafe fn clone_waker(data: *const ()) -> RawWaker {
    // SAFETY: pointer always comes from `Arc::into_raw()` (see `raw_waker()`)
    let arc = unsafe { Arc::<WakeCounter>::from_raw(data as *const WakeCounter) };
    let cloned = arc.clone();
    std::mem::forget(arc);
    raw_waker(cloned)
}

unsafe fn wake_waker(data: *const ()) {
    // SAFETY: pointer always comes from `Arc::into_raw()` (see `raw_waker()`)
    let arc = unsafe { Arc::<WakeCounter>::from_raw(data as *const WakeCounter) };
    arc.wakes.fetch_add(1, Ordering::SeqCst);
    // arc drops here
}

unsafe fn wake_by_ref_waker(data: *const ()) {
    // SAFETY: pointer always comes from `Arc::into_raw()` (see `raw_waker()`)
    let arc = unsafe { Arc::<WakeCounter>::from_raw(data as *const WakeCounter) };
    arc.wakes.fetch_add(1, Ordering::SeqCst);
    std::mem::forget(arc);
}

unsafe fn drop_waker(data: *const ()) {
    // SAFETY: pointer always comes from `Arc::into_raw()` (see `raw_waker()`)
    drop(unsafe { Arc::<WakeCounter>::from_raw(data as *const WakeCounter) });
}

#[cfg(feature = "rustls-aws-lc-rs-fips")]
fn default_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::CryptoProvider {
        kx_groups: vec![rustls_aws_lc_rs::kx_group::SECP256R1].into(),
        ..rustls_aws_lc_rs::DEFAULT_FIPS_PROVIDER
    }
}

#[cfg(all(feature = "rustls-aws-lc-rs", not(feature = "rustls-aws-lc-rs-fips")))]
fn default_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::CryptoProvider {
        kx_groups: vec![rustls_aws_lc_rs::kx_group::X25519].into(),
        ..rustls_aws_lc_rs::DEFAULT_PROVIDER
    }
}
