#![cfg(feature = "rustls-aws-lc-rs")]

use std::{
    error::Error,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use rustls::{
    crypto::{CryptoProvider, Identity, kx::NamedGroup},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer},
};
use tracing::info;

use quinn::{
    Endpoint,
    crypto::rustls::{HandshakeData, QuicClientConfig, QuicServerConfig},
};

#[tokio::test]
async fn post_quantum_key_worst_case_header() {
    check_post_quantum_key_exchange(1274).await;
}

#[tokio::test]
async fn post_quantum_key_exchange_large_mtu() {
    check_post_quantum_key_exchange(1433).await;
}

async fn check_post_quantum_key_exchange(min_mtu: u16) {
    let _ = tracing_subscriber::FmtSubscriber::builder()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();

    let server_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));

    let provider = Arc::new(rustls_aws_lc_rs::DEFAULT_PROVIDER);
    let (endpoint, server_cert) =
        make_server_endpoint(server_addr, min_mtu, provider.clone()).unwrap();
    let server_addr = endpoint.local_addr().unwrap();
    // accept a single connection
    let jh = tokio::spawn(async move {
        let incoming_conn = endpoint.accept().await.unwrap();
        let conn = incoming_conn.await.unwrap();
        info!(
            "[server] connection accepted: addr={}",
            conn.remote_address()
        );
        assert_eq!(
            conn.handshake_data()
                .unwrap()
                .downcast::<HandshakeData>()
                .unwrap()
                .key_exchange_group,
            NamedGroup::X25519MLKEM768
        )
    });

    let endpoint = make_client_endpoint(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        server_cert,
        provider,
    )
    .unwrap();
    // connect to server
    let connection = endpoint
        .connect(server_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    info!("[client] connected: addr={}", connection.remote_address());

    // Waiting for a stream will complete with an error when the server closes the connection
    let _ = connection.accept_uni().await;

    // Make sure the server has a chance to clean up
    endpoint.wait_idle().await;
    jh.await.unwrap();
}

#[tokio::test]
async fn staged_post_quantum_handshake_data_after_hello_retry_request() {
    // The client initially shares X25519, while the server only supports X25519MLKEM768, forcing
    // a HelloRetryRequest before the negotiated group becomes available as handshake data.
    let server_provider = Arc::new(CryptoProvider {
        kx_groups: vec![rustls_aws_lc_rs::kx_group::X25519MLKEM768].into(),
        ..rustls_aws_lc_rs::DEFAULT_PROVIDER
    });
    let (server, server_cert) = make_server_endpoint(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        1433,
        server_provider,
    )
    .unwrap();
    let server_addr = server.local_addr().unwrap();

    let client_provider = Arc::new(CryptoProvider {
        kx_groups: vec![
            rustls_aws_lc_rs::kx_group::X25519,
            rustls_aws_lc_rs::kx_group::X25519MLKEM768,
        ]
        .into(),
        ..rustls_aws_lc_rs::DEFAULT_PROVIDER
    });
    let client = make_client_endpoint(
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        server_cert,
        client_provider,
    )
    .unwrap();

    let server_task = async {
        let mut connecting = server
            .accept()
            .await
            .unwrap()
            .acceptor()
            .unwrap()
            .await
            .unwrap()
            .accept()
            .unwrap();
        let handshake_data =
            tokio::time::timeout(Duration::from_secs(5), connecting.handshake_data())
                .await
                .expect("timed out waiting for handshake data")
                .unwrap()
                .downcast::<HandshakeData>()
                .unwrap();
        assert_eq!(
            handshake_data.key_exchange_group,
            NamedGroup::X25519MLKEM768
        );
        connecting.await.unwrap()
    };
    let client_task = client.connect(server_addr, "localhost").unwrap();
    let (server_connection, client_connection) = tokio::join!(server_task, client_task);
    let client_connection = client_connection.unwrap();

    client_connection.close(0u32.into(), b"done");
    server_connection.closed().await;
    server.wait_idle().await;
    client.wait_idle().await;
}

fn make_client_endpoint(
    bind_addr: SocketAddr,
    server_cert: CertificateDer<'static>,
    provider: Arc<CryptoProvider>,
) -> Result<Endpoint, Box<dyn Error + Send + Sync + 'static>> {
    let mut certs = rustls::RootCertStore::empty();
    certs.add(server_cert)?;
    let rustls_config = rustls::ClientConfig::builder(provider)
        .with_root_certificates(certs)
        .with_no_client_auth()
        .unwrap();

    let client_cfg =
        quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(rustls_config).unwrap()));
    let endpoint = Endpoint::client(bind_addr)?;
    endpoint.set_default_client_config(client_cfg);
    Ok(endpoint)
}

fn make_server_endpoint(
    bind_addr: SocketAddr,
    min_mtu: u16,
    provider: Arc<CryptoProvider>,
) -> Result<(Endpoint, CertificateDer<'static>), Box<dyn Error + Send + Sync + 'static>> {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    let cert = CertificateDer::from(cert.cert);
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(
            rustls::ServerConfig::builder(provider)
                .with_no_client_auth()
                .with_single_cert(
                    Arc::new(Identity::from_cert_chain(vec![cert.clone()]).unwrap()),
                    key.into(),
                )
                .unwrap(),
        )
        .unwrap(),
    ));

    let transport_config = Arc::get_mut(&mut server_config.transport).unwrap();
    transport_config.max_concurrent_uni_streams(0_u8.into());
    transport_config.min_mtu(min_mtu);

    let endpoint = Endpoint::server(server_config, bind_addr)?;
    Ok((endpoint, cert))
}
