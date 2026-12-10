#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

extern crate proto;
use proto::fuzzing::{ConnectionState, ResetStream, Retransmits, StreamsState};
use proto::{Dir, Side, StreamId, VarInt};
use proto::{RecvStream, SendStream, Streams};

#[derive(Arbitrary, Debug)]
struct StreamParams {
    side: Side,
    // Every stream the peer may open is set up front. More than a few hundred of them would only
    // slow each run down.
    max_remote_uni: u8,
    max_remote_bi: u8,
    send_window: u16,
    receive_window: u16,
    stream_receive_window: u16,
    dir: Dir,
    /// What the peer allows us: a number of streams, and an amount of data
    peer_limits: Option<(u16, u16)>,
    /// Whether the peer accepts RESET_STREAM_AT
    peer_reset_stream_at: bool,
}

#[derive(Arbitrary, Debug)]
enum Operation {
    Open,
    Accept(Dir),
    Finish(StreamId),
    ReceivedStopSending(StreamId, VarInt),
    ReceivedReset(ResetStream),
    Reset(StreamId),
    Write(StreamId, u8),
    ResetAt(StreamId, u16),
    ReceivedStream {
        id: StreamId,
        offset: u16,
        len: u8,
        fin: bool,
    },
    Read {
        id: StreamId,
        ordered: bool,
        max_len: u8,
    },
    Stop(StreamId),
}

fuzz_target!(|input: (StreamParams, Vec<Operation>)| {
    let (params, operations) = input;
    let (mut pending, conn_state) = (Retransmits::default(), ConnectionState::Established);
    let mut state = StreamsState::new(
        params.side,
        params.max_remote_uni.into(),
        params.max_remote_bi.into(),
        params.send_window.into(),
        params.receive_window.into(),
        params.stream_receive_window.into(),
    );
    if let Some((streams, data)) = params.peer_limits {
        state.set_peer_limits(streams, data, params.peer_reset_stream_at);
    }

    for operation in operations {
        match operation {
            Operation::Open => {
                Streams::new(&mut state, &conn_state).open(params.dir);
            }
            Operation::Accept(dir) => {
                Streams::new(&mut state, &conn_state).accept(dir);
            }
            Operation::Finish(id) => {
                let _ = SendStream::new(id, &mut state, &mut pending, &conn_state).finish();
            }
            Operation::ReceivedStopSending(sid, err_code) => {
                Streams::new(&mut state, &conn_state)
                    .state()
                    .received_stop_sending(sid, err_code);
            }
            Operation::ReceivedReset(rs) => {
                let _ = Streams::new(&mut state, &conn_state)
                    .state()
                    .received_reset(rs);
            }
            Operation::Reset(id) => {
                let _ =
                    SendStream::new(id, &mut state, &mut pending, &conn_state).reset(0u32.into());
            }
            Operation::Write(id, len) => {
                let _ = SendStream::new(id, &mut state, &mut pending, &conn_state)
                    .write(&[0; u8::MAX as usize][..len.into()]);
            }
            Operation::ResetAt(id, reliable_size) => {
                let _ = SendStream::new(id, &mut state, &mut pending, &conn_state)
                    .reset_at(0u32.into(), reliable_size.into());
            }
            Operation::ReceivedStream {
                id,
                offset,
                len,
                fin,
            } => {
                let data = vec![0; len.into()].into();
                let _ = state.received_stream(id, offset.into(), fin, data);
            }
            Operation::Read {
                id,
                ordered,
                max_len,
            } => {
                let mut stream = RecvStream::new(id, &mut state, &mut pending);
                if let Ok(mut chunks) = stream.read(ordered) {
                    // A length of zero would never make progress
                    while let Ok(Some(_)) = chunks.next(usize::from(max_len) + 1) {}
                    let _ = chunks.finalize();
                };
            }
            Operation::Stop(id) => {
                let _ = RecvStream::new(id, &mut state, &mut pending).stop(0u32.into());
            }
        }
    }
});
