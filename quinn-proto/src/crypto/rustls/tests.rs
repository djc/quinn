use rustls::{
    RootCertStore,
    client::ClientSessionMemoryCache,
    pki_types::PrivatePkcs8KeyDer,
    quic::{ClientConnection, ServerConnection},
    server::ServerSessionMemoryCache,
};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::*;
use crate::QUIC_VERSION_2;

#[test]
fn quic_versioned_resumption_stateful() {
    versioned_resumption(false);
}

#[test]
fn quic_versioned_resumption_stateless() {
    versioned_resumption(true);
}

fn versioned_resumption(stateless: bool) {
    let (client_config, server_config) = configs(stateless);
    let server_config = Arc::new(server_config);
    assert!(Arc::ptr_eq(
        &client_config.inner,
        &client_config.config_for_version(Version::V1)
    ));
    assert!(Arc::ptr_eq(
        &server_config.inner,
        &server_config.config_for_version(Version::V1)
    ));

    handshake(
        &client_config,
        &server_config,
        1,
        HandshakeKind::Full,
        false,
        1,
    );

    // Both v2 attempts share the same source configs as v1. A v1 ticket is
    // already cached, and only the v1 attempt can consume it.
    let run_v2 = || {
        handshake(
            &client_config,
            &server_config,
            QUIC_VERSION_2,
            HandshakeKind::Full,
            false,
            0,
        );
    };
    #[cfg(not(target_family = "wasm"))]
    std::thread::scope(|scope| {
        scope.spawn(run_v2);
        scope.spawn(run_v2);
    });
    #[cfg(target_family = "wasm")]
    for _ in 0..2 {
        run_v2();
    }
    handshake(
        &client_config,
        &server_config,
        1,
        HandshakeKind::Resumed,
        !stateless,
        1,
    );

    // A stock TLS client using the original config can present that v1 ticket in a v2
    // ClientHello. First submit to Quinn's server adapter.
    let mut raw_client = client(client_config.inner.clone(), Version::V2);
    assert_eq!(raw_client.zero_rtt_keys().is_some(), !stateless);
    let mut hello = Vec::new();
    raw_client.write_hs(&mut hello);
    let mut quinn_server = crypto::ServerConfig::start_session(
        server_config.clone(),
        QUIC_VERSION_2,
        &TransportParameters::default(),
    );
    quinn_server.read_handshake(&hello).unwrap();
    assert!(quinn_server.early_crypto().is_none());
    finish(&mut raw_client, quinn_server.as_mut());
    assert_eq!(raw_client.handshake_kind(), Some(HandshakeKind::Full));
    assert!(!raw_client.is_early_data_accepted());
    assert_eq!(raw_client.tls13_tickets_received(), 0);

    // The identical ClientHello resumes without the adapter's policy. This
    // proves that its ticket and binder were valid and the v2 adapter did not
    // consume the corresponding server state.
    let mut raw_server =
        ServerConnection::new(server_config.inner.clone(), Version::V2, Vec::new()).unwrap();
    raw_server.read_hs(&hello).unwrap();
    assert_eq!(raw_server.handshake_kind(), Some(HandshakeKind::Resumed));
}

fn handshake(
    client_config: &QuicClientConfig,
    server_config: &Arc<QuicServerConfig>,
    version: u32,
    expected: HandshakeKind,
    early_data: bool,
    tickets: u32,
) {
    let tls_version = interpret_version(version).unwrap();
    let mut client = client(client_config.config_for_version(tls_version), tls_version);
    assert_eq!(client.zero_rtt_keys().is_some(), early_data);
    let mut server = crypto::ServerConfig::start_session(
        server_config.clone(),
        version,
        &TransportParameters::default(),
    );
    finish(&mut client, server.as_mut());
    assert_eq!(client.handshake_kind(), Some(expected));
    assert_eq!(client.is_early_data_accepted(), early_data);
    assert_eq!(client.tls13_tickets_received(), tickets);
}

fn finish(client: &mut ClientConnection, server: &mut dyn crypto::Session) {
    loop {
        let mut outgoing = Vec::new();
        client.write_hs(&mut outgoing);
        let client_progress = !outgoing.is_empty();
        if client_progress {
            server.read_handshake(&outgoing).unwrap();
            outgoing.clear();
        }
        server.write_handshake(&mut outgoing);
        if outgoing.is_empty() && !client_progress {
            break;
        }
        if !outgoing.is_empty() {
            client.read_hs(&outgoing).unwrap();
        }
    }
    assert!(!client.is_handshaking() && !server.is_handshaking());
}

fn client(config: Arc<rustls::ClientConfig>, version: Version) -> ClientConnection {
    ClientConnection::new(
        config,
        version,
        ServerName::try_from(SERVER_NAME).unwrap(),
        Vec::new(),
    )
    .unwrap()
}

fn configs(stateless: bool) -> (QuicClientConfig, QuicServerConfig) {
    let cert = rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();

    let mut client = rustls::ClientConfig::builder_with_provider(configured_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.resumption = Resumption::store(Arc::new(ClientSessionMemoryCache::new(8)));
    client.enable_early_data = true;

    let mut server = QuicServerConfig::inner(
        vec![cert.cert.der().clone()],
        PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
    )
    .unwrap();
    server.session_storage = ServerSessionMemoryCache::new(16);
    server.send_tls13_tickets = 1;
    if stateless {
        #[cfg(feature = "rustls-ring")]
        let ticketer = rustls::crypto::ring::Ticketer::new().unwrap();
        #[cfg(not(feature = "rustls-ring"))]
        let ticketer = rustls::crypto::aws_lc_rs::Ticketer::new().unwrap();
        server.ticketer = ticketer;
    }

    (
        QuicClientConfig::try_from(client).unwrap(),
        QuicServerConfig::try_from(server).unwrap(),
    )
}

const SERVER_NAME: &str = "localhost";
