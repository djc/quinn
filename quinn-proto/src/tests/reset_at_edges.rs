//! Edge cases of reliable stream resets (draft-ietf-quic-reliable-stream-reset-11): reliable sizes
//! beyond the data sent or below the data acknowledged, repeated and mixed resets, loss, 0-RTT and
//! a connection closed in the middle of a reset

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::*;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

const ERROR: VarInt = VarInt(42);
const MSG: &[u8] = &[0xAB; 100];
const RESET: ReadError = ReadError::Reset {
    error_code: ERROR,
    final_size: MSG.len() as u64,
};

/// Connect a client and a server, both of which accept reliable stream resets
fn connect() -> (Pair, ConnectionHandle, ConnectionHandle) {
    let mut pair = Pair::default();
    let (client_ch, server_ch) = pair.connect();
    (pair, client_ch, server_ch)
}

/// Open a unidirectional stream from the client and write `MSG` to it
fn client_stream_with_msg(pair: &mut Pair, client_ch: ConnectionHandle) -> StreamId {
    let s = pair.client_streams(client_ch).open(Dir::Uni).unwrap();
    assert_eq!(pair.client_send(client_ch, s).write(MSG), Ok(MSG.len()));
    s
}

/// Accept the client's stream `s` and read it until it ends
///
/// Returns the bytes read, how the stream ended and the final size of a reset.
fn server_read_all(
    pair: &mut Pair,
    server_ch: ConnectionHandle,
    s: StreamId,
) -> (Vec<u8>, Result<Option<Chunk>, ReadError>, Option<u64>) {
    while pair.server_streams(server_ch).accept(Dir::Uni).is_some() {}
    let mut recv = pair.server_recv(server_ch, s);
    let mut chunks = recv.read(true).unwrap();
    let mut data = Vec::new();
    let end = loop {
        match chunks.next(usize::MAX) {
            Ok(Some(chunk)) => data.extend_from_slice(&chunk.bytes),
            end => break end,
        }
    };
    let final_size = match end {
        Err(ReadError::Reset { final_size, .. }) => Some(final_size),
        _ => None,
    };
    let _ = chunks.finalize();
    (data, end, final_size)
}

/// A reliable size past the data sent so far still delivers all of it
#[test]
fn reliable_size_beyond_sent() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();

    // Nothing was sent before the reset
    let s = client_stream_with_msg(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, 60).unwrap();
    pair.drive();
    let (data, end, final_size) = server_read_all(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..60]);
    assert_eq!(end, Err(RESET));
    assert_eq!(final_size, Some(MSG.len() as u64));
    pair.drive();
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);

    // Only part of the reliable data was sent and acknowledged before the reset
    let s = pair.client_streams(client_ch).open(Dir::Uni).unwrap();
    assert_eq!(pair.client_send(client_ch, s).write(&MSG[..10]), Ok(10));
    pair.drive();
    assert_eq!(pair.client_send(client_ch, s).write(&MSG[10..]), Ok(90));
    pair.client_send(client_ch, s).reset_at(ERROR, 60).unwrap();
    pair.drive();
    let (data, end, _) = server_read_all(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..60]);
    assert_eq!(end, Err(RESET));
    pair.drive();
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
}

/// A reliable size below the acknowledged data needs no more stream data
#[test]
fn reliable_size_below_acked() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream_with_msg(&mut pair, client_ch);
    pair.drive();
    let stream_frames = pair.client_conn_mut(client_ch).stats().frame_tx.stream;

    pair.client_send(client_ch, s).reset_at(ERROR, 30).unwrap();
    pair.drive();
    assert_eq!(
        pair.client_conn_mut(client_ch).stats().frame_tx.stream,
        stream_frames,
        "acknowledged data is not sent again"
    );
    // The receiver had all data, but only the reliable part is delivered
    let (data, end, final_size) = server_read_all(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..30]);
    assert_eq!(end, Err(RESET));
    assert_eq!(final_size, Some(MSG.len() as u64));
    pair.drive();
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
}

/// The reliable size can only shrink, and a larger one arriving late is ignored
#[test]
fn repeated_reset_at() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream_with_msg(&mut pair, client_ch);
    pair.drive();

    pair.client_send(client_ch, s).reset_at(ERROR, 60).unwrap();
    pair.drive_client();
    pair.client_send(client_ch, s).reset_at(ERROR, 30).unwrap();
    assert_eq!(
        pair.client_send(client_ch, s).reset_at(ERROR, 50),
        Err(ResetAtError::ReliableSizeTooLarge)
    );
    // Repeating the current reliable size sends nothing new
    pair.client_send(client_ch, s).reset_at(ERROR, 30).unwrap();
    pair.drive_client();
    assert_eq!(
        pair.client_conn_mut(client_ch)
            .stats()
            .frame_tx
            .reset_stream_at,
        2
    );

    // The frame with the smaller reliable size overtakes the earlier one
    let inbound = &mut pair.server.inbound;
    let mut reordered = inbound.drain(..).collect::<Vec<_>>();
    reordered.reverse();
    inbound.extend(reordered);
    pair.drive();

    let (data, end, _) = server_read_all(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..30]);
    assert_eq!(end, Err(RESET));
    pair.drive();
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
}

/// A plain reset after RESET_STREAM_AT gives up the reliable data
#[test]
fn reset_after_reset_at() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream_with_msg(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, 60).unwrap();
    // The server gets the reliable data and the reset, but the client doesn't see the
    // acknowledgements yet
    pair.drive_client();
    pair.drive_server();

    assert!(
        pair.client_send(client_ch, s).reset(VarInt(43)).is_err(),
        "error code must not change"
    );
    pair.client_send(client_ch, s).reset(ERROR).unwrap();
    pair.drive();
    // The receiver read nothing before learning that nothing is reliable any more
    let (data, end, final_size) = server_read_all(&mut pair, server_ch, s);
    assert!(data.is_empty());
    assert_eq!(end, Err(RESET));
    assert_eq!(final_size, Some(MSG.len() as u64));
    pair.drive();
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);

    // And RESET_STREAM_AT after a plain reset is refused
    let s = client_stream_with_msg(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset(ERROR).unwrap();
    assert_eq!(
        pair.client_send(client_ch, s).reset_at(ERROR, 0),
        Err(ResetAtError::ClosedStream)
    );
}

/// The receiver delivers exactly the data before the reliable size, then the reset
#[test]
fn receive_reliable_prefix() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = pair.server_streams(server_ch).open(Dir::Uni).unwrap();
    pair.server_send(server_ch, s).write(MSG).unwrap();
    pair.drive();
    // The client has all of the data, unread, when the reset arrives
    pair.server_send(server_ch, s).reset_at(ERROR, 40).unwrap();
    pair.drive();

    while pair.client_streams(client_ch).accept(Dir::Uni).is_some() {}
    let mut recv = pair.client_recv(client_ch, s);
    // The reset isn't reported before the reliable data was read
    assert_eq!(recv.received_reset(), Ok(None));
    let mut chunks = recv.read(false).unwrap();
    let mut read = 0;
    let end = loop {
        match chunks.next(7) {
            Ok(Some(chunk)) => {
                assert!(chunk.offset + chunk.bytes.len() as u64 <= 40);
                read += chunk.bytes.len();
            }
            end => break end,
        }
    };
    assert_eq!(read, 40);
    assert_eq!(end, Err(RESET));
    let _ = chunks.finalize();
}

/// The whole stream may be reliable; flow control still accounts for all of it
#[test]
fn whole_stream_reliable() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream_with_msg(&mut pair, client_ch);
    pair.client_send(client_ch, s)
        .reset_at(ERROR, MSG.len() as u64)
        .unwrap();
    pair.drive();
    let (data, end, final_size) = server_read_all(&mut pair, server_ch, s);
    assert_eq!(data, MSG);
    assert_eq!(end, Err(RESET));
    assert_eq!(final_size, Some(MSG.len() as u64));
    pair.drive();
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
    // No `Finished` event for a stream that was reset
    while let Some(event) = pair.client_conn_mut(client_ch).poll() {
        assert!(
            !matches!(event, Event::Stream(StreamEvent::Finished { .. })),
            "{event:?}"
        );
    }
}

/// Segment data that records when quinn drops it, as an application that ties resources to the
/// buffers it writes would
struct Tracked(Arc<AtomicBool>, Vec<u8>);

impl AsRef<[u8]> for Tracked {
    fn as_ref(&self) -> &[u8] {
        &self.1
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn tracked(len: usize) -> (Bytes, Arc<AtomicBool>) {
    let dropped = Arc::new(AtomicBool::new(false));
    let bytes = Bytes::from_owner(Tracked(dropped.clone(), vec![0xCD; len]));
    (bytes, dropped)
}

/// Chunks with reliable data are kept until acknowledged, the others are dropped at once
#[test]
fn reset_at_releases_abandoned_chunks() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    const HEADER: usize = 16;
    const BODY: usize = 4000;
    const RELIABLE_SIZE: usize = HEADER + 100;
    let (header, header_dropped) = tracked(HEADER);
    let (first, first_dropped) = tracked(BODY);
    let (second, second_dropped) = tracked(BODY);
    let s = pair.client_streams(client_ch).open(Dir::Uni).unwrap();
    let written = pair
        .client_send(client_ch, s)
        .write_chunks(&mut [header, first, second])
        .unwrap();
    assert_eq!(written.bytes, HEADER + 2 * BODY);

    pair.client_send(client_ch, s)
        .reset_at(ERROR, RELIABLE_SIZE as u64)
        .unwrap();
    assert!(second_dropped.load(Ordering::Relaxed));
    assert!(!first_dropped.load(Ordering::Relaxed));
    assert!(!header_dropped.load(Ordering::Relaxed));

    pair.drive();
    let (data, end, _) = server_read_all(&mut pair, server_ch, s);
    assert_eq!(data.len(), RELIABLE_SIZE);
    assert_eq!(
        end,
        Err(ReadError::Reset {
            error_code: ERROR,
            final_size: (HEADER + 2 * BODY) as u64
        })
    );
    pair.drive();
    assert!(first_dropped.load(Ordering::Relaxed));
    assert!(header_dropped.load(Ordering::Relaxed));
}

/// Losing every packet keeps the reliable data and the reset alive until both get through
#[test]
fn reset_at_survives_loss() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let s = client_stream_with_msg(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, 60).unwrap();
    // The first flight is lost
    pair.drive_client();
    pair.server.inbound.clear();
    pair.drive();

    let (data, end, final_size) = server_read_all(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..60]);
    assert_eq!(end, Err(RESET));
    assert_eq!(final_size, Some(MSG.len() as u64));
    pair.drive();
    assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
}

/// Closing the connection while reliable data is in flight ends the reset quietly
///
/// The reliable data stays with the connection until the connection itself is dropped.
#[test]
fn close_during_reset_at() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch) = connect();
    let (chunk, dropped) = tracked(MSG.len());
    let s = pair.client_streams(client_ch).open(Dir::Uni).unwrap();
    pair.client_send(client_ch, s)
        .write_chunks(&mut [chunk])
        .unwrap();
    pair.client_send(client_ch, s).reset_at(ERROR, 60).unwrap();
    // The reliable data and the reset are lost
    pair.drive_client();
    pair.server.inbound.clear();

    pair.client
        .connections
        .get_mut(&client_ch)
        .unwrap()
        .close(pair.time, VarInt(7), Bytes::new());
    pair.drive();
    assert_matches!(
        pair.server_conn_mut(server_ch).poll(),
        Some(Event::ConnectionLost { .. })
    );
    assert_eq!(
        pair.server_conn_mut(server_ch)
            .stats()
            .frame_rx
            .reset_stream_at,
        0,
        "the reset never got through"
    );
    assert!(!dropped.load(Ordering::Relaxed));
    pair.client.connections.remove(&client_ch);
    assert!(dropped.load(Ordering::Relaxed));
}

/// RESET_STREAM_AT may be sent in 0-RTT to a server remembered to support it
#[test]
fn reset_at_in_0rtt() {
    let _guard = subscribe();
    let mut pair = Pair::default();
    pair.server.handle_incoming = Box::new(validate_incoming);
    let config = client_config();
    let client_ch = pair.begin_connect(config.clone());
    pair.drive();
    pair.server.assert_accept();
    pair.client
        .connections
        .get_mut(&client_ch)
        .unwrap()
        .close(pair.time, VarInt(0), [][..].into());
    pair.drive();

    pair.client.addr = SocketAddr::new(
        Ipv6Addr::LOCALHOST.into(),
        CLIENT_PORTS.lock().unwrap().next().unwrap(),
    );
    let client_ch = pair.begin_connect(config);
    assert!(pair.client_conn_mut(client_ch).has_0rtt());
    let s = client_stream_with_msg(&mut pair, client_ch);
    pair.client_send(client_ch, s).reset_at(ERROR, 60).unwrap();
    pair.drive();
    assert!(pair.client_conn_mut(client_ch).accepted_0rtt());

    let server_ch = pair.server.assert_accept();
    let (data, end, _) = server_read_all(&mut pair, server_ch, s);
    assert_eq!(data, MSG[..60]);
    assert_eq!(end, Err(RESET));
}
