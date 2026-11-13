//! Adversarial tests for reliable stream resets
//!
//! Written against draft-ietf-quic-reliable-stream-reset-11 and the public API. They run whole
//! connections, lose and reorder packets, and look at the frames that end up on the wire.

use super::*;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

const MSG: &[u8] = b"header, then a body nobody waits for";
const LEN: u64 = MSG.len() as u64;
const ERROR: VarInt = VarInt(0x1d);
const OTHER_ERROR: VarInt = VarInt(0x24);

/// Connect a client and a server, both of which accept reliable stream resets
fn connect() -> (Pair, ConnectionHandle, ConnectionHandle) {
    let mut pair = Pair::default();
    let (client_ch, server_ch) = pair.connect();
    (pair, client_ch, server_ch)
}

/// Open a unidirectional client stream and write `MSG` to it
fn client_stream(pair: &mut Pair, client_ch: ConnectionHandle) -> StreamId {
    let s = pair.client_streams(client_ch).open(Dir::Uni).unwrap();
    assert_eq!(pair.client_send(client_ch, s).write(MSG), Ok(MSG.len()));
    s
}

/// How reading a stream ended
#[derive(Debug, PartialEq, Eq)]
enum End {
    Blocked,
    Finished,
    Reset { error_code: VarInt, final_size: u64 },
}

/// Read in order whatever the server can read from `s`
fn server_read(pair: &mut Pair, server_ch: ConnectionHandle, s: StreamId) -> (Vec<u8>, End) {
    let mut recv = pair.server_recv(server_ch, s);
    let mut chunks = recv.read(true).unwrap();
    let mut data = Vec::new();
    let mut offset = None;
    let end = loop {
        match chunks.next(usize::MAX) {
            Ok(Some(chunk)) => {
                assert_eq!(
                    chunk.offset,
                    offset.unwrap_or(chunk.offset),
                    "gap in the data"
                );
                offset = Some(chunk.offset + chunk.bytes.len() as u64);
                data.extend_from_slice(&chunk.bytes);
            }
            Ok(None) => break End::Finished,
            Err(ReadError::Blocked) => break End::Blocked,
            Err(ReadError::Reset {
                error_code,
                final_size,
            }) => {
                break End::Reset {
                    error_code,
                    final_size,
                };
            }
        }
    };
    let _ = chunks.finalize();
    (data, end)
}

/// The RESET_STREAM and RESET_STREAM_AT frames among the packets an endpoint captured
fn reset_frames(endpoint: &mut TestEndpoint) -> Vec<frame::ResetStream> {
    let mut frames = Vec::new();
    for payload in endpoint.captured_packets.drain(..) {
        for frame in frame::Iter::new(payload.into()).unwrap() {
            if let Frame::ResetStream(reset) = frame.unwrap() {
                frames.push(reset);
            }
        }
    }
    frames
}

/// Whether the client still keeps state for sending on `s`
fn client_stream_open(pair: &mut Pair, client_ch: ConnectionHandle, s: StreamId) -> bool {
    pair.client_send(client_ch, s).stopped().is_ok()
}

fn reset(error_code: VarInt, final_size: u64) -> End {
    End::Reset {
        error_code,
        final_size,
    }
}

#[test]
fn reliable_size_past_written_data_is_refused() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);

    // Delivery of data that was never written can't be promised
    assert_eq!(
        pair.client_send(client_ch, s).reset_at(ERROR, LEN + 1),
        Err(ResetAtError::ReliableSizeTooLarge)
    );
    // The refusal leaves the stream as it was
    assert_eq!(pair.client_send(client_ch, s).write(MSG), Ok(MSG.len()));
    pair.client_send(client_ch, s).finish().unwrap();
    pair.drive();

    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, [MSG, MSG].concat());
    assert_eq!(end, End::Finished);
    let stats = pair.client_conn_mut(client_ch).stats();
    assert_eq!(stats.frame_tx.reset_stream_at, 0);
    assert_eq!(stats.frame_tx.reset_stream, 0);
}

#[test]
fn reliable_size_equal_to_final_size_survives_loss() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, LEN).unwrap();

    // Lose the frame and all of the data. Both must be sent again.
    pair.drive_client();
    assert!(!pair.server.inbound.is_empty());
    pair.server.inbound.clear();
    pair.drive();

    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, MSG);
    assert_eq!(end, reset(ERROR, LEN));
    assert!(!client_stream_open(&mut pair, client_ch, s));
}

#[test]
fn reliable_size_below_acknowledged_data() {
    const RELIABLE: usize = 4;
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);
    // The server acknowledges all of the data, but its application reads none of it yet
    pair.drive();
    let stream_frames = pair.client_conn_mut(client_ch).stats().frame_tx.stream;

    pair.client_send(client_ch, s)
        .reset_at(ERROR, RELIABLE as u64)
        .unwrap();
    pair.drive();

    // Nothing had to be sent again, and the acknowledged reset alone ends the stream
    let stats = pair.client_conn_mut(client_ch).stats();
    assert_eq!(stats.frame_tx.stream, stream_frames);
    assert_eq!(stats.frame_tx.reset_stream_at, 1);
    assert!(!client_stream_open(&mut pair, client_ch, s));

    // The receiver gives up what it had buffered past the reliable size
    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..RELIABLE]);
    assert_eq!(end, reset(ERROR, LEN));
}

#[test]
fn repeated_reset_at_only_shrinks() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    pair.server.capture_inbound_packets = true;
    let s = client_stream(&mut pair, client_ch);

    let mut send = pair.client_send(client_ch, s);
    send.reset_at(ERROR, 8).unwrap();
    assert_eq!(
        send.reset_at(ERROR, 9),
        Err(ResetAtError::ReliableSizeTooLarge)
    );
    assert_eq!(
        send.reset_at(OTHER_ERROR, 3),
        Err(ResetAtError::ErrorCodeChanged)
    );
    send.reset_at(ERROR, 8).unwrap();
    send.reset_at(ERROR, 3).unwrap();
    pair.drive();

    // Whatever was sent never raised the reliable size, nor changed anything else
    let frames = reset_frames(&mut pair.server);
    assert!(!frames.is_empty());
    let mut reliable_size = VarInt(8);
    for frame in &frames {
        assert_eq!(frame.id, s);
        assert_eq!(frame.error_code, ERROR);
        assert_eq!(frame.final_offset, VarInt(LEN));
        let next = frame.reliable_size.expect("RESET_STREAM_AT");
        assert!(next <= reliable_size, "{next} after {reliable_size}");
        reliable_size = next;
    }
    assert_eq!(reliable_size, VarInt(3));

    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..3]);
    assert_eq!(end, reset(ERROR, LEN));
    assert!(!client_stream_open(&mut pair, client_ch, s));
}

#[test]
fn larger_reliable_size_arriving_late_is_ignored() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);

    // The first packet carries the larger reliable size and the data before it
    pair.client_send(client_ch, s).reset_at(ERROR, 8).unwrap();
    pair.drive_client();
    let first = pair.server.inbound.pop_front().unwrap();
    assert!(pair.server.inbound.is_empty());
    // The second, which shrinks the reliable size, overtakes it
    pair.client_send(client_ch, s).reset_at(ERROR, 3).unwrap();
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 1);
    pair.server.inbound.push_back(first);
    pair.drive();

    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..3]);
    assert_eq!(end, reset(ERROR, LEN));
    assert_eq!(
        pair.server_conn_mut(server_ch)
            .stats()
            .frame_rx
            .reset_stream_at,
        2
    );
}

#[test]
fn reset_after_reset_at_abandons_the_rest() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, 5).unwrap();
    // The server learns of the reliable reset and has its data, unread. The client does not
    // hear back yet.
    pair.drive_client();
    pair.drive_server();
    pair.client.inbound.clear();
    pair.server.capture_inbound_packets = true;

    pair.client_send(client_ch, s).reset(ERROR).unwrap();
    pair.client_send(client_ch, s).reset(ERROR).unwrap_err();
    assert_eq!(
        pair.client_send(client_ch, s).reset_at(ERROR, 0),
        Ok(()),
        "the reliable size is zero already"
    );
    pair.drive();

    // Whichever frame says so, nothing is reliable anymore
    let frames = reset_frames(&mut pair.server);
    assert!(!frames.is_empty());
    for frame in &frames {
        assert_eq!(frame.error_code, ERROR);
        assert_eq!(frame.final_offset, VarInt(LEN));
        assert_eq!(frame.reliable_size.unwrap_or(VarInt(0)), VarInt(0));
    }
    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, b"");
    assert_eq!(end, reset(ERROR, LEN));
    assert!(!client_stream_open(&mut pair, client_ch, s));
}

#[test]
fn reset_at_after_reset_is_refused() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    pair.server.capture_inbound_packets = true;
    let s = client_stream(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset(ERROR).unwrap();
    for reliable_size in [0, 1, LEN] {
        assert_eq!(
            pair.client_send(client_ch, s)
                .reset_at(ERROR, reliable_size),
            Err(ResetAtError::ClosedStream)
        );
    }
    pair.drive();

    let frames = reset_frames(&mut pair.server);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].reliable_size, None);
    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, b"");
    assert_eq!(end, reset(ERROR, LEN));
}

#[test]
fn reset_overtaking_reset_at() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);

    // RESET_STREAM_AT and the data before its reliable size are delayed...
    pair.client_send(client_ch, s).reset_at(ERROR, 5).unwrap();
    pair.drive_client();
    let first = pair.server.inbound.pop_front().unwrap();
    assert!(pair.server.inbound.is_empty());
    // ...until after the frame which abandons that data, too
    pair.client_send(client_ch, s).reset(ERROR).unwrap();
    pair.drive_client();
    assert_eq!(pair.server.inbound.len(), 1);
    pair.server.inbound.push_back(first);
    pair.drive();

    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, b"");
    assert_eq!(end, reset(ERROR, LEN));
    assert!(!client_stream_open(&mut pair, client_ch, s));
}

#[test]
fn data_read_before_the_reset() {
    let _guard = subscribe();
    for (read, expected) in [(2, &MSG[2..5]), (5, &b""[..]), (7, &b""[..])] {
        let (mut pair, client_ch, server_ch) = connect();
        let s = client_stream(&mut pair, client_ch);
        pair.drive();
        // The application reads some of the stream before it is reset
        let mut recv = pair.server_recv(server_ch, s);
        let mut chunks = recv.read(true).unwrap();
        assert_matches!(chunks.next(read), Ok(Some(chunk)) if chunk.bytes == MSG[..read]);
        let _ = chunks.finalize();

        pair.client_send(client_ch, s).reset_at(ERROR, 5).unwrap();
        pair.drive();

        // It gets the rest of the reliable data, if any, and never anything past it
        let (data, end) = server_read(&mut pair, server_ch, s);
        assert_eq!(data, expected, "after reading {read} bytes");
        assert_eq!(end, reset(ERROR, LEN));
    }
}

#[test]
fn zero_rtt_remembers_the_parameter() {
    let _guard = subscribe();
    let mut pair = Pair::default();
    pair.server.handle_incoming = Box::new(validate_incoming);
    let config = client_config();

    // Establish a connection to resume from
    let client_ch = pair.begin_connect(config.clone());
    pair.drive();
    pair.server.assert_accept();
    let now = pair.time;
    pair.client_conn_mut(client_ch)
        .close(now, VarInt(0), [][..].into());
    pair.drive();

    pair.client.addr = SocketAddr::new(
        Ipv6Addr::LOCALHOST.into(),
        CLIENT_PORTS.lock().unwrap().next().unwrap(),
    );
    let client_ch = pair.begin_connect(config);
    assert!(pair.client_conn_mut(client_ch).has_0rtt());
    // The extension may be used before the server's transport parameters arrive again
    assert!(
        pair.client_conn_mut(client_ch)
            .peer_supports_reset_stream_at()
    );
    let s = client_stream(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, 6).unwrap();
    pair.drive();

    assert!(pair.client_conn_mut(client_ch).accepted_0rtt());
    let server_ch = pair.server.assert_accept();
    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..6]);
    assert_eq!(end, reset(ERROR, LEN));
    assert_eq!(pair.client_conn_mut(client_ch).stats().path.lost_packets, 0);
}

#[test]
fn close_before_the_reset_is_sent() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, 5).unwrap();
    let now = pair.time;
    pair.client_conn_mut(client_ch)
        .close(now, VarInt(7), Bytes::new());
    pair.drive();

    assert_matches!(
        pair.server_conn_mut(server_ch).poll(),
        Some(Event::ConnectionLost {
            reason: ConnectionError::ApplicationClosed(ApplicationClose {
                error_code: VarInt(7),
                ..
            })
        })
    );
    assert_eq!(pair.client.known_connections(), 0);
    assert_eq!(pair.server.known_connections(), 0);
}

#[test]
fn close_while_reliable_data_is_lost() {
    let _guard = subscribe();
    for closed_by_client in [true, false] {
        let (mut pair, client_ch, server_ch) = connect();
        let s = client_stream(&mut pair, client_ch);
        // The data is lost...
        pair.drive_client();
        pair.server.inbound.clear();
        // ...the reset isn't, so the server waits for the data before the reliable size
        pair.client_send(client_ch, s).reset_at(ERROR, 5).unwrap();
        pair.drive_client();
        pair.drive_server();
        assert_matches!(
            pair.server_conn_mut(server_ch).poll(),
            Some(Event::Stream(StreamEvent::Opened { dir: Dir::Uni }))
        );
        assert_eq!(
            server_read(&mut pair, server_ch, s),
            (Vec::new(), End::Blocked)
        );
        assert!(client_stream_open(&mut pair, client_ch, s));

        // The connection goes away in the middle of that
        let now = pair.time;
        match closed_by_client {
            true => pair
                .client_conn_mut(client_ch)
                .close(now, VarInt(7), Bytes::new()),
            false => pair
                .server_conn_mut(server_ch)
                .close(now, VarInt(7), Bytes::new()),
        }
        pair.drive();
        let closed = match closed_by_client {
            true => pair.server_conn_mut(server_ch),
            false => pair.client_conn_mut(client_ch),
        };
        let lost = iter::from_fn(|| closed.poll())
            .any(|event| matches!(event, Event::ConnectionLost { .. }));
        assert!(lost);
        assert_eq!(pair.client.known_connections(), 0);
        assert_eq!(pair.server.known_connections(), 0);
    }
}

#[test]
fn stopped_after_reset_at() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, 5).unwrap();
    assert_eq!(pair.client_send(client_ch, s).stopped(), Ok(None));
    pair.drive();

    // As with `reset()`, the acknowledgement frees the stream without an event. Asking
    // whether it was stopped then yields `ClosedStream`, which says nothing about delivery.
    assert_matches!(pair.client_conn_mut(client_ch).poll(), None);
    pair.client_send(client_ch, s).stopped().unwrap_err();
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);

    let (data, end) = server_read(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..5]);
    assert_eq!(end, reset(ERROR, LEN));
}

#[test]
fn stop_sending_after_reset_at() {
    const STOP: VarInt = VarInt(9);
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream(&mut pair, client_ch);
    // The data is lost, the reset arrives
    pair.drive_client();
    pair.server.inbound.clear();
    pair.client_send(client_ch, s).reset_at(ERROR, 5).unwrap();
    pair.drive_client();
    pair.drive_server();

    // The application doesn't want the reliable data either
    pair.server_recv(server_ch, s).stop(STOP).unwrap();
    pair.drive();
    assert_eq!(
        pair.server_conn_mut(server_ch)
            .stats()
            .frame_tx
            .stop_sending,
        1
    );

    // The sender hears of that while it still knows the stream...
    let stopped = iter::from_fn(|| pair.client_conn_mut(client_ch).poll()).any(|event| {
        matches!(
            event,
            Event::Stream(StreamEvent::Stopped { id, error_code: STOP }) if id == s
        )
    });
    // ...unless the reliable data was acknowledged first, which ends the stream as well
    assert!(stopped || !client_stream_open(&mut pair, client_ch, s));
    if stopped && client_stream_open(&mut pair, client_ch, s) {
        assert_eq!(pair.client_send(client_ch, s).stopped(), Ok(Some(STOP)));
        pair.client_send(client_ch, s).reset(ERROR).unwrap();
        pair.drive();
    }
    assert!(!client_stream_open(&mut pair, client_ch, s));
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
}
