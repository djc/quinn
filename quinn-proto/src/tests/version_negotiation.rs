use std::{collections::VecDeque, mem, sync::Arc};

use assert_matches::assert_matches;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

use super::util::{
    IncomingConnectionBehavior, Pair, client_config, initial_header, server_config, subscribe,
    validate_incoming,
};
use crate::{
    ConnectError, ConnectionError, ConnectionHandle, ConnectionId, Dir, Endpoint, EndpointConfig,
    Event, Instant, QUIC_VERSION_2, ServerConfig, TransportErrorCode, crypto,
    packet::{FixedLengthConnectionIdParser, Header, PartialDecode, SpaceId},
    transport_parameters::{TransportParameters, VersionInformation},
};

#[test]
fn default_server_accepts_quic_v2() {
    let _guard = subscribe();
    for retry in [false, true] {
        let mut client_config = client_config();
        client_config.version(QUIC_VERSION_2);
        let mut pair = pair_with_v2_client(server_config());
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
fn pending_default_server_v2_survives_disabling_v2() {
    let _guard = subscribe();
    let mut pair = pair_with_v2_client(server_config());
    pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
    let mut config = client_config();
    config.version(QUIC_VERSION_2);
    let client = pair.begin_connect(config);
    pair.drive_client();
    pair.server.drive_incoming(pair.time, pair.client.addr);

    let incoming = pair.server.pop_waiting_incoming();
    pair.server
        .set_server_config(Some(Arc::new(v1_only_server())));

    // A retransmission still belongs to the pending v2 connection after the swap.
    pair.time = pair.client.next_wakeup().unwrap();
    pair.drive_client();
    let retransmissions = pair.server.inbound.len() as u64;
    let (_, _, retransmission) = pair.server.inbound.front().unwrap();
    assert_eq!(initial_header(retransmission).version, QUIC_VERSION_2);
    pair.server.drive_incoming(pair.time, pair.client.addr);
    assert!(pair.server.outbound.is_empty());
    assert!(pair.server.waiting_incoming.is_empty());

    let server = pair.server.try_accept(incoming, pair.time).unwrap();
    assert_eq!(
        pair.server_conn_mut(server).stats().udp_rx.datagrams,
        retransmissions
    );
    pair.drive();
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
        QUIC_VERSION_2
    );
}

#[test]
fn v2_incoming_rejects_v1_only_server_config_override() {
    let _guard = subscribe();
    let mut pair = pair_with_v2_client(server_config());
    pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
    let mut config = client_config();
    config.version(QUIC_VERSION_2);
    let client = pair.begin_connect(config);
    pair.drive_client();
    pair.server.drive_incoming(pair.time, pair.client.addr);

    let incoming = pair.server.pop_waiting_incoming();
    let mut response = Vec::new();
    let error = pair
        .server
        .accept(
            incoming,
            pair.time,
            &mut response,
            Some(Arc::new(v1_only_server())),
        )
        .unwrap_err();
    assert!(matches!(
        error.cause,
        ConnectionError::TransportError(error) if error.code == TransportErrorCode::CONNECTION_REFUSED
    ));
    let transmit = error.response.expect("expected an Initial close");
    pair.client
        .inbound
        .push_back((pair.time, transmit.ecn, response[..transmit.size].into()));
    pair.drive();
    assert!(matches!(
        pair.client_conn_mut(client).poll(),
        Some(Event::ConnectionLost {
            reason: ConnectionError::ConnectionClosed(close),
        }) if close.error_code == TransportErrorCode::CONNECTION_REFUSED
    ));
}

#[test]
fn quic_versioned_resumption_preserves_v1_0rtt() {
    let _guard = subscribe();
    let mut endpoint_config = EndpointConfig::default();
    endpoint_config.supported_versions(vec![1, QUIC_VERSION_2]);
    let endpoint_config = Arc::new(endpoint_config);
    let server = server_config();
    let client = client_config();

    // The full v2 handshake should leave the shared v1 ticket usable.
    for (version, early_data) in [(1, false), (QUIC_VERSION_2, false), (1, true)] {
        let mut pair = Pair::new(endpoint_config.clone(), server.clone());
        let mut config = client.clone();
        config.version(version);
        let (client, _) = pair.connect_with(config);
        let connection = pair.client_conn_mut(client);
        assert_eq!(connection.has_0rtt(), early_data);
        assert_eq!(connection.accepted_0rtt(), early_data);
    }
}

#[test]
fn quic_incompatible_vn_valid() {
    let _guard = subscribe();

    for (original, negotiated) in [(1, QUIC_VERSION_2), (QUIC_VERSION_2, 1)] {
        let mut client_endpoint = EndpointConfig::default();
        client_endpoint.supported_versions(vec![original, negotiated]);
        let mut server_endpoint = EndpointConfig::default();
        server_endpoint.supported_versions(vec![negotiated]);
        let mut pair = Pair::new_from_endpoint(
            Endpoint::new(Arc::new(client_endpoint), None, true),
            Endpoint::new(
                Arc::new(server_endpoint),
                Some(Arc::new(server_config())),
                true,
            ),
        );
        let mut config = client_config();
        config.version(original);
        let client = pair.begin_connect(config);
        pair.drive_client();
        assert_eq!(pair.server.inbound.len(), 1);
        let first = initial_header(&pair.server.inbound[0].2);
        assert_eq!(first.version, original);

        pair.drive_server();
        pair.server.assert_no_accept();
        assert_eq!(pair.client.inbound.len(), 1);
        assert_eq!(&pair.client.inbound[0].2[1..5], &[0; 4]);
        pair.drive_client();
        assert_eq!(pair.server.inbound.len(), 1);
        let second = initial_header(&pair.server.inbound[0].2);
        assert_eq!(second.version, negotiated);
        assert_ne!(first.src_cid, second.src_cid);
        assert_ne!(first.dst_cid, second.dst_cid);

        pair.drive();
        let server = pair.server.assert_accept();
        pair.finish_connect(client, server);
    }
}

#[test]
fn quic_incompatible_vn_ignores_invalid_and_duplicate_packets() {
    let _guard = subscribe();
    let mut pair = Pair::with_server_versions(&[QUIC_VERSION_2], server_config());
    let client = pair.begin_connect(client_config());
    pair.drive_client();
    let first = initial_header(&pair.server.inbound[0].2);

    let wrong = ConnectionId::new(&[0xAA; 3]);
    for (src_cid, dst_cid, versions) in [
        (first.dst_cid, first.src_cid, vec![1, QUIC_VERSION_2]),
        (wrong, first.src_cid, vec![QUIC_VERSION_2]),
        (first.dst_cid, wrong, vec![QUIC_VERSION_2]),
        (first.dst_cid, first.src_cid, vec![]),
    ] {
        inject_version_negotiation(&mut pair, src_cid, dst_cid, &versions, &[]);
    }
    inject_version_negotiation(
        &mut pair,
        first.dst_cid,
        first.src_cid,
        &[QUIC_VERSION_2],
        &[0],
    );
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 1);
    assert!(pair.client_conn_mut(client).poll().is_none());

    // Duplicated responses queued against the old CID, then a forged VN that matches the
    // replacement attempt's CIDs. Neither is allowed to abort or start another attempt.
    pair.drive_server();
    pair.client
        .inbound
        .push_back(pair.client.inbound[0].clone());
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 1);
    let second = initial_header(&pair.server.inbound[0].2);
    inject_version_negotiation(&mut pair, second.dst_cid, second.src_cid, &[1], &[]);
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 1);

    pair.drive();
    let server = pair.server.assert_accept();
    pair.finish_connect(client, server);
}

#[test]
fn quic_incompatible_vn_ignores_packets_after_retry_or_initial() {
    let _guard = subscribe();
    for retry in [false, true] {
        let mut pair = Pair::with_server_versions(&[1, QUIC_VERSION_2], server_config());
        if retry {
            pair.server.handle_incoming = Box::new(|incoming| {
                if incoming.remote_address_validated() {
                    IncomingConnectionBehavior::Accept
                } else {
                    IncomingConnectionBehavior::Retry
                }
            });
        }
        let client = pair.begin_connect(client_config());
        pair.drive_client();
        let first = initial_header(&pair.server.inbound[0].2);
        pair.drive_server();
        if !retry {
            // Deliver the server's authenticated Initial alone, then deliver VN while the
            // client is still handshaking, ahead of the Handshake packet.
            let (time, ecn, flight) = pair.client.inbound.pop_front().unwrap();
            let (initial, remaining) = PartialDecode::new(
                flight,
                &FixedLengthConnectionIdParser::new(first.src_cid.len()),
                &[1],
                true,
            )
            .unwrap();
            let mut later = mem::take(&mut pair.client.inbound);
            if let Some(remaining) = remaining {
                later.push_front((time, ecn, remaining));
            }
            pair.client
                .inbound
                .push_back((time, ecn, initial.data().into()));
            pair.drive_client();
            assert!(pair.client_conn_mut(client).is_handshaking());
            inject_version_negotiation(
                &mut pair,
                first.dst_cid,
                first.src_cid,
                &[QUIC_VERSION_2],
                &[],
            );
            pair.client.inbound.extend(later);
        } else {
            inject_version_negotiation(
                &mut pair,
                first.dst_cid,
                first.src_cid,
                &[QUIC_VERSION_2],
                &[],
            );
        }

        pair.drive();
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
            1
        );
    }
}

#[test]
fn quic_incompatible_vn_fails_without_common_version() {
    let _guard = subscribe();
    let mut pair = Pair::with_server_versions(&[QUIC_VERSION_2], server_config());
    let client = pair.begin_connect(client_config());
    pair.drive_client();
    let (_, _, first) = pair.server.inbound.pop_front().unwrap();
    let first = initial_header(&first);
    inject_version_negotiation(
        &mut pair,
        first.dst_cid,
        first.src_cid,
        &[0xFF00_001D, 0x0A1A_2A3A],
        &[],
    );
    pair.drive();
    pair.server.assert_no_accept();
    assert_matches!(
        pair.client_conn_mut(client).poll(),
        Some(Event::ConnectionLost {
            reason: ConnectionError::VersionMismatch,
        })
    );
}

#[test]
fn quic_incompatible_vn_rejects_contradictory_authenticated_version() {
    let _guard = subscribe();
    // Even when the client's preference order puts v2 first, a VN would have been ignored if it
    // had disclosed that the server supports the original v1.
    let mut pair = Pair::with_server_versions(&[1, QUIC_VERSION_2], server_config());
    let client = pair.begin_connect(client_config());
    pair.drive_client();
    let (_, _, first) = pair.server.inbound.pop_front().unwrap();
    let first = initial_header(&first);
    inject_version_negotiation(
        &mut pair,
        first.dst_cid,
        first.src_cid,
        &[QUIC_VERSION_2],
        &[],
    );
    pair.drive();
    assert_version_negotiation_failed(&mut pair, client);
}

#[test]
fn quic_incompatible_vn_rejects_missing_empty_or_wrong_authenticated_v2() {
    struct ServerWithVersionInformation {
        inner: Arc<dyn crypto::ServerConfig>,
        version_information: Option<VersionInformation>,
    }

    impl crypto::ServerConfig for ServerWithVersionInformation {
        fn initial_keys(
            &self,
            version: u32,
            dst_cid: ConnectionId,
        ) -> Result<crypto::Keys, crypto::UnsupportedVersion> {
            self.inner.initial_keys(version, dst_cid)
        }

        fn retry_tag(&self, version: u32, dst_cid: ConnectionId, packet: &[u8]) -> [u8; 16] {
            self.inner.retry_tag(version, dst_cid, packet)
        }

        fn start_session(
            self: Arc<Self>,
            version: u32,
            params: &TransportParameters,
        ) -> Box<dyn crypto::Session> {
            let mut params = params.clone();
            params.version_information = self.version_information.clone();
            self.inner.clone().start_session(version, &params)
        }
    }

    let _guard = subscribe();
    for version_information in [
        None,
        Some(VersionInformation {
            chosen: QUIC_VERSION_2,
            available: vec![],
        }),
        Some(VersionInformation {
            chosen: 1,
            available: vec![QUIC_VERSION_2],
        }),
    ] {
        let mut server = server_config();
        server.crypto = Arc::new(ServerWithVersionInformation {
            inner: server.crypto,
            version_information,
        });
        let mut pair = Pair::with_server_versions(&[QUIC_VERSION_2], server);
        let client = pair.begin_connect(client_config());
        pair.drive();
        assert_version_negotiation_failed(&mut pair, client);
    }
}

#[test]
fn quic_incompatible_vn_accepts_legacy_v1_without_version_information() {
    let _guard = subscribe();
    for mut pair in [
        Pair::with_server_versions(&[1], server_config()),
        pair_with_v2_client(v1_only_server()),
    ] {
        let mut config = client_config();
        config.version(QUIC_VERSION_2);
        let (client, _) = pair.connect_with(config);
        let params = pair
            .client_conn_mut(client)
            .crypto_session()
            .transport_parameters()
            .unwrap()
            .unwrap();
        assert!(params.version_information.is_none());
    }
}

#[test]
fn quic_version_config_keeps_default_v1_initial() {
    let _guard = subscribe();
    let default_versions = Arc::new(EndpointConfig::default());
    let mut both_versions = EndpointConfig::default();
    both_versions.supported_versions(vec![QUIC_VERSION_2, 1]);
    let both_versions = Arc::new(both_versions);
    let default_client = (&default_versions, false);
    let opt_in_client = (&both_versions, true);
    let default_server = (&default_versions, [1, QUIC_VERSION_2]);
    let opt_in_server = (&both_versions, [QUIC_VERSION_2, 1]);
    for ((client_endpoint, client_supports_v2), (server_endpoint, available)) in [
        (default_client, default_server),
        (default_client, opt_in_server),
        (opt_in_client, default_server),
        (opt_in_client, opt_in_server),
    ] {
        let mut pair = Pair::new_from_endpoint(
            Endpoint::new(client_endpoint.clone(), None, true),
            Endpoint::new(
                server_endpoint.clone(),
                Some(Arc::new(server_config())),
                true,
            ),
        );
        let client = pair.begin_connect(client_config());
        pair.client.drive_outgoing(pair.time);
        let (_, initial) = pair.client.outbound.front().unwrap();
        assert_eq!(initial[1..5], 1u32.to_be_bytes());

        pair.drive();
        let server = pair.server.assert_accept();
        pair.finish_connect(client, server);
        let server_params = pair
            .client_conn_mut(client)
            .crypto_session()
            .transport_parameters()
            .unwrap()
            .unwrap();
        let client_params = pair
            .server_conn_mut(server)
            .crypto_session()
            .transport_parameters()
            .unwrap()
            .unwrap();
        assert_eq!(
            server_params.version_information,
            Some(VersionInformation {
                chosen: 1,
                available: available.to_vec(),
            })
        );
        assert_eq!(
            client_params.version_information,
            client_supports_v2.then(|| VersionInformation {
                chosen: 1,
                available: vec![1],
            })
        );
    }
}

#[test]
fn quic_v2_client_requires_local_opt_in() {
    let _guard = subscribe();
    let mut client = client_config();
    client.version(QUIC_VERSION_2);
    for server_config in [None, Some(Arc::new(server_config()))] {
        let mut client_endpoint = Endpoint::new(Default::default(), server_config, true);
        assert_matches!(
            client_endpoint.connect(
                Instant::now(),
                client.clone(),
                "[::1]:443".parse().unwrap(),
                "localhost",
            ),
            Err(ConnectError::UnsupportedVersion)
        );
    }

    let mut only_v2 = EndpointConfig::default();
    only_v2.supported_versions(vec![QUIC_VERSION_2]);
    let mut only_v1 = EndpointConfig::default();
    only_v1.supported_versions(vec![1]);
    let mut pair = Pair::new_from_endpoint(
        Endpoint::new(Arc::new(only_v2), None, true),
        Endpoint::new(Arc::new(only_v1), Some(Arc::new(server_config())), true),
    );
    let client = pair.begin_connect(client);
    pair.drive();
    pair.server.assert_no_accept();
    assert_matches!(
        pair.client_conn_mut(client).poll(),
        Some(Event::ConnectionLost {
            reason: ConnectionError::VersionMismatch,
        })
    );
}

#[test]
fn quic_version_information_rejects_missing_or_mismatched_v2() {
    struct ClientWithVersionInformation {
        inner: Arc<dyn crypto::ClientConfig>,
        info: Option<VersionInformation>,
    }

    impl crypto::ClientConfig for ClientWithVersionInformation {
        fn start_session(
            self: Arc<Self>,
            version: u32,
            server_name: &str,
            params: &TransportParameters,
        ) -> Result<Box<dyn crypto::Session>, ConnectError> {
            let mut params = params.clone();
            params.version_information = self.info.clone();
            self.inner
                .clone()
                .start_session(version, server_name, &params)
        }
    }

    let _guard = subscribe();
    for (info, code) in [
        (None, TransportErrorCode::TRANSPORT_PARAMETER_ERROR),
        (
            Some(VersionInformation {
                chosen: 1,
                available: vec![1],
            }),
            TransportErrorCode::VERSION_NEGOTIATION_ERROR,
        ),
    ] {
        let mut versions = EndpointConfig::default();
        versions.supported_versions(vec![1, QUIC_VERSION_2]);
        let mut config = client_config();
        config.version(QUIC_VERSION_2);
        config.crypto = Arc::new(ClientWithVersionInformation {
            inner: config.crypto,
            info,
        });
        let mut pair = Pair::new(Arc::new(versions), server_config());
        pair.begin_connect(config);
        pair.drive();
        assert_matches!(pair.server.assert_accept_error(),
            ConnectionError::TransportError(error) if error.code == code
        );
    }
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
    // Deliver Handshake packets before Initials, regardless of datagram boundaries.
    let mut delayed = VecDeque::from([(time, ecn, initial.data().into())]);
    let mut flight = mem::take(&mut pair.client.inbound);
    if let Some(remaining) = remaining {
        flight.push_front((time, ecn, remaining));
    }
    for (arrival, ecn, datagram) in flight {
        let mut remaining = Some(datagram);
        while let Some(bytes) = remaining {
            let (packet, rest) = decode(bytes);
            let queue = if packet.space() == Some(SpaceId::Handshake) {
                &mut pair.client.inbound
            } else {
                &mut delayed
            };
            queue.push_back((arrival, ecn, packet.data().into()));
            remaining = rest;
        }
    }
    assert!(!pair.client.inbound.is_empty());
    pair.client.drive_incoming(time, pair.server.addr);
    pair.client.drive_outgoing(time);
    assert!(pair.client_conn_mut(client).is_handshaking());
    pair.client.inbound.append(&mut delayed);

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

fn pair_with_v2_client(server: ServerConfig) -> Pair {
    let mut client = EndpointConfig::default();
    client.supported_versions(vec![1, QUIC_VERSION_2]);
    Pair::new_from_endpoint(
        Endpoint::new(Arc::new(client), None, true),
        Endpoint::new(Default::default(), Some(Arc::new(server)), true),
    )
}

fn v1_only_server() -> ServerConfig {
    struct V1Only(Arc<dyn crypto::ServerConfig>);

    impl crypto::ServerConfig for V1Only {
        fn initial_keys(
            &self,
            version: u32,
            dst_cid: ConnectionId,
        ) -> Result<crypto::Keys, crypto::UnsupportedVersion> {
            if version != 1 {
                return Err(crypto::UnsupportedVersion);
            }
            self.0.initial_keys(version, dst_cid)
        }

        fn retry_tag(&self, version: u32, dst_cid: ConnectionId, packet: &[u8]) -> [u8; 16] {
            assert_eq!(version, 1);
            self.0.retry_tag(version, dst_cid, packet)
        }

        fn start_session(
            self: Arc<Self>,
            version: u32,
            params: &TransportParameters,
        ) -> Box<dyn crypto::Session> {
            assert_eq!(version, 1);
            self.0.clone().start_session(version, params)
        }
    }

    let mut config = server_config();
    config.crypto = Arc::new(V1Only(config.crypto));
    config
}

fn inject_version_negotiation(
    pair: &mut Pair,
    src_cid: ConnectionId,
    dst_cid: ConnectionId,
    versions: &[u32],
    suffix: &[u8],
) {
    let mut packet = vec![];
    // The fixed bit is part of the unstructured data in a VN header.
    Header::VersionNegotiate {
        random: 0,
        src_cid,
        dst_cid,
    }
    .encode(&mut packet);
    for version in versions {
        packet.extend_from_slice(&version.to_be_bytes());
    }
    packet.extend_from_slice(suffix);
    pair.client
        .inbound
        .push_back((pair.time, None, packet.as_slice().into()));
}

fn assert_version_negotiation_failed(pair: &mut Pair, client: ConnectionHandle) {
    loop {
        match pair.client_conn_mut(client).poll() {
            Some(Event::ConnectionLost {
                reason: ConnectionError::TransportError(error),
            }) => {
                assert_eq!(error.code, TransportErrorCode::VERSION_NEGOTIATION_ERROR);
                break;
            }
            Some(Event::HandshakeDataReady) => {}
            event => panic!("expected Version Negotiation failure before Connected, got {event:?}"),
        }
    }
}
