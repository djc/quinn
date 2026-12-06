use rustls::{
    RootCertStore,
    client::ClientSessionMemoryCache,
    pki_types::PrivatePkcs8KeyDer,
    quic::{ClientConnection, ServerConnection},
    server::ServerSessionMemoryCache,
};

use super::*;

const SERVER_NAME: &str = "localhost";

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

fn client(config: Arc<rustls::ClientConfig>, version: Version) -> ClientConnection {
    ClientConnection::new(
        config,
        version,
        ServerName::try_from(SERVER_NAME).unwrap(),
        Vec::new(),
    )
    .unwrap()
}

fn server(config: Arc<rustls::ServerConfig>, version: Version) -> ServerConnection {
    ServerConnection::new(config, version, Vec::new()).unwrap()
}

fn finish(
    client: ClientConnection,
    server: ServerConnection,
) -> (ClientConnection, ServerConnection) {
    let mut client = Connection::Client(client);
    let mut server = Connection::Server(server);
    loop {
        let mut outgoing = Vec::new();
        client.write_hs(&mut outgoing);
        let client_progress = !outgoing.is_empty();
        if client_progress {
            server.read_hs(&outgoing).unwrap();
            outgoing.clear();
        }
        server.write_hs(&mut outgoing);
        if outgoing.is_empty() && !client_progress {
            break;
        }
        if !outgoing.is_empty() {
            client.read_hs(&outgoing).unwrap();
        }
    }
    assert!(!client.is_handshaking() && !server.is_handshaking());

    let Connection::Client(client) = client else {
        unreachable!();
    };
    let Connection::Server(server) = server else {
        unreachable!();
    };
    (client, server)
}

fn handshake(
    client_config: &QuicClientConfig,
    server_config: &QuicServerConfig,
    version: Version,
    expected: HandshakeKind,
    early_data: bool,
    tickets: u32,
) {
    let client = client(client_config.config_for_version(version), version);
    assert_eq!(client.zero_rtt_keys().is_some(), early_data);
    let (client, server) = finish(
        client,
        server(server_config.config_for_version(version), version),
    );
    assert_eq!(client.handshake_kind(), Some(expected));
    assert_eq!(server.handshake_kind(), Some(expected));
    assert_eq!(client.is_early_data_accepted(), early_data);
    assert_eq!(client.tls13_tickets_received(), tickets);
}

fn versioned_resumption(stateless: bool) {
    let (client_config, server_config) = configs(stateless);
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
        Version::V1,
        HandshakeKind::Full,
        false,
        1,
    );

    // Both v2 attempts share the same source configs as v1. A v1 ticket is
    // already cached, and only the v1 attempt can consume it.
    std::thread::scope(|scope| {
        let run_v2 = || {
            handshake(
                &client_config,
                &server_config,
                Version::V2,
                HandshakeKind::Full,
                false,
                0,
            );
        };
        scope.spawn(run_v2);
        scope.spawn(run_v2);
    });
    handshake(
        &client_config,
        &server_config,
        Version::V1,
        HandshakeKind::Resumed,
        !stateless,
        1,
    );

    // A stock TLS client using the original config can present that v1 ticket
    // in a v2 ClientHello. First submit to the isolated adapter config.
    let mut raw_client = client(client_config.inner.clone(), Version::V2);
    assert_eq!(raw_client.zero_rtt_keys().is_some(), !stateless);
    let mut hello = Vec::new();
    raw_client.write_hs(&mut hello);
    let mut safe_server = server(server_config.config_for_version(Version::V2), Version::V2);
    safe_server.read_hs(&hello).unwrap();
    assert_eq!(safe_server.handshake_kind(), Some(HandshakeKind::Full));
    assert!(safe_server.zero_rtt_keys().is_none());
    let (raw_client, safe_server) = finish(raw_client, safe_server);
    assert_eq!(raw_client.handshake_kind(), Some(HandshakeKind::Full));
    assert_eq!(safe_server.handshake_kind(), Some(HandshakeKind::Full));
    assert!(!raw_client.is_early_data_accepted());
    assert_eq!(raw_client.tls13_tickets_received(), 0);

    // The identical ClientHello resumes without the adapter's policy. This
    // proves that its ticket and binder were valid and the v2 adapter did not
    // consume the corresponding server state.
    let mut raw_server = server(server_config.inner.clone(), Version::V2);
    raw_server.read_hs(&hello).unwrap();
    assert_eq!(raw_server.handshake_kind(), Some(HandshakeKind::Resumed));
}

#[test]
fn quic_versioned_resumption_stateful() {
    versioned_resumption(false);
}

#[test]
fn quic_versioned_resumption_stateless() {
    versioned_resumption(true);
}
