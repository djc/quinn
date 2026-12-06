//! Tests specifically for tokens

use std::io::Cursor;

use super::*;
use crate::TokenMemoryCache;
use crate::packet::{FixedLengthConnectionIdParser, ProtectedHeader};

#[test]
fn oversized_cached_initial_token() {
    let _guard = subscribe();
    for (token_len, mtu, fits) in [
        (0, 1200, true),
        (1080, 1200, true),
        // The 40-byte header overhead and 16-byte tag leave exactly 25 bytes
        // for frames with a 1119-byte token, enough for CONNECTION_CLOSE.
        (1118, 1200, true),
        (1119, 1200, true),
        (1120, 1200, false),
        (1140, 1200, false),
        (1200, 1200, false),
        (1200, 1500, true),
    ] {
        let mut config = client_config();
        Arc::get_mut(&mut config.transport)
            .unwrap()
            .initial_mtu(mtu);
        config
            .token_store
            .insert("localhost", vec![0; token_len].into());
        let mut endpoint = Endpoint::new(Arc::new(EndpointConfig::default()), None, true);
        let now = Instant::now();
        let (_, mut conn) = endpoint
            .connect(now, config, "[::1]:4433".parse().unwrap(), "localhost")
            .unwrap();
        let mut buf = Vec::new();
        assert_eq!(
            conn.poll_transmit(now, 1, &mut buf).is_some(),
            fits,
            "token {token_len}, MTU {mtu}"
        );
        if fits {
            assert!(buf.len() <= mtu as usize);
            assert!(conn.stats().frame_tx.crypto > 0);
        } else {
            assert_matches!(
                conn.poll(),
                Some(Event::ConnectionLost { reason: ConnectionError::TransportError(err) })
                if err.code == TransportErrorCode::PROTOCOL_VIOLATION
            );
            assert!(conn.poll_transmit(now, 1, &mut buf).is_none());
            assert!(buf.is_empty());
        }
    }
}

#[test]
fn oversized_retry_token() {
    let _guard = subscribe();
    for (token_len, fits) in [
        (64, true),
        (1118, true),
        (1119, true),
        (1120, false),
        (1140, false),
        (1200, false),
    ] {
        let address = "[::1]:4433".parse().unwrap();
        let mut endpoint = Endpoint::new(Arc::new(EndpointConfig::default()), None, true);
        let now = Instant::now();
        let (_, mut conn) = endpoint
            .connect(now, client_config(), address, "localhost")
            .unwrap();
        let mut buf = Vec::new();
        let _ = conn.poll_transmit(now, 1, &mut buf).unwrap();
        let ProtectedHeader::Initial(initial) = ProtectedHeader::decode(
            &mut Cursor::new(&buf),
            &FixedLengthConnectionIdParser::new(0),
            DEFAULT_SUPPORTED_VERSIONS,
            false,
        )
        .unwrap() else {
            panic!("expected an Initial packet")
        };
        let header = Header::Retry {
            src_cid: ConnectionId::new(&[1; 20]),
            dst_cid: initial.src_cid,
            version: initial.version,
        };
        let mut retry = Vec::new();
        header.encode(&mut retry);
        retry.resize(retry.len() + token_len, 0);
        let tag = server_config()
            .crypto
            .retry_tag(initial.version, initial.dst_cid, &retry);
        retry.extend_from_slice(&tag);
        let Some(DatagramEvent::ConnectionEvent(_, event)) = endpoint.handle(
            now,
            address,
            None,
            None,
            BytesMut::from(&retry[..]),
            &mut buf,
        ) else {
            panic!("Retry must be routed to the client connection")
        };
        conn.handle_event(event);
        let now = now + Duration::from_secs(1);
        let crypto_before = conn.stats().frame_tx.crypto;
        buf.clear();
        assert_eq!(conn.poll_transmit(now, 1, &mut buf).is_some(), fits);
        if fits {
            assert!(conn.stats().frame_tx.crypto > crypto_before);
            assert!(buf.len() <= 1200);
        } else {
            assert_matches!(
                conn.poll(),
                Some(Event::ConnectionLost { reason: ConnectionError::TransportError(err) })
                if err.code == TransportErrorCode::PROTOCOL_VIOLATION
            );
            assert!(conn.poll_transmit(now, 1, &mut buf).is_none());
            assert!(buf.is_empty());
        }
    }
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

#[test]
fn stateless_retry() {
    let _guard = subscribe();
    let mut pair = Pair::default();
    pair.server.handle_incoming = Box::new(validate_incoming);
    let (client_ch, _server_ch) = pair.connect();
    pair.client
        .connections
        .get_mut(&client_ch)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn explicit_quic_v2_version_information() {
    let _guard = subscribe();
    for retry in [false, true] {
        let mut endpoint_config = EndpointConfig::default();
        endpoint_config.supported_versions(vec![1, QUIC_VERSION_2]);
        let mut client_config = client_config();
        client_config.version(QUIC_VERSION_2);
        let mut pair = Pair::new(Arc::new(endpoint_config), server_config());
        if retry {
            pair.server.handle_incoming = Box::new(validate_incoming);
        }
        let (client, server) = pair.connect_with(client_config);
        let client_info = pair
            .server_conn_mut(server)
            .crypto_session()
            .transport_parameters()
            .unwrap()
            .unwrap()
            .version_information
            .unwrap();
        let server_info = pair
            .client_conn_mut(client)
            .crypto_session()
            .transport_parameters()
            .unwrap()
            .unwrap()
            .version_information
            .unwrap();
        assert_eq!(client_info.chosen, QUIC_VERSION_2);
        assert_eq!(client_info.available, [QUIC_VERSION_2]);
        assert_eq!(server_info.chosen, QUIC_VERSION_2);
        assert_eq!(server_info.available, [1, QUIC_VERSION_2]);

        let stream = pair.client_streams(client).open(Dir::Bi).unwrap();
        pair.client_send(client, stream).write(b"request").unwrap();
        pair.client_send(client, stream).finish().unwrap();
        pair.drive();
        assert_eq!(pair.server_streams(server).accept(Dir::Bi), Some(stream));
        {
            let mut recv = pair.server_recv(server, stream);
            let mut chunks = recv.read(true).unwrap();
            assert_eq!(
                chunks.next(usize::MAX).unwrap().unwrap().bytes,
                b"request"[..]
            );
        }
        pair.server_send(server, stream).write(b"response").unwrap();
        pair.server_send(server, stream).finish().unwrap();
        pair.drive();
        let mut recv = pair.client_recv(client, stream);
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(usize::MAX).unwrap().unwrap().bytes,
            b"response"[..]
        );
    }
}

#[test]
fn retry_token_expired() {
    let _guard = subscribe();

    let fake_time = Arc::new(FakeTimeSource::new());
    let retry_token_lifetime = Duration::from_secs(1);

    let mut pair = Pair::default();
    pair.server.handle_incoming = Box::new(validate_incoming);

    let mut config = server_config();
    config
        .time_source(Arc::clone(&fake_time) as _)
        .retry_token_lifetime(retry_token_lifetime);
    pair.server.set_server_config(Some(Arc::new(config)));

    let client_ch = pair.begin_connect(client_config());
    pair.drive_client();
    pair.drive_server();
    pair.drive_client();

    // to expire retry token
    fake_time.advance(retry_token_lifetime + Duration::from_millis(1));

    pair.drive();
    assert_matches!(
        pair.client_conn_mut(client_ch).poll(),
        Some(Event::ConnectionLost { reason: ConnectionError::ConnectionClosed(err) })
        if err.error_code == TransportErrorCode::INVALID_TOKEN
    );

    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn use_token() {
    let _guard = subscribe();
    let mut pair = Pair::default();
    let client_config = client_config();
    let (client_ch, _server_ch) = pair.connect_with(client_config.clone());
    pair.client
        .connections
        .get_mut(&client_ch)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);

    pair.server.handle_incoming = Box::new(|incoming| {
        assert!(incoming.remote_address_validated());
        assert!(incoming.may_retry());
        IncomingConnectionBehavior::Accept
    });
    let (client_ch_2, _server_ch_2) = pair.connect_with(client_config);
    pair.client
        .connections
        .get_mut(&client_ch_2)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn retry_then_use_token() {
    let _guard = subscribe();
    let mut pair = Pair::default();
    let client_config = client_config();
    pair.server.handle_incoming = Box::new(validate_incoming);
    let (client_ch, _server_ch) = pair.connect_with(client_config.clone());
    pair.client
        .connections
        .get_mut(&client_ch)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);

    pair.server.handle_incoming = Box::new(|incoming| {
        assert!(incoming.remote_address_validated());
        assert!(incoming.may_retry());
        IncomingConnectionBehavior::Accept
    });
    let (client_ch_2, _server_ch_2) = pair.connect_with(client_config);
    pair.client
        .connections
        .get_mut(&client_ch_2)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn quic_versioned_token_same_version_and_cross_version_cache_miss() {
    let _guard = subscribe();
    for (first, second) in [(1, QUIC_VERSION_2), (QUIC_VERSION_2, 1)] {
        let mut pair = versioned_token_pair();
        let mut config = client_config();
        config.version(first);
        assert_incoming_token_validation(&mut pair, false);
        connect_for_token(&mut pair, config.clone());

        config.version(second);
        connect_for_token(&mut pair, config.clone());

        // The second connection must leave the sole cached token of the first version available.
        config.version(first);
        assert_incoming_token_validation(&mut pair, true);
        pair.connect_with(config);
    }
}

#[test]
fn quic_versioned_token_server_rejects_mismatched_version() {
    let _guard = subscribe();
    for (issued_version, other_version) in [(1, QUIC_VERSION_2), (QUIC_VERSION_2, 1)] {
        let mut pair = versioned_token_pair();
        let cache = Arc::new(TokenMemoryCache::default());
        let mut config = client_config();
        config.token_store(cache.clone());
        config.version(issued_version);
        connect_for_token(&mut pair, config.clone());

        // Supply a token in the wrong version's cache entry to exercise server validation.
        let token = cache.take_for_version("localhost", issued_version).unwrap();
        cache.insert_for_version("localhost", other_version, token.clone());
        config.version(other_version);
        assert_incoming_token_validation(&mut pair, false);
        connect_for_token(&mut pair, config.clone());

        // An address validation attempt under a different version must not consume the token.
        cache.insert_for_version("localhost", issued_version, token);
        config.version(issued_version);
        assert_incoming_token_validation(&mut pair, true);
        pair.connect_with(config);
    }
}

#[test]
fn quic_versioned_token_legacy_store() {
    #[derive(Default)]
    struct LegacyStore(TokenMemoryCache);

    impl TokenStore for LegacyStore {
        fn insert(&self, server_name: &str, token: Bytes) {
            self.0.insert(server_name, token);
        }

        fn take(&self, server_name: &str) -> Option<Bytes> {
            self.0.take(server_name)
        }
    }

    let _guard = subscribe();
    let mut pair = versioned_token_pair();
    let mut config = client_config();
    config.token_store(Arc::new(LegacyStore::default()));
    assert_incoming_token_validation(&mut pair, false);
    connect_for_token(&mut pair, config.clone());

    config.version(QUIC_VERSION_2);
    connect_for_token(&mut pair, config.clone());
    connect_for_token(&mut pair, config.clone());

    config.version(1);
    assert_incoming_token_validation(&mut pair, true);
    pair.connect_with(config);
}

#[test]
fn quic_versioned_token_incompatible_vn() {
    let _guard = subscribe();
    for (original, negotiated) in [(1, QUIC_VERSION_2), (QUIC_VERSION_2, 1)] {
        let mut server_config = server_config();
        server_config.validation_token.sent(1);
        let mut pair = version_negotiation_pair(&[negotiated], server_config);
        assert_incoming_token_validation(&mut pair, false);

        let cache = Arc::new(TokenMemoryCache::default());
        let original_token = Bytes::from_static(b"original version");
        let cached_token = Bytes::from_static(b"negotiated version");
        cache.insert_for_version("localhost", original, original_token.clone());
        cache.insert_for_version("localhost", negotiated, cached_token.clone());
        let mut config = client_config();
        config.token_store(cache.clone());
        config.version(original);

        let client = pair.begin_connect(config.clone());
        pair.drive_client();
        assert_eq!(
            initial_token(&pair.server.inbound[0].2),
            (original, original_token.as_ref())
        );
        pair.drive_server();
        pair.server.assert_no_accept();
        pair.drive_client();
        assert_eq!(
            initial_token(&pair.server.inbound[0].2),
            (negotiated, &[][..])
        );

        pair.drive();
        let server = pair.server.assert_accept();
        pair.finish_connect(client, server);
        close_after_token(&mut pair, client);

        assert!(cache.take_for_version("localhost", original).is_none());
        assert_eq!(
            cache.take_for_version("localhost", negotiated),
            Some(cached_token)
        );
        config.version(negotiated);
        assert_incoming_token_validation(&mut pair, true);
        pair.connect_with(config);
    }
}

fn initial_token(datagram: &[u8]) -> (u32, &[u8]) {
    let ProtectedHeader::Initial(initial) = ProtectedHeader::decode(
        &mut Cursor::new(datagram),
        &FixedLengthConnectionIdParser::new(0),
        &[1, QUIC_VERSION_2],
        false,
    )
    .unwrap() else {
        panic!("expected an Initial packet");
    };
    (initial.version, &datagram[initial.token_pos])
}

#[test]
fn quic_versioned_token_parallel_connections() {
    let _guard = subscribe();
    let mut pair1 = versioned_token_pair();
    let mut pair2 = versioned_token_pair();
    let v1 = client_config();
    let mut v2 = v1.clone();
    v2.version(QUIC_VERSION_2);
    assert_incoming_token_validation(&mut pair1, false);
    assert_incoming_token_validation(&mut pair2, false);
    connect_for_token(&mut pair1, v1.clone());
    connect_for_token(&mut pair2, v2.clone());

    assert_incoming_token_validation(&mut pair1, true);
    assert_incoming_token_validation(&mut pair2, true);
    let client2 = pair2.begin_connect(v2);
    let client1 = pair1.begin_connect(v1);
    pair1.drive_client();
    pair2.drive_client();
    pair1.drive();
    pair2.drive();
    let server1 = pair1.server.assert_accept();
    let server2 = pair2.server.assert_accept();
    pair1.finish_connect(client1, server1);
    pair2.finish_connect(client2, server2);
}

fn versioned_token_pair() -> Pair {
    let mut endpoint_config = EndpointConfig::default();
    endpoint_config.supported_versions(vec![1, QUIC_VERSION_2]);
    let mut server_config = server_config();
    server_config.validation_token.sent(1);
    Pair::new(Arc::new(endpoint_config), server_config)
}

fn connect_for_token(pair: &mut Pair, config: ClientConfig) {
    let (client, _) = pair.connect_with(config);
    close_after_token(pair, client);
}

fn close_after_token(pair: &mut Pair, client: ConnectionHandle) {
    let now = pair.time;
    pair.client_conn_mut(client)
        .close(now, VarInt(0), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.server.known_connections(), 0);
}

fn assert_incoming_token_validation(pair: &mut Pair, validated: bool) {
    pair.server.handle_incoming = Box::new(move |incoming| {
        assert_eq!(incoming.remote_address_validated(), validated);
        assert!(incoming.may_retry());
        IncomingConnectionBehavior::Accept
    });
}

#[test]
fn quic_v2_handshake_recovers_from_initial_loss_and_reordering() {
    let _guard = subscribe();
    let mut endpoint_config = EndpointConfig::default();
    endpoint_config.supported_versions(vec![1, QUIC_VERSION_2]);
    let mut client_config = client_config();
    client_config.version(QUIC_VERSION_2);
    let mut pair = Pair::new(Arc::new(endpoint_config), server_config());

    let client = pair.begin_connect(client_config);
    pair.drive_client();
    let (_, _, first) = pair.server.inbound.pop_front().unwrap();
    let decode = |packet| {
        PartialDecode::new(
            packet,
            &FixedLengthConnectionIdParser::new(0),
            &[QUIC_VERSION_2],
            true,
        )
        .unwrap()
    };
    let (first, _) = decode(first);
    let first = first.initial_header().unwrap();

    // Drop the first datagram and allow PTO to retransmit the Initial.
    pair.time = pair.client.next_wakeup().unwrap();
    pair.drive_client();
    let (repeat, _) = decode(pair.server.inbound[0].2.clone());
    let repeat = repeat.initial_header().unwrap();
    assert_eq!(repeat.version, QUIC_VERSION_2);
    assert_eq!(repeat.dst_cid, first.dst_cid);
    assert_eq!(repeat.src_cid, first.src_cid);

    pair.drive_server();
    let (time, ecn, flight) = pair.client.inbound.pop_front().unwrap();
    let (initial, remaining) = decode(flight);
    assert_eq!(initial.version(), Some(QUIC_VERSION_2));
    assert!(initial.is_initial());
    let handshake = remaining.expect("server coalesces Initial and Handshake");
    let (decoded, _) = decode(handshake.clone());
    assert_eq!(decoded.space(), Some(packet::SpaceId::Handshake));

    // Put Handshake before Initial and let recovery repair the lost flight.
    pair.client.inbound.push_front((time, ecn, handshake));
    pair.client.drive_incoming(time, pair.server.addr);
    pair.client.drive_outgoing(time);
    assert!(pair.client_conn_mut(client).is_handshaking());
    pair.client
        .inbound
        .push_front((time, ecn, initial.data().into()));

    assert!(!pair.drive_bounded());
    let server = pair.server.assert_accept();
    pair.finish_connect(client, server);
    assert_eq!(
        pair.client_conn_mut(client)
            .crypto_session()
            .transport_parameters()
            .unwrap()
            .unwrap()
            .version_information
            .unwrap()
            .chosen,
        QUIC_VERSION_2,
    );
}

#[test]
fn use_token_then_retry() {
    let _guard = subscribe();
    let mut pair = Pair::default();
    let client_config = client_config();
    let (client_ch, _server_ch) = pair.connect_with(client_config.clone());
    pair.client
        .connections
        .get_mut(&client_ch)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);

    pair.server.handle_incoming = Box::new({
        let mut i = 0;
        move |incoming| {
            if i == 0 {
                assert!(incoming.remote_address_validated());
                assert!(incoming.may_retry());
                i += 1;
                IncomingConnectionBehavior::Retry
            } else if i == 1 {
                assert!(incoming.remote_address_validated());
                assert!(!incoming.may_retry());
                i += 1;
                IncomingConnectionBehavior::Accept
            } else {
                panic!("too many handle_incoming iterations")
            }
        }
    });
    let (client_ch_2, _server_ch_2) = pair.connect_with(client_config);
    pair.client
        .connections
        .get_mut(&client_ch_2)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn use_same_token_twice() {
    #[derive(Default)]
    struct EvilTokenStore(Mutex<Bytes>);

    impl TokenStore for EvilTokenStore {
        fn insert(&self, _server_name: &str, token: Bytes) {
            let mut lock = self.0.lock().unwrap();
            if lock.is_empty() {
                *lock = token;
            }
        }

        fn take(&self, _server_name: &str) -> Option<Bytes> {
            let lock = self.0.lock().unwrap();
            if lock.is_empty() {
                None
            } else {
                Some(lock.clone())
            }
        }
    }

    let _guard = subscribe();
    let mut pair = Pair::default();
    let mut client_config = client_config();
    client_config.token_store(Arc::new(EvilTokenStore::default()));
    let (client_ch, _server_ch) = pair.connect_with(client_config.clone());
    pair.client
        .connections
        .get_mut(&client_ch)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);

    pair.server.handle_incoming = Box::new(|incoming| {
        assert!(incoming.remote_address_validated());
        assert!(incoming.may_retry());
        IncomingConnectionBehavior::Accept
    });
    let (client_ch_2, _server_ch_2) = pair.connect_with(client_config.clone());
    pair.client
        .connections
        .get_mut(&client_ch_2)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);

    pair.server.handle_incoming = Box::new(|incoming| {
        assert!(!incoming.remote_address_validated());
        assert!(incoming.may_retry());
        IncomingConnectionBehavior::Accept
    });
    let (client_ch_3, _server_ch_3) = pair.connect_with(client_config);
    pair.client
        .connections
        .get_mut(&client_ch_3)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn use_token_expired() {
    let _guard = subscribe();
    let fake_time = Arc::new(FakeTimeSource::new());
    let lifetime = Duration::from_secs(10000);
    let mut server_config = server_config();
    server_config
        .time_source(Arc::clone(&fake_time) as _)
        .validation_token
        .lifetime(lifetime);
    let mut pair = Pair::new(Default::default(), server_config);
    let client_config = client_config();
    let (client_ch, _server_ch) = pair.connect_with(client_config.clone());
    pair.client
        .connections
        .get_mut(&client_ch)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);

    pair.server.handle_incoming = Box::new(|incoming| {
        assert!(incoming.remote_address_validated());
        assert!(incoming.may_retry());
        IncomingConnectionBehavior::Accept
    });
    let (client_ch_2, _server_ch_2) = pair.connect_with(client_config.clone());
    pair.client
        .connections
        .get_mut(&client_ch_2)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);

    fake_time.advance(lifetime + Duration::from_secs(1));

    pair.server.handle_incoming = Box::new(|incoming| {
        assert!(!incoming.remote_address_validated());
        assert!(incoming.may_retry());
        IncomingConnectionBehavior::Accept
    });
    let (client_ch_3, _server_ch_3) = pair.connect_with(client_config);
    pair.client
        .connections
        .get_mut(&client_ch_3)
        .unwrap()
        .close(pair.time, VarInt(42), Bytes::new());
    pair.drive();
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.client.known_cids(), 0);
    assert_eq!(pair.server.known_connections(), 0);
    assert_eq!(pair.server.known_cids(), 0);
}

pub(super) struct FakeTimeSource(Mutex<SystemTime>);

impl FakeTimeSource {
    pub(super) fn new() -> Self {
        Self(Mutex::new(SystemTime::now()))
    }

    pub(super) fn advance(&self, dur: Duration) {
        *self.0.lock().unwrap() += dur;
    }
}

impl TimeSource for FakeTimeSource {
    fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
}
