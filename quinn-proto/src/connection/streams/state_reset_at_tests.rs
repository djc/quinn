//! Adversarial unit tests of reliable stream resets (draft-ietf-quic-reliable-stream-reset-11):
//! both kinds of reset in either order, resets around a FIN, flow control, a send-only stream and
//! STOP_SENDING after a reliable reset

use bytes::Bytes;

use super::*;
use crate::{
    Chunk, ReadError, RecvStream, SendStream, TransportErrorCode, connection::State as ConnState,
    connection::Streams,
};

const MSG: &[u8] = b"hello world";
const FINAL_SIZE: u64 = MSG.len() as u64;
const ERROR: VarInt = VarInt(7);
const OTHER_ERROR: VarInt = VarInt(8);
const RESET: ReadError = ReadError::Reset {
    error_code: ERROR,
    final_size: FINAL_SIZE,
};

fn new_client() -> StreamsState {
    StreamsState::new(
        Side::Client,
        128u32.into(),
        128u32.into(),
        1024 * 1024,
        (1024 * 1024u32).into(),
        (1024 * 1024u32).into(),
    )
}

/// The first unidirectional stream the server opens towards the client
fn id() -> StreamId {
    StreamId::new(Side::Server, Dir::Uni, 0)
}

fn reset(error_code: VarInt, final_size: u64, reliable_size: Option<u64>) -> frame::ResetStream {
    frame::ResetStream {
        id: id(),
        error_code,
        final_offset: VarInt(final_size),
        reliable_size: reliable_size.map(VarInt),
    }
}

fn stream(offset: u64, end: u64, fin: bool) -> frame::Stream {
    frame::Stream {
        id: id(),
        offset,
        fin,
        data: Bytes::from_static(&MSG[offset as usize..end as usize]),
    }
}

/// Read the stream until it blocks or ends, returning the data and how reading stopped
fn read(state: &mut StreamsState, ordered: bool) -> (Vec<u8>, Result<Option<Chunk>, ReadError>) {
    let mut pending = Retransmits::default();
    let mut recv = RecvStream {
        id: id(),
        state,
        pending: &mut pending,
    };
    let mut chunks = recv.read(ordered).unwrap();
    let mut data = Vec::new();
    let end = loop {
        match chunks.next(usize::MAX) {
            Ok(Some(chunk)) => data.extend_from_slice(&chunk.bytes),
            end => break end,
        }
    };
    let _ = chunks.finalize();
    (data, end)
}

#[test]
fn reset_stream_after_reset_at() {
    // Same error code: nothing stays reliable
    let mut client = new_client();
    let _ = client.received(stream(0, 3, false), 3).unwrap();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, Some(5)))
        .unwrap();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, None))
        .unwrap();
    let (data, end) = read(&mut client, true);
    assert!(data.is_empty(), "data was abandoned before it was read");
    assert_eq!(end, Err(RESET));

    // Another error code is a stream state error
    let mut client = new_client();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, Some(5)))
        .unwrap();
    assert_eq!(
        client
            .received_reset(reset(OTHER_ERROR, FINAL_SIZE, None))
            .unwrap_err()
            .code,
        TransportErrorCode::STREAM_STATE_ERROR
    );
}

#[test]
fn reset_at_after_reset_stream() {
    // A reliable size can't grow back from zero
    let mut client = new_client();
    let _ = client
        .received(stream(0, FINAL_SIZE, false), MSG.len())
        .unwrap();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, None))
        .unwrap();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, Some(5)))
        .unwrap();
    let (data, end) = read(&mut client, true);
    assert!(data.is_empty());
    assert_eq!(end, Err(RESET));

    // Another error code is a stream state error, also once nothing is reliable any more
    let mut client = new_client();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, None))
        .unwrap();
    assert_eq!(
        client
            .received_reset(reset(OTHER_ERROR, FINAL_SIZE, Some(5)))
            .unwrap_err()
            .code,
        TransportErrorCode::STREAM_STATE_ERROR
    );
}

#[test]
fn reset_at_whole_stream() {
    let mut client = new_client();
    let initial_max = client.local_max_data;
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, Some(FINAL_SIZE)))
        .unwrap();
    assert_eq!(client.data_recvd, FINAL_SIZE, "final size counts at once");
    assert_eq!(
        client.local_max_data, initial_max,
        "nothing was read, so nothing is credited"
    );
    let _ = client
        .received(stream(0, FINAL_SIZE, false), MSG.len())
        .unwrap();
    assert_eq!(client.data_recvd, FINAL_SIZE, "data isn't counted twice");
    let (data, end) = read(&mut client, true);
    assert_eq!(data, MSG);
    assert_eq!(end, Err(RESET));
    assert_eq!(client.local_max_data - initial_max, FINAL_SIZE);
}

#[test]
fn reset_at_after_fin() {
    let mut client = new_client();
    let _ = client
        .received(stream(0, FINAL_SIZE, true), MSG.len())
        .unwrap();
    assert_eq!(
        client
            .received_reset(reset(ERROR, FINAL_SIZE - 1, Some(5)))
            .unwrap_err()
            .code,
        TransportErrorCode::FINAL_SIZE_ERROR
    );

    let mut client = new_client();
    let _ = client
        .received(stream(0, FINAL_SIZE, true), MSG.len())
        .unwrap();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, Some(5)))
        .unwrap();
    let (data, end) = read(&mut client, false);
    assert_eq!(data, MSG[..5]);
    assert_eq!(end, Err(RESET));
}

#[test]
fn fin_after_reset_at() {
    let mut client = new_client();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, Some(5)))
        .unwrap();
    assert_eq!(
        client
            .received(stream(0, FINAL_SIZE - 1, true), MSG.len() - 1)
            .unwrap_err()
            .code,
        TransportErrorCode::FINAL_SIZE_ERROR
    );

    let mut client = new_client();
    let _ = client
        .received_reset(reset(ERROR, FINAL_SIZE, Some(5)))
        .unwrap();
    let _ = client
        .received(stream(0, FINAL_SIZE, true), MSG.len())
        .unwrap();
    let (data, end) = read(&mut client, true);
    assert_eq!(data, MSG[..5]);
    assert_eq!(end, Err(RESET));
}

#[test]
fn reset_at_flow_control() {
    let mut client = StreamsState::new(
        Side::Client,
        128u32.into(),
        128u32.into(),
        1024 * 1024,
        (1024 * 1024u32).into(),
        8u32.into(),
    );
    assert_eq!(
        client
            .received_reset(reset(ERROR, FINAL_SIZE, Some(5)))
            .unwrap_err()
            .code,
        TransportErrorCode::FLOW_CONTROL_ERROR
    );
}

#[test]
fn reset_at_on_send_only_stream() {
    let mut client = new_client();
    let frame = frame::ResetStream {
        id: StreamId::new(Side::Client, Dir::Uni, 0),
        ..reset(ERROR, FINAL_SIZE, Some(5))
    };
    assert_eq!(
        client.received_reset(frame).unwrap_err().code,
        TransportErrorCode::STREAM_STATE_ERROR
    );
}

#[test]
fn stop_sending_after_reset_at() {
    let mut server = StreamsState::new(
        Side::Server,
        128u32.into(),
        128u32.into(),
        1024 * 1024,
        (1024 * 1024u32).into(),
        (1024 * 1024u32).into(),
    );
    server.set_params(&TransportParameters {
        initial_max_streams_uni: 1u32.into(),
        initial_max_data: 64u32.into(),
        initial_max_stream_data_uni: 64u32.into(),
        reset_stream_at: true,
        ..TransportParameters::default()
    });
    let (mut pending, state) = (Retransmits::default(), ConnState::Established);
    let id = Streams {
        state: &mut server,
        conn_state: &state,
    }
    .open(Dir::Uni)
    .unwrap();
    let mut send = SendStream {
        id,
        state: &mut server,
        pending: &mut pending,
        conn_state: &state,
    };
    send.write(MSG).unwrap();
    send.reset_at(ERROR, 5).unwrap();
    assert_eq!(send.stopped(), Ok(None));

    server.received_stop_sending(id, OTHER_ERROR);
    let send = SendStream {
        id,
        state: &mut server,
        pending: &mut pending,
        conn_state: &state,
    };
    assert_eq!(send.stopped(), Ok(Some(OTHER_ERROR)));
    // The reset keeps its reliable size: shrinking it is up to the application
    let sent = server.write_stream_frames(&mut Vec::new(), 128, false);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].offsets, 0..5);
}
