use std::{
    collections::{VecDeque, hash_map},
    convert::TryFrom,
    mem,
};

use bytes::BufMut;
use rustc_hash::FxHashMap;
use tracing::{debug, trace};

use super::{
    PendingStreamsQueue, Recv, Retransmits, Send, SendState, ShouldTransmit, StreamEvent,
    StreamHalf, ThinRetransmits,
};
use crate::{
    Dir, MAX_STREAM_COUNT, Side, StreamId, TransportError, VarInt,
    coding::BufMutExt,
    connection::stats::FrameStats,
    frame::{self, FrameStruct, StreamMetaVec},
    transport_parameters::TransportParameters,
};

/// Wrapper around `Recv` that facilitates reusing `Recv` instances
#[derive(Debug)]
pub(super) enum StreamRecv {
    /// A `Recv` that is ready to be opened
    Free(Box<Recv>),
    /// A `Recv` that has been opened
    Open(Box<Recv>),
}

impl StreamRecv {
    /// Returns a reference to the inner `Recv` if the stream is open
    pub(super) fn as_open_recv(&self) -> Option<&Recv> {
        match self {
            Self::Open(r) => Some(r),
            _ => None,
        }
    }

    // Returns a mutable reference to the inner `Recv` if the stream is open
    pub(super) fn as_open_recv_mut(&mut self) -> Option<&mut Recv> {
        match self {
            Self::Open(r) => Some(r),
            _ => None,
        }
    }

    // Returns the inner `Recv`
    pub(super) fn into_inner(self) -> Box<Recv> {
        match self {
            Self::Free(r) | Self::Open(r) => r,
        }
    }

    // Reinitialize the stream so the inner `Recv` can be reused
    pub(super) fn free(self, initial_max_data: u64) -> Self {
        match self {
            Self::Free(_) => unreachable!("Self::Free on reinit()"),
            Self::Open(mut recv) => {
                recv.reinit(initial_max_data);
                Self::Free(recv)
            }
        }
    }
}

#[allow(unreachable_pub)] // fuzzing only
pub struct StreamsState {
    pub(super) side: Side,
    // Set of streams that are currently open, or could be immediately opened by the peer
    pub(super) send: FxHashMap<StreamId, Option<Box<Send>>>,
    pub(super) recv: FxHashMap<StreamId, Option<StreamRecv>>,
    pub(super) free_recv: Vec<StreamRecv>,
    pub(super) next: [u64; 2],
    /// Maximum number of locally-initiated streams that may be opened over the lifetime of the
    /// connection so far, per direction
    pub(super) max: [u64; 2],
    /// Maximum number of remotely-initiated streams that may be opened over the lifetime of the
    /// connection so far, per direction
    pub(super) max_remote: [u64; 2],
    /// Value of `max_remote` most recently transmitted to the peer in a `MAX_STREAMS` frame
    sent_max_remote: [u64; 2],
    /// Number of streams that we've given the peer permission to open and which aren't fully closed
    pub(super) allocated_remote_count: [u64; 2],
    /// Size of the desired stream flow control window. May be smaller than `allocated_remote_count`
    /// due to `set_max_concurrent` calls.
    max_concurrent_remote_count: [u64; 2],
    /// Whether `max_concurrent_remote_count` has ever changed
    flow_control_adjusted: bool,
    /// Lowest remotely-initiated stream index that haven't actually been opened by the peer
    pub(super) next_remote: [u64; 2],
    /// Whether the remote endpoint has opened any streams the application doesn't know about yet,
    /// per directionality
    opened: [bool; 2],
    // Next to report to the application, once opened
    pub(super) next_reported_remote: [u64; 2],
    /// Number of outbound streams
    ///
    /// This differs from `self.send.len()` in that it does not include streams that the peer is
    /// permitted to open but which have not yet been opened.
    pub(super) send_streams: usize,
    /// Streams with outgoing data queued, sorted by priority
    pub(super) pending: PendingStreamsQueue,

    events: VecDeque<StreamEvent>,
    /// Streams blocked on connection-level flow control or stream window space
    ///
    /// Streams are only added to this list when a write fails.
    pub(super) connection_blocked: Vec<StreamId>,
    /// Connection-level flow control budget dictated by the peer
    pub(super) max_data: u64,
    /// The initial receive window
    receive_window: u64,
    /// Limit on incoming data, which is transmitted through `MAX_DATA` frames
    local_max_data: u64,
    /// The last value of `MAX_DATA` which had been queued for transmission in
    /// an outgoing `MAX_DATA` frame
    sent_max_data: VarInt,
    /// Sum of current offsets of all send streams.
    pub(super) data_sent: u64,
    /// Sum of end offsets of all receive streams. Includes gaps, so it's an upper bound.
    data_recvd: u64,
    /// Total quantity of outgoing data retained in send buffers, including acknowledged data
    pub(super) buffered_data: u64,
    /// Configured upper bound for `buffered_data`.
    ///
    /// Note this may be less than `buffered_data` if the user has set a new value.
    pub(super) send_window: u64,
    /// Configured upper bound for how much unacked data the peer can send us per stream
    pub(super) stream_receive_window: u64,

    // Pertinent state from the TransportParameters supplied by the peer
    initial_max_stream_data_uni: VarInt,
    initial_max_stream_data_bidi_local: VarInt,
    initial_max_stream_data_bidi_remote: VarInt,
    /// Whether the peer accepts RESET_STREAM_AT frames
    pub(super) peer_reset_stream_at: bool,

    /// The shrink to be applied to local_max_data when receive_window is shrunk
    receive_window_shrink_debt: u64,
    /// Whether the locally-initiated stream limit has been hit, per direction
    pub(super) streams_blocked: [bool; 2],
    /// Value of `max_data` for which a `DATA_BLOCKED` frame was most recently queued
    ///
    /// A new frame is only queued once the peer has raised the limit.
    pub(super) data_blocked_limit: Option<u64>,
}

impl StreamsState {
    #[allow(unreachable_pub)] // fuzzing only
    pub fn new(
        side: Side,
        max_remote_uni: VarInt,
        max_remote_bi: VarInt,
        send_window: u64,
        receive_window: VarInt,
        stream_receive_window: VarInt,
    ) -> Self {
        Self {
            side,
            send: FxHashMap::default(),
            recv: FxHashMap::default(),
            free_recv: Vec::new(),
            next: [0, 0],
            max: [0, 0],
            max_remote: [max_remote_bi.into(), max_remote_uni.into()],
            sent_max_remote: [max_remote_bi.into(), max_remote_uni.into()],
            allocated_remote_count: [max_remote_bi.into(), max_remote_uni.into()],
            max_concurrent_remote_count: [max_remote_bi.into(), max_remote_uni.into()],
            flow_control_adjusted: false,
            next_remote: [0, 0],
            opened: [false, false],
            next_reported_remote: [0, 0],
            send_streams: 0,
            pending: PendingStreamsQueue::new(),
            events: VecDeque::new(),
            connection_blocked: Vec::new(),
            max_data: 0,
            receive_window: receive_window.into(),
            local_max_data: receive_window.into(),
            sent_max_data: receive_window,
            data_sent: 0,
            data_recvd: 0,
            buffered_data: 0,
            send_window,
            stream_receive_window: stream_receive_window.into(),
            initial_max_stream_data_uni: 0u32.into(),
            initial_max_stream_data_bidi_local: 0u32.into(),
            initial_max_stream_data_bidi_remote: 0u32.into(),
            peer_reset_stream_at: false,
            receive_window_shrink_debt: 0,
            streams_blocked: [false, false],
            data_blocked_limit: None,
        }
    }

    pub(crate) fn set_params(&mut self, params: &TransportParameters) {
        self.initial_max_stream_data_uni = params.initial_max_stream_data_uni;
        self.initial_max_stream_data_bidi_local = params.initial_max_stream_data_bidi_local;
        self.initial_max_stream_data_bidi_remote = params.initial_max_stream_data_bidi_remote;
        self.peer_reset_stream_at = params.reset_stream_at;
        self.max[Dir::Bi as usize] = params.initial_max_streams_bidi.into();
        self.max[Dir::Uni as usize] = params.initial_max_streams_uni.into();
        self.received_max_data(params.initial_max_data);
        for (&id, slot) in self.send.iter_mut() {
            if id.initiator() != self.side
                && id.dir() == Dir::Bi
                && let Some(s) = slot.as_mut()
            {
                s.max_data = params.initial_max_stream_data_bidi_local.into();
            }
        }
    }

    /// Act as if the peer had sent transport parameters that allow us `streams` streams in each
    /// direction and `data` bytes on the connection and on every stream
    #[cfg(fuzzing)]
    pub fn set_peer_limits(&mut self, streams: u16, data: u16, reset_stream_at: bool) {
        self.set_params(&TransportParameters {
            initial_max_streams_bidi: streams.into(),
            initial_max_streams_uni: streams.into(),
            initial_max_data: data.into(),
            initial_max_stream_data_bidi_local: data.into(),
            initial_max_stream_data_bidi_remote: data.into(),
            initial_max_stream_data_uni: data.into(),
            reset_stream_at,
            ..TransportParameters::default()
        });
    }

    /// Process an incoming STREAM frame carrying `data`
    #[cfg(fuzzing)]
    pub fn received_stream(
        &mut self,
        id: StreamId,
        offset: u64,
        fin: bool,
        data: bytes::Bytes,
    ) -> Result<ShouldTransmit, TransportError> {
        let payload_len = data.len();
        let frame = frame::Stream {
            id,
            offset,
            fin,
            data,
        };
        self.received(frame, payload_len)
    }

    /// Ensure we have space for at least a full flow control window of remotely-initiated streams
    /// to be open, and notify the peer if the window has moved
    fn ensure_remote_streams(&mut self, dir: Dir) {
        let new_count = self.max_concurrent_remote_count[dir as usize]
            .saturating_sub(self.allocated_remote_count[dir as usize]);
        self.allocated_remote_count[dir as usize] += new_count;
        self.max_remote[dir as usize] += new_count;
    }

    pub(crate) fn zero_rtt_rejected(&mut self) {
        // Revert to initial state for outgoing streams
        for dir in Dir::iter() {
            for i in 0..self.next[dir as usize] {
                // We don't bother calling `stream_freed` here because we explicitly reset affected
                // counters below.
                let id = StreamId::new(self.side, dir, i);
                self.send.remove(&id).unwrap();
                if let Dir::Bi = dir {
                    self.recv.remove(&id).unwrap();
                }
            }
            self.next[dir as usize] = 0;

            // If 0-RTT was rejected, any flow control frames we sent were lost.
            if self.flow_control_adjusted {
                // Conservative approximation of whatever we sent in transport parameters
                self.sent_max_remote[dir as usize] = 0;
            }
        }

        self.pending.clear();
        self.send_streams = 0;
        self.data_sent = 0;
        self.buffered_data = 0;
        self.connection_blocked.clear();
        self.data_blocked_limit = None;
    }

    /// Process incoming stream frame
    ///
    /// If successful, returns whether a `MAX_DATA` frame needs to be transmitted
    pub(crate) fn received(
        &mut self,
        frame: frame::Stream,
        payload_len: usize,
    ) -> Result<ShouldTransmit, TransportError> {
        let id = frame.id;
        self.validate_receive_id(id).inspect_err(|_| {
            debug!("received illegal STREAM frame");
        })?;

        self.insert_remote(id);

        let Some(rs) = self
            .recv
            .get_mut(&id)
            .map(|opt| get_or_insert_recv(opt, self.stream_receive_window))
        else {
            trace!("dropping frame for closed stream");
            return Ok(ShouldTransmit(false));
        };

        if !rs.is_receiving() {
            trace!("dropping frame for finished stream");
            return Ok(ShouldTransmit(false));
        }

        let (new_bytes, closed) =
            rs.ingest(frame, payload_len, self.data_recvd, self.local_max_data)?;
        self.data_recvd = self.data_recvd.saturating_add(new_bytes);

        if !rs.stopped {
            self.events.push_back(StreamEvent::Readable { id });
            return Ok(ShouldTransmit(false));
        }

        // Stopped streams become closed instantly on FIN, so check whether we need to clean up
        if closed {
            let rs = self.recv.remove(&id).flatten().unwrap();
            self.stream_recv_freed(id, rs);
        }

        // We don't buffer data on stopped streams, so issue flow control credit immediately
        Ok(self.add_read_credits(new_bytes))
    }

    /// Process incoming RESET_STREAM or RESET_STREAM_AT frame
    ///
    /// If successful, returns whether a `MAX_DATA` frame needs to be transmitted
    #[allow(unreachable_pub)] // fuzzing only
    pub fn received_reset(
        &mut self,
        frame: frame::ResetStream,
    ) -> Result<ShouldTransmit, TransportError> {
        let frame::ResetStream {
            id,
            error_code,
            final_offset,
            reliable_size,
        } = frame;
        self.validate_receive_id(id).inspect_err(|_| {
            debug!("received illegal RESET_STREAM frame");
        })?;
        if reliable_size.is_some_and(|size| size > final_offset) {
            // Frame decoding rejects this already. Flow control accounting relies on it.
            return Err(TransportError::FRAME_ENCODING_ERROR(
                "reliable size exceeds final size",
            ));
        }

        self.insert_remote(id);

        let Some(rs) = self
            .recv
            .get_mut(&id)
            .map(|opt| get_or_insert_recv(opt, self.stream_receive_window))
        else {
            trace!("received RESET_STREAM on closed stream");
            return Ok(ShouldTransmit(false));
        };

        // State transition
        let was_reset = rs.state.is_reset();
        let Some(abandoned) = rs.reset(
            error_code,
            final_offset,
            reliable_size,
            self.data_recvd,
            self.local_max_data,
        )?
        else {
            // Redundant reset
            return Ok(ShouldTransmit(false));
        };
        if was_reset {
            // The reliable size shrank, which may unblock a reader and discard unread data
            self.events.push_back(StreamEvent::Readable { id });
            return Ok(self.add_read_credits(abandoned));
        }
        let bytes_read = rs.assembler.bytes_read();
        let stopped = rs.stopped;
        let end = rs.end;
        // Stopped streams have already returned read credits up to their highest offset. Otherwise,
        // unread data before the reliable size will still be delivered: it stays subject to flow
        // control, so that the receive window keeps bounding the data buffered for the
        // application, and is credited as it is read.
        let credited = if stopped {
            end
        } else {
            bytes_read + rs.unread_before_truncation()
        };
        if stopped {
            // Stopped streams should be disposed immediately on reset
            let rs = self.recv.remove(&id).flatten().unwrap();
            self.stream_recv_freed(id, rs);
        } else {
            self.events.push_back(StreamEvent::Readable { id });
        }

        // Update connection-level flow control. `end` and `credited` never exceed the final size,
        // so this won't underflow.
        self.data_recvd = self
            .data_recvd
            .saturating_add(u64::from(final_offset) - end);
        Ok(if credited != final_offset.into_inner() {
            self.add_read_credits(u64::from(final_offset) - credited)
        } else {
            ShouldTransmit(false)
        })
    }

    /// Process incoming `STOP_SENDING` frame
    #[allow(unreachable_pub)] // fuzzing only
    pub fn received_stop_sending(&mut self, id: StreamId, error_code: VarInt) {
        self.insert_remote(id);

        let max_send_data = self.max_send_data(id);
        let Some(stream_opt) = self.send.get_mut(&id) else {
            return;
        };
        let stream = stream_opt.get_or_insert_with(|| Send::new(max_send_data));

        if stream.try_stop(error_code) {
            self.events
                .push_back(StreamEvent::Stopped { id, error_code });
        }
    }

    /// Handle acknowledgement of a RESET_STREAM or RESET_STREAM_AT frame
    ///
    /// `reliable_size` is that of the acknowledged RESET_STREAM_AT frame.
    pub(crate) fn reset_acked(&mut self, id: StreamId, reliable_size: Option<u64>) {
        match self.send.entry(id) {
            hash_map::Entry::Vacant(_) => {}
            hash_map::Entry::Occupied(mut e) => {
                let Some(stream) = e.get_mut().as_mut() else {
                    return;
                };
                match &mut stream.state {
                    SendState::ResetSent => {}
                    SendState::ResetAtSent {
                        reliable_size: sent_reliable_size,
                        reset_acked,
                        ..
                    } => {
                        if reliable_size != Some(*sent_reliable_size) {
                            // A later RESET_STREAM_AT shrank the reliable size, and the peer may
                            // not have received it yet
                            return;
                        }
                        *reset_acked = true;
                        if !stream.pending.is_fully_acked() {
                            // Data before the reliable size is still in flight
                            return;
                        }
                    }
                    _ => return,
                }
                e.remove_entry();
                self.stream_freed(id, StreamHalf::Send);
            }
        }
    }

    /// Whether any stream data is queued, regardless of control frames
    pub(crate) fn can_send_stream_data(&self) -> bool {
        // Reset streams may linger in the pending stream list, but will never produce stream frames,
        // and RESET_STREAM_AT may leave nothing to send
        self.pending.iter().any(|stream| {
            self.send
                .get(&stream.id)
                .and_then(|s| s.as_ref())
                .is_some_and(|s| s.produces_stream_frames())
        })
    }

    /// Whether MAX_STREAM_DATA frames could be sent for stream `id`
    pub(crate) fn can_send_flow_control(&self, id: StreamId) -> bool {
        self.recv
            .get(&id)
            .and_then(|s| s.as_ref())
            .and_then(|s| s.as_open_recv())
            .is_some_and(|s| s.can_send_flow_control())
    }

    /// Whether a `DATA_BLOCKED` frame could be sent
    pub(crate) fn can_send_data_blocked(&self) -> bool {
        self.data_blocked_limit == Some(self.max_data)
    }

    /// Limit to send in a `STREAM_DATA_BLOCKED` frame for stream `id`, if one could be sent
    ///
    /// `None` if the stream is no longer writable, was stopped by the peer, or the peer has raised
    /// the limit since the frame was queued.
    pub(crate) fn stream_data_blocked_limit(&self, id: StreamId) -> Option<u64> {
        let stream = self.send.get(&id)?.as_ref()?;
        stream.data_blocked_limit.filter(|&limit| {
            stream.is_writable() && stream.stop_reason.is_none() && limit == stream.max_data
        })
    }

    pub(in crate::connection) fn write_control_frames(
        &mut self,
        buf: &mut Vec<u8>,
        pending: &mut Retransmits,
        retransmits: &mut ThinRetransmits,
        stats: &mut FrameStats,
        max_size: usize,
    ) {
        // RESET_STREAM
        while buf.len() + frame::ResetStream::SIZE_BOUND < max_size {
            let Some((id, error_code, _)) = pending.reset_stream.pop() else {
                break;
            };
            let Some(stream) = self.send.get_mut(&id).and_then(|s| s.as_mut()) else {
                continue;
            };
            trace!(stream = %id, "RESET_STREAM");
            // Retransmissions carry the latest reliable size
            let (final_offset, reliable_size) = match stream.state {
                SendState::ResetAtSent {
                    final_size,
                    reliable_size,
                    ..
                } => (final_size, Some(reliable_size)),
                _ => (stream.offset(), None),
            };
            retransmits
                .get_or_create()
                .reset_stream
                .push((id, error_code, reliable_size));
            frame::ResetStream {
                id,
                error_code,
                final_offset: VarInt::try_from(final_offset).expect("impossibly large offset"),
                reliable_size: reliable_size
                    .map(|x| VarInt::try_from(x).expect("impossibly large offset")),
            }
            .encode(buf);
            match reliable_size {
                Some(_) => stats.reset_stream_at += 1,
                None => stats.reset_stream += 1,
            }
        }

        // STOP_SENDING
        while buf.len() + frame::StopSending::SIZE_BOUND < max_size {
            let Some(frame) = pending.stop_sending.pop() else {
                break;
            };
            // We may need to transmit STOP_SENDING even for streams whose state we have discarded,
            // because we are able to discard local state for stopped streams immediately upon
            // receiving FIN, even if the peer still has arbitrarily large amounts of data to
            // (re)transmit due to loss or unconventional sending strategy. We could fine-tune this
            // a little by dropping the frame if we specifically know the stream's been reset by the
            // peer, but we discard that information as soon as the application consumes it, so it
            // can't be relied upon regardless.
            trace!(stream = %frame.id, "STOP_SENDING");
            frame.encode(buf);
            retransmits.get_or_create().stop_sending.push(frame);
            stats.stop_sending += 1;
        }

        // MAX_DATA
        if pending.max_data && buf.len() + 9 < max_size {
            pending.max_data = false;

            // `local_max_data` can grow bigger than `VarInt`.
            // For transmission inside QUIC frames we need to clamp it to the
            // maximum allowed `VarInt` size.
            let max = VarInt::try_from(self.local_max_data).unwrap_or(VarInt::MAX);

            trace!(value = max.into_inner(), "MAX_DATA");
            if max > self.sent_max_data {
                // Record that a `MAX_DATA` announcing a certain window was sent. This will
                // suppress enqueuing further `MAX_DATA` frames unless either the previous
                // transmission was not acknowledged or the window further increased.
                self.sent_max_data = max;
            }

            retransmits.get_or_create().max_data = true;
            buf.write(frame::FrameType::MAX_DATA);
            buf.write(max);
            stats.max_data += 1;
        }

        // MAX_STREAM_DATA
        while buf.len() + 17 < max_size {
            let Some(&id) = pending.max_stream_data.iter().next() else {
                break;
            };
            pending.max_stream_data.remove(&id);
            let Some(rs) = self
                .recv
                .get_mut(&id)
                .and_then(|s| s.as_mut())
                .and_then(|s| s.as_open_recv_mut())
            else {
                continue;
            };
            if !rs.can_send_flow_control() {
                continue;
            }
            retransmits.get_or_create().max_stream_data.insert(id);

            let (max, _) = rs.max_stream_data();
            rs.record_sent_max_stream_data(max);

            trace!(stream = %id, max = max, "MAX_STREAM_DATA");
            buf.write(frame::FrameType::MAX_STREAM_DATA);
            buf.write(id);
            buf.write_var(max);
            stats.max_stream_data += 1;
        }

        // MAX_STREAMS
        for dir in Dir::iter() {
            if !pending.max_stream_id[dir as usize] || buf.len() + 9 >= max_size {
                continue;
            }

            pending.max_stream_id[dir as usize] = false;
            retransmits.get_or_create().max_stream_id[dir as usize] = true;
            self.sent_max_remote[dir as usize] = self.max_remote[dir as usize];
            trace!(
                value = self.max_remote[dir as usize],
                "MAX_STREAMS ({:?})", dir
            );
            buf.write(match dir {
                Dir::Uni => frame::FrameType::MAX_STREAMS_UNI,
                Dir::Bi => frame::FrameType::MAX_STREAMS_BIDI,
            });
            buf.write_var(self.max_remote[dir as usize]);
            match dir {
                Dir::Uni => stats.max_streams_uni += 1,
                Dir::Bi => stats.max_streams_bidi += 1,
            }
        }

        // STREAMS_BLOCKED
        for dir in Dir::iter() {
            if self.streams_blocked[dir as usize] {
                pending.streams_blocked[dir as usize] = true;
                self.streams_blocked[dir as usize] = false;
            }

            if !pending.streams_blocked[dir as usize] || buf.len() + 9 >= max_size {
                continue;
            }

            pending.streams_blocked[dir as usize] = false;
            retransmits.get_or_create().streams_blocked[dir as usize] = true;
            let limit = self.max[dir as usize];
            trace!(limit, "STREAMS_BLOCKED ({:?})", dir);
            buf.write(match dir {
                Dir::Uni => frame::FrameType::STREAMS_BLOCKED_UNI,
                Dir::Bi => frame::FrameType::STREAMS_BLOCKED_BIDI,
            });
            buf.write_var(limit);
            match dir {
                Dir::Uni => stats.streams_blocked_uni += 1,
                Dir::Bi => stats.streams_blocked_bidi += 1,
            }
        }

        // DATA_BLOCKED
        if pending.data_blocked && buf.len() + 9 < max_size {
            pending.data_blocked = false;
            // The peer may have raised the limit since the frame was queued
            if self.can_send_data_blocked() {
                retransmits.get_or_create().data_blocked = true;
                trace!(limit = self.max_data, "DATA_BLOCKED");
                buf.write(frame::FrameType::DATA_BLOCKED);
                buf.write_var(self.max_data);
                stats.data_blocked += 1;
            }
        }

        // STREAM_DATA_BLOCKED
        while buf.len() + 17 < max_size {
            let Some(&id) = pending.stream_data_blocked.iter().next() else {
                break;
            };
            pending.stream_data_blocked.remove(&id);
            let Some(limit) = self.stream_data_blocked_limit(id) else {
                continue;
            };
            retransmits.get_or_create().stream_data_blocked.insert(id);

            trace!(stream = %id, limit, "STREAM_DATA_BLOCKED");
            buf.write(frame::FrameType::STREAM_DATA_BLOCKED);
            buf.write(id);
            buf.write_var(limit);
            stats.stream_data_blocked += 1;
        }
    }

    pub(crate) fn write_stream_frames(
        &mut self,
        buf: &mut Vec<u8>,
        max_buf_size: usize,
        fair: bool,
    ) -> StreamMetaVec {
        let mut stream_frames = StreamMetaVec::new();
        while buf.len() + frame::Stream::SIZE_BOUND < max_buf_size {
            if max_buf_size
                .checked_sub(buf.len() + frame::Stream::SIZE_BOUND)
                .is_none()
            {
                break;
            }

            // Pop the stream of the highest priority that currently has pending data
            // If the stream still has some pending data left after writing, it will be reinserted, otherwise not
            let Some(stream) = self.pending.pop() else {
                break;
            };

            let id = stream.id;

            let Some(stream) = self.send.get_mut(&id).and_then(|s| s.as_mut()) else {
                // Stream was reset with pending data and the reset was acknowledged
                continue;
            };

            // Reset streams aren't removed from the pending list and still exist while the peer
            // hasn't acknowledged the reset, but should not generate STREAM frames, so we need to
            // check for them explicitly. RESET_STREAM_AT may likewise leave nothing to send.
            if !stream.produces_stream_frames() {
                continue;
            }

            // Now that we know the `StreamId`, we can better account for how many bytes
            // are required to encode it.
            let max_buf_size = max_buf_size - buf.len() - 1 - VarInt::size(id.into());
            let (offsets, encode_length) = stream.pending.poll_transmit(max_buf_size);
            let fin = offsets.end == stream.pending.offset()
                && matches!(stream.state, SendState::DataSent { .. });
            if fin {
                stream.fin_pending = false;
            }

            if stream.is_pending() {
                // If the stream still has pending data, reinsert it, possibly with an updated priority value
                // Fairness with other streams is achieved by implementing round-robin scheduling,
                // so that the other streams will have a chance to write data
                // before we touch this stream again.
                if fair {
                    self.pending.push_pending(id, stream.priority);
                } else {
                    self.pending.reinsert_pending(id, stream.priority);
                }
            }

            let meta = frame::StreamMeta { id, offsets, fin };
            trace!(id = %meta.id, off = meta.offsets.start, len = meta.offsets.end - meta.offsets.start, fin = meta.fin, "STREAM");
            meta.encode(encode_length, buf);

            // The range might not be retrievable in a single `get` if it is
            // stored in noncontiguous fashion. Therefore this loop iterates
            // until the range is fully copied into the frame.
            let mut offsets = meta.offsets.clone();
            while offsets.start != offsets.end {
                let data = stream.pending.get(offsets.clone());
                offsets.start += data.len() as u64;
                buf.put_slice(data);
            }
            stream_frames.push(meta);
        }

        stream_frames
    }

    pub(crate) fn received_ack_of(&mut self, frame: frame::StreamMeta) {
        let mut entry = match self.send.entry(frame.id) {
            hash_map::Entry::Vacant(_) => return,
            hash_map::Entry::Occupied(e) => e,
        };

        let Some(stream) = entry.get_mut().as_mut() else {
            // Because we only call this after sending data on this stream,
            // this closure should be unreachable. If we did somehow screw that up,
            // then we might hit an underflow below with unpredictable effects down
            // the line. Best to short-circuit.
            return;
        };

        if stream.is_reset() {
            // We account for outstanding data on reset streams at time of reset
            return;
        }
        let id = frame.id;
        let buffered = stream.pending.buffered();
        let finished = stream.ack(frame);
        self.buffered_data -= buffered - stream.pending.buffered();
        if !finished {
            // The stream is unfinished or may still need retransmits
            return;
        }

        // Streams reset by RESET_STREAM_AT are freed here too, once their reliable data is
        // acknowledged, but they didn't finish. `ResetSent` streams returned early above.
        let reliably_reset = matches!(stream.state, SendState::ResetAtSent { .. });
        entry.remove_entry();
        self.stream_freed(id, StreamHalf::Send);
        if !reliably_reset {
            self.events.push_back(StreamEvent::Finished { id });
        }
    }

    pub(crate) fn retransmit(&mut self, frame: frame::StreamMeta) {
        let Some(stream) = self.send.get_mut(&frame.id).and_then(|s| s.as_mut()) else {
            // Loss of data on a closed stream is a noop
            return;
        };
        if stream.is_reset() {
            return;
        }
        if !stream.is_pending() {
            self.pending.push_pending(frame.id, stream.priority);
        }
        // A FIN sent before RESET_STREAM_AT is superseded by the reset
        stream.fin_pending |= frame.fin && matches!(stream.state, SendState::DataSent { .. });
        stream.pending.retransmit(frame.offsets);
    }

    pub(crate) fn retransmit_all_for_0rtt(&mut self) {
        for dir in Dir::iter() {
            for index in 0..self.next[dir as usize] {
                let id = StreamId::new(Side::Client, dir, index);
                let Some(stream) = self.send.get_mut(&id).and_then(|s| s.as_mut()) else {
                    continue;
                };
                if stream.pending.is_fully_acked() && !stream.fin_pending {
                    // Stream data can't be acked in 0-RTT, so we must not have sent anything on
                    // this stream
                    continue;
                }
                if !stream.is_pending() {
                    self.pending.push_pending(id, stream.priority);
                }
                stream.pending.retransmit_all_for_0rtt();
            }
        }
    }

    pub(crate) fn received_max_streams(
        &mut self,
        dir: Dir,
        count: u64,
    ) -> Result<(), TransportError> {
        if count > MAX_STREAM_COUNT {
            return Err(TransportError::FRAME_ENCODING_ERROR(
                "unrepresentable stream limit",
            ));
        }

        let current = &mut self.max[dir as usize];
        if count > *current {
            *current = count;
            self.streams_blocked[dir as usize] = false;
            self.events.push_back(StreamEvent::Available { dir });
        }

        Ok(())
    }

    /// Handle increase to connection-level flow control limit
    pub(crate) fn received_max_data(&mut self, n: VarInt) {
        self.max_data = self.max_data.max(n.into());
    }

    pub(crate) fn received_max_stream_data(
        &mut self,
        id: StreamId,
        offset: u64,
    ) -> Result<(), TransportError> {
        if id.initiator() != self.side && id.dir() == Dir::Uni {
            debug!("got MAX_STREAM_DATA on recv-only {}", id);
            return Err(TransportError::STREAM_STATE_ERROR(
                "MAX_STREAM_DATA on recv-only stream",
            ));
        }
        if id.dir() == Dir::Bi {
            // Ensure we don't implicitly open more streams than permitted
            self.validate_receive_id(id).inspect_err(|_| {
                debug!("received illegal MAX_STREAM_DATA frame");
            })?;
        }

        self.insert_remote(id);

        let write_limit = self.write_limit();
        let max_send_data = self.max_send_data(id);
        if let Some(ss_opt) = self.send.get_mut(&id) {
            let ss = ss_opt.get_or_insert_with(|| Send::new(max_send_data));
            if ss.increase_max_data(offset) {
                if write_limit > 0 {
                    self.events.push_back(StreamEvent::Writable { id });
                } else if !ss.connection_blocked {
                    // The stream is still blocked on the connection flow control
                    // window. In order to get unblocked when the window relaxes
                    // it needs to be in the connection blocked list.
                    ss.connection_blocked = true;
                    self.connection_blocked.push(id);
                }
            }
        } else if id.initiator() == self.side && self.is_local_unopened(id) {
            debug!("got MAX_STREAM_DATA on unopened {}", id);
            return Err(TransportError::STREAM_STATE_ERROR(
                "MAX_STREAM_DATA on unopened stream",
            ));
        }

        Ok(())
    }

    /// Returns the maximum amount of data this is allowed to be written on the connection
    pub(crate) fn write_limit(&self) -> u64 {
        (self.max_data - self.data_sent)
            // `send_window` can be set after construction to something *less* than `buffered_data`
            .min(self.send_window.saturating_sub(self.buffered_data))
    }

    /// Yield stream events
    pub(crate) fn poll(&mut self) -> Option<StreamEvent> {
        if let Some(dir) = Dir::iter().find(|&i| mem::replace(&mut self.opened[i as usize], false))
        {
            return Some(StreamEvent::Opened { dir });
        }

        if self.write_limit() > 0 {
            while let Some(id) = self.connection_blocked.pop() {
                let Some(stream) = self.send.get_mut(&id).and_then(|s| s.as_mut()) else {
                    continue;
                };

                debug_assert!(stream.connection_blocked);
                stream.connection_blocked = false;

                // If it's no longer sensible to write to a stream (even to detect an error) then don't
                // report it.
                if stream.is_writable() && stream.max_data > stream.offset() {
                    return Some(StreamEvent::Writable { id });
                }
            }
        }

        self.events.pop_front()
    }

    /// Queues MAX_STREAM_ID frames in `pending` if needed
    ///
    /// Returns whether any frames were queued.
    pub(crate) fn queue_max_stream_id(&mut self, pending: &mut Retransmits) -> bool {
        let mut queued = false;
        for dir in Dir::iter() {
            let diff = self.max_remote[dir as usize] - self.sent_max_remote[dir as usize];
            // To reduce traffic, only announce updates if at least 1/8 of the flow control window
            // has been consumed.
            if diff > self.max_concurrent_remote_count[dir as usize] / 8 {
                pending.max_stream_id[dir as usize] = true;
                queued = true;
            }
        }
        queued
    }

    /// Check for errors entailed by the peer's use of `id` as a send stream
    fn validate_receive_id(&mut self, id: StreamId) -> Result<(), TransportError> {
        if self.side == id.initiator() {
            match id.dir() {
                Dir::Uni => {
                    return Err(TransportError::STREAM_STATE_ERROR(
                        "illegal operation on send-only stream",
                    ));
                }
                Dir::Bi if id.index() >= self.next[Dir::Bi as usize] => {
                    return Err(TransportError::STREAM_STATE_ERROR(
                        "operation on unopened stream",
                    ));
                }
                Dir::Bi => {}
            };
        } else {
            let limit = self.max_remote[id.dir() as usize];
            if id.index() >= limit {
                return Err(TransportError::STREAM_LIMIT_ERROR(""));
            }
        }
        Ok(())
    }

    /// Whether a locally initiated stream has never been open
    pub(crate) fn is_local_unopened(&self, id: StreamId) -> bool {
        id.index() >= self.next[id.dir() as usize]
    }

    pub(crate) fn set_max_concurrent(&mut self, dir: Dir, count: VarInt) {
        self.flow_control_adjusted = true;
        self.max_concurrent_remote_count[dir as usize] = count.into();
        self.ensure_remote_streams(dir);
    }

    pub(crate) fn max_concurrent(&self, dir: Dir) -> u64 {
        self.allocated_remote_count[dir as usize]
    }

    pub(crate) fn set_send_window(&mut self, send_window: u64) {
        self.send_window = send_window;
    }

    /// Set the receive_window and returns whether the receive_window has been
    /// expanded or shrunk: true if expanded, false if shrunk.
    pub(crate) fn set_receive_window(&mut self, receive_window: VarInt) -> bool {
        let receive_window = receive_window.into();
        let mut expanded = false;
        if receive_window > self.receive_window {
            self.local_max_data = self
                .local_max_data
                .saturating_add(receive_window - self.receive_window);
            expanded = true;
        } else {
            let diff = self.receive_window - receive_window;
            self.receive_window_shrink_debt = self.receive_window_shrink_debt.saturating_add(diff);
        }
        self.receive_window = receive_window;
        expanded
    }

    /// Allocate state for a locally-initiated stream
    pub(super) fn insert_local(&mut self, id: StreamId) {
        debug_assert_eq!(id.initiator(), self.side);
        assert!(self.send.insert(id, None).is_none());
        if id.dir() == Dir::Bi {
            let recv = self.free_recv.pop();
            assert!(self.recv.insert(id, recv).is_none());
        }
    }

    /// Allocate state for remotely-initiated streams up to and including `id`
    ///
    /// A frame for index N implicitly opens `0..N`, so the skipped indices need slots too.
    fn insert_remote(&mut self, id: StreamId) {
        let dir_idx = id.dir() as usize;

        if id.initiator() == self.side
            // STREAM/RESET_STREAM/MAX_STREAM_DATA enforce this in `validate_receive_id`, but
            // STOP_SENDING does not
            || id.index() >= self.max_remote[dir_idx]
            || id.index() < self.next_remote[dir_idx]
        {
            return;
        }

        for i in self.next_remote[dir_idx]..=id.index() {
            let tid = StreamId::new(!self.side, id.dir(), i);
            let recv = self.free_recv.pop();
            assert!(self.recv.insert(tid, recv).is_none());
            if id.dir() == Dir::Bi {
                assert!(self.send.insert(tid, None).is_none());
            }
        }
        self.next_remote[dir_idx] = id.index() + 1;
        self.opened[dir_idx] = true;
    }

    /// Adds credits to the connection flow control window
    ///
    /// Returns whether a `MAX_DATA` frame should be enqueued as soon as possible.
    /// This will only be the case if the window update would is significant
    /// enough. As soon as a window update with a `MAX_DATA` frame has been
    /// queued, the [`Recv::record_sent_max_stream_data`] function should be called to
    /// suppress sending further updates until the window increases significantly
    /// again.
    pub(super) fn add_read_credits(&mut self, credits: u64) -> ShouldTransmit {
        if credits > self.receive_window_shrink_debt {
            let net_credits = credits - self.receive_window_shrink_debt;
            self.local_max_data = self.local_max_data.saturating_add(net_credits);
            self.receive_window_shrink_debt = 0;
        } else {
            self.receive_window_shrink_debt -= credits;
        }

        if self.local_max_data > VarInt::MAX.into_inner() {
            return ShouldTransmit(false);
        }

        // Only announce a window update if it's significant enough
        // to make it worthwhile sending a MAX_DATA frame.
        // We use a fraction of the configured connection receive window to make
        // the decision, to accommodate for connection using bigger windows requiring
        // less updates.
        let diff = self.local_max_data - self.sent_max_data.into_inner();
        ShouldTransmit(diff >= (self.receive_window / 8))
    }

    /// Update counters for removal of a stream
    pub(super) fn stream_freed(&mut self, id: StreamId, half: StreamHalf) {
        if id.initiator() != self.side {
            let fully_free = id.dir() == Dir::Uni
                || match half {
                    StreamHalf::Send => !self.recv.contains_key(&id),
                    StreamHalf::Recv => !self.send.contains_key(&id),
                };
            if fully_free {
                self.allocated_remote_count[id.dir() as usize] -= 1;
                self.ensure_remote_streams(id.dir());
            }
        }
        if half == StreamHalf::Send {
            self.send_streams -= 1;
        }
    }

    pub(super) fn stream_recv_freed(&mut self, id: StreamId, recv: StreamRecv) {
        self.free_recv.push(recv.free(self.stream_receive_window));
        self.stream_freed(id, StreamHalf::Recv);
    }

    pub(super) fn max_send_data(&self, id: StreamId) -> VarInt {
        let remote = self.side != id.initiator();
        match id.dir() {
            Dir::Uni => self.initial_max_stream_data_uni,
            // Remote/local appear reversed here because the transport parameters are named from
            // the perspective of the peer.
            Dir::Bi if remote => self.initial_max_stream_data_bidi_local,
            Dir::Bi => self.initial_max_stream_data_bidi_remote,
        }
    }
}

#[inline]
pub(super) fn get_or_insert_recv(opt: &mut Option<StreamRecv>, initial_max_data: u64) -> &mut Recv {
    *opt = opt.take().map(|s| match s {
        StreamRecv::Free(recv) => StreamRecv::Open(recv),
        s => s,
    });
    opt.get_or_insert_with(|| StreamRecv::Open(Recv::new(initial_max_data)))
        .as_open_recv_mut()
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ReadableError, RecvStream, ResetAtError, SendStream, TransportErrorCode, WriteError,
        connection::State as ConnState, connection::Streams,
    };
    use bytes::Bytes;
    use std::ops::Range;

    fn make(side: Side) -> StreamsState {
        StreamsState::new(
            side,
            128u32.into(),
            128u32.into(),
            1024 * 1024,
            (1024 * 1024u32).into(),
            (1024 * 1024u32).into(),
        )
    }

    #[test]
    fn send_window_retains_selectively_acked_data() {
        let mut server = make(Side::Server);
        server.send_window = 24;
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 1000u32.into(),
            initial_max_stream_data_uni: 1000u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let id = Streams {
            state: &mut server,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();
        SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        }
        .write(&[42; 24])
        .unwrap();
        let send = server.send.get_mut(&id).unwrap().as_mut().unwrap();
        assert_eq!(send.pending.poll_transmit(16).0, 0..16);
        assert_eq!(send.pending.poll_transmit(16).0, 16..23);
        assert_eq!(send.pending.poll_transmit(16).0, 23..24);

        server.received_ack_of(frame::StreamMeta {
            id,
            offsets: 16..23,
            fin: false,
        });
        assert_eq!(
            server.write_limit(),
            0,
            "acknowledged suffix still occupies storage"
        );
        server.received_ack_of(frame::StreamMeta {
            id,
            offsets: 0..16,
            fin: false,
        });
        assert_eq!(
            server.write_limit(),
            0,
            "partial prefix keeps the original Bytes allocation"
        );
        server.received_ack_of(frame::StreamMeta {
            id,
            offsets: 23..24,
            fin: false,
        });
        assert_eq!(server.write_limit(), 24);
        SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        }
        .write(&[7; 24])
        .unwrap();
        assert_eq!(server.write_limit(), 0);
    }

    #[test]
    fn reset_releases_retained_send_storage() {
        let mut server = make(Side::Server);
        server.send_window = 24;
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 1000u32.into(),
            initial_max_stream_data_uni: 1000u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let id = Streams {
            state: &mut server,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();
        SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        }
        .write(&[42; 24])
        .unwrap();
        let send = server.send.get_mut(&id).unwrap().as_mut().unwrap();
        send.pending.poll_transmit(16);
        send.pending.poll_transmit(16);
        server.received_ack_of(frame::StreamMeta {
            id,
            offsets: 16..23,
            fin: false,
        });
        SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        }
        .reset(0u32.into())
        .unwrap();

        let send = server.send.get_mut(&id).unwrap().as_mut().unwrap();
        assert!(
            send.pending.is_fully_acked(),
            "reset must release the abandoned allocation"
        );
        assert_eq!(
            send.offset(),
            24,
            "RESET_STREAM must retain its final offset"
        );
        assert_eq!(server.write_limit(), 24);
        server.retransmit(frame::StreamMeta {
            id,
            offsets: 0..16,
            fin: false,
        });
        server.received_ack_of(frame::StreamMeta {
            id,
            offsets: 0..16,
            fin: false,
        });
        assert!(!server.send[&id].as_ref().unwrap().is_pending());
        assert_eq!(server.write_limit(), 24);
    }

    #[test]
    fn trivial_flow_control() {
        let mut client = StreamsState::new(
            Side::Client,
            1u32.into(),
            1u32.into(),
            1024 * 1024,
            (1024 * 1024u32).into(),
            (1024 * 1024u32).into(),
        );
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        const MESSAGE_SIZE: usize = 2048;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[0; MESSAGE_SIZE]),
                    },
                    2048
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 2048);
        assert_eq!(client.local_max_data - initial_max, 0);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(MESSAGE_SIZE).unwrap().unwrap().bytes.len(),
            MESSAGE_SIZE
        );
        assert!(chunks.next(0).unwrap().is_none());
        let should_transmit = chunks.finalize();
        assert!(should_transmit.0);
        assert!(pending.max_stream_id[Dir::Uni as usize]);
        assert_eq!(client.local_max_data - initial_max, MESSAGE_SIZE as u64);
    }

    #[test]
    fn reset_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 2048]),
                    },
                    2048
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 2048);
        assert_eq!(client.local_max_data - initial_max, 0);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        let mut chunks = recv.read(true).unwrap();
        chunks.next(1024).unwrap();
        let _ = chunks.finalize();
        assert_eq!(client.local_max_data - initial_max, 1024);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                    reliable_size: None,
                })
                .unwrap(),
            ShouldTransmit(false)
        );

        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);

        // Ensure reading after a reset doesn't issue redundant credit
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(1024).unwrap_err(),
            crate::ReadError::Reset {
                error_code: 0u32.into(),
                final_size: 4096,
            }
        );
        let _ = chunks.finalize();
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);
    }

    #[test]
    fn reset_after_empty_frame_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 4096,
                        fin: false,
                        data: Bytes::from_static(&[0; 0]),
                    },
                    0
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 0);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                    reliable_size: None,
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);
    }

    #[test]
    fn duplicate_reset_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                    reliable_size: None,
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                    reliable_size: None,
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
    }

    #[test]
    fn duplicate_reset_with_used_receive_window() {
        let mut client = StreamsState::new(
            Side::Client,
            128u32.into(),
            128u32.into(),
            1024 * 1024,
            100u32.into(),
            (1024 * 1024u32).into(),
        );
        let reset = |final_offset: u32| frame::ResetStream {
            id: StreamId::new(Side::Server, Dir::Uni, 0),
            error_code: 0u32.into(),
            final_offset: final_offset.into(),
            reliable_size: None,
        };
        // The stream is reset before any of its data arrives. Its final size counts against the
        // receive window, and is credited back at once, as none of it will be read.
        let _ = client.received_reset(reset(60)).unwrap();
        assert_eq!(client.data_recvd, 60);
        assert_eq!(client.local_max_data, 160);

        // Another stream uses most of the window
        let _ = client
            .received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 1),
                    offset: 0,
                    fin: false,
                    data: Bytes::from_static(&[0; 80]),
                },
                80,
            )
            .unwrap();
        assert_eq!(client.data_recvd, 140);

        // The same reset again, as loss recovery sends it, consumes nothing: the window doesn't
        // need room for its final size a second time
        assert_eq!(
            client.received_reset(reset(60)).unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 140);
        assert_eq!(client.local_max_data, 160);

        // A reset with another final size is still an error
        assert_eq!(
            client.received_reset(reset(61)).unwrap_err().code,
            TransportErrorCode::FINAL_SIZE_ERROR
        );
    }

    #[test]
    fn recv_stopped() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 32]),
                    },
                    32
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.local_max_data, initial_max);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        recv.stop(0u32.into()).unwrap();
        assert_eq!(recv.pending.stop_sending.len(), 1);
        assert!(!recv.pending.max_data);

        assert!(recv.stop(0u32.into()).is_err());
        assert_eq!(recv.read(true).err(), Some(ReadableError::ClosedStream));
        assert_eq!(recv.read(false).err(), Some(ReadableError::ClosedStream));

        assert_eq!(client.local_max_data - initial_max, 32);
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 32,
                        fin: true,
                        data: Bytes::from_static(&[0; 16]),
                    },
                    16
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.local_max_data - initial_max, 48);
        assert!(!client.recv.contains_key(&id));
    }

    #[test]
    fn stopped_reset() {
        for final_offset in [32u32, 48] {
            let mut client = make(Side::Client);
            let initial_max_data = client.local_max_data;
            let id = StreamId::new(Side::Server, Dir::Uni, 0);
            // Server opens stream
            assert_eq!(
                client
                    .received(
                        frame::Stream {
                            id,
                            offset: 0,
                            fin: false,
                            data: Bytes::from_static(&[0; 32])
                        },
                        32
                    )
                    .unwrap(),
                ShouldTransmit(false)
            );

            let mut pending = Retransmits::default();
            let mut recv = RecvStream {
                id,
                state: &mut client,
                pending: &mut pending,
            };

            recv.stop(0u32.into()).unwrap();
            assert_eq!(pending.stop_sending.len(), 1);
            assert!(!pending.max_data);
            assert_eq!(client.local_max_data, initial_max_data + 32);

            // Server complies
            let prev_max = client.max_remote[Dir::Uni as usize];
            assert_eq!(
                client
                    .received_reset(frame::ResetStream {
                        id,
                        error_code: 0u32.into(),
                        final_offset: final_offset.into(),
                        reliable_size: None,
                    })
                    .unwrap(),
                ShouldTransmit(false)
            );
            assert!(!client.recv.contains_key(&id), "stream state is freed");
            assert_eq!(client.max_remote[Dir::Uni as usize], prev_max + 1);
            assert_eq!(client.data_recvd, u64::from(final_offset));
            assert_eq!(
                client.local_max_data,
                initial_max_data + u64::from(final_offset)
            );
        }
    }

    #[test]
    fn send_stopped() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 42u32.into(),
            initial_max_stream_data_uni: 42u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let id = Streams {
            state: &mut server,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();

        let mut stream = SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };

        let error_code = 0u32.into();
        stream.state.received_stop_sending(id, error_code);
        assert!(
            stream
                .state
                .events
                .contains(&StreamEvent::Stopped { id, error_code })
        );
        stream.state.events.clear();

        assert_eq!(stream.write(&[]), Err(WriteError::Stopped(error_code)));

        stream.reset(0u32.into()).unwrap();
        assert_eq!(stream.write(&[]), Err(WriteError::ClosedStream));

        // A duplicate frame is a no-op
        stream.state.received_stop_sending(id, error_code);
        assert!(stream.state.events.is_empty());
    }

    #[test]
    fn final_offset_flow_control() {
        let mut client = make(Side::Client);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id: StreamId::new(Side::Server, Dir::Uni, 0),
                    error_code: 0u32.into(),
                    final_offset: VarInt::MAX,
                    reliable_size: None,
                })
                .unwrap_err()
                .code,
            TransportErrorCode::FLOW_CONTROL_ERROR
        );
    }

    #[test]
    fn stream_priority() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 10u32.into(),
            initial_max_stream_data_bidi_remote: 10u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id_high = streams.open(Dir::Bi).unwrap();
        let id_mid = streams.open(Dir::Bi).unwrap();
        let id_low = streams.open(Dir::Bi).unwrap();

        let mut mid = SendStream {
            id: id_mid,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        mid.write(b"mid").unwrap();

        let mut low = SendStream {
            id: id_low,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        low.set_priority(-1).unwrap();
        low.write(b"low").unwrap();

        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(1).unwrap();
        high.write(b"high").unwrap();

        let mut buf = Vec::with_capacity(40);
        let meta = server.write_stream_frames(&mut buf, 40, true);
        assert_eq!(meta[0].id, id_high);
        assert_eq!(meta[1].id, id_mid);
        assert_eq!(meta[2].id, id_low);

        assert!(!server.can_send_stream_data());
        assert_eq!(server.pending.len(), 0);
    }

    #[test]
    fn requeue_stream_priority() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 1000u32.into(),
            initial_max_stream_data_bidi_remote: 1000u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id_high = streams.open(Dir::Bi).unwrap();
        let id_mid = streams.open(Dir::Bi).unwrap();

        let mut mid = SendStream {
            id: id_mid,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        assert_eq!(mid.write(b"mid").unwrap(), 3);
        assert_eq!(server.pending.len(), 1);

        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(1).unwrap();
        assert_eq!(high.write(&[0; 200]).unwrap(), 200);
        assert_eq!(server.pending.len(), 2);

        // Requeue the high priority stream to lowest priority. The initial send
        // still uses high priority since it's queued that way. After that it will
        // switch to low priority
        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(-1).unwrap();

        let mut buf = Vec::with_capacity(1000);
        let meta = server.write_stream_frames(&mut buf, 40, true);
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].id, id_high);

        // After requeuing we should end up with 2 priorities - not 3
        assert_eq!(server.pending.len(), 2);

        // Send the remaining data. The initial mid priority one should go first now
        let meta = server.write_stream_frames(&mut buf, 1000, true);
        assert_eq!(meta.len(), 2);
        assert_eq!(meta[0].id, id_mid);
        assert_eq!(meta[1].id, id_high);

        assert!(!server.can_send_stream_data());
        assert_eq!(server.pending.len(), 0);
    }

    #[test]
    fn same_stream_priority() {
        for fair in [true, false] {
            let mut server = make(Side::Server);
            server.set_params(&TransportParameters {
                initial_max_streams_bidi: 3u32.into(),
                initial_max_data: 300u32.into(),
                initial_max_stream_data_bidi_remote: 300u32.into(),
                ..TransportParameters::default()
            });

            let (mut pending, state) = (Retransmits::default(), ConnState::Established);
            let mut streams = Streams {
                state: &mut server,
                conn_state: &state,
            };

            // a, b and c all have the same priority
            let id_a = streams.open(Dir::Bi).unwrap();
            let id_b = streams.open(Dir::Bi).unwrap();
            let id_c = streams.open(Dir::Bi).unwrap();

            let mut stream_a = SendStream {
                id: id_a,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            stream_a.write(&[b'a'; 100]).unwrap();

            let mut stream_b = SendStream {
                id: id_b,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            stream_b.write(&[b'b'; 100]).unwrap();

            let mut stream_c = SendStream {
                id: id_c,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            stream_c.write(&[b'c'; 100]).unwrap();

            let mut metas = vec![];
            let mut buf = Vec::with_capacity(1024);

            // loop until all the streams are written
            loop {
                let buf_len = buf.len();
                let meta = server.write_stream_frames(&mut buf, buf_len + 40, fair);
                if meta.is_empty() {
                    break;
                }
                metas.extend(meta);
            }

            assert!(!server.can_send_stream_data());
            assert_eq!(server.pending.len(), 0);

            let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
            if fair {
                // When fairness is enabled, if we run out of buffer space to write out a stream,
                // the stream is re-queued after all the streams with the same priority.
                assert_eq!(
                    stream_ids,
                    vec![id_a, id_b, id_c, id_a, id_b, id_c, id_a, id_b, id_c]
                );
            } else {
                // When fairness is disabled the stream is re-queued before all the other streams
                // with the same priority.
                assert_eq!(
                    stream_ids,
                    vec![id_a, id_a, id_a, id_b, id_b, id_b, id_c, id_c, id_c]
                );
            }
        }
    }

    #[test]
    fn unfair_priority_bump() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 300u32.into(),
            initial_max_stream_data_bidi_remote: 300u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        // a, and b have the same priority, c has higher priority
        let id_a = streams.open(Dir::Bi).unwrap();
        let id_b = streams.open(Dir::Bi).unwrap();
        let id_c = streams.open(Dir::Bi).unwrap();

        let mut stream_a = SendStream {
            id: id_a,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_a.write(&[b'a'; 100]).unwrap();

        let mut stream_b = SendStream {
            id: id_b,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_b.write(&[b'b'; 100]).unwrap();

        let mut metas = vec![];
        let mut buf = Vec::with_capacity(1024);

        // Write the first chunk of stream_a
        let buf_len = buf.len();
        let meta = server.write_stream_frames(&mut buf, buf_len + 40, false);
        assert!(!meta.is_empty());
        metas.extend(meta);

        // Queue stream_c which has higher priority
        let mut stream_c = SendStream {
            id: id_c,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_c.set_priority(1).unwrap();
        stream_c.write(&[b'b'; 100]).unwrap();

        // loop until all the streams are written
        loop {
            let buf_len = buf.len();
            let meta = server.write_stream_frames(&mut buf, buf_len + 40, false);
            if meta.is_empty() {
                break;
            }
            metas.extend(meta);
        }

        assert!(!server.can_send_stream_data());
        assert_eq!(server.pending.len(), 0);

        let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            stream_ids,
            // stream_c bumps stream_b but doesn't bump stream_a which had already been partly
            // written out
            vec![id_a, id_a, id_a, id_c, id_c, id_c, id_b, id_b, id_b]
        );
    }

    #[test]
    fn stop_finished() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        // Server finishes stream
        let _ = client
            .received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[0; 32]),
                },
                32,
            )
            .unwrap();
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();
        assert!(client.recv.get_mut(&id).is_none(), "stream is freed");
    }

    // Verify that a stream that's been reset doesn't cause the appearance of pending data
    #[test]
    fn reset_stream_cannot_send() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 42u32.into(),
            initial_max_stream_data_uni: 42u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id = streams.open(Dir::Uni).unwrap();
        let mut stream = SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream.write(b"hello").unwrap();
        stream.reset(0u32.into()).unwrap();

        assert_eq!(pending.reset_stream, &[(id, 0u32.into(), None)]);
        assert!(!server.can_send_stream_data());
    }

    /// Data written to RESET_STREAM_AT test streams
    const MSG: &[u8] = b"hello world";
    const FINAL_SIZE: u64 = MSG.len() as u64;
    /// Reliable size used by RESET_STREAM_AT tests, covering "hello"
    const RELIABLE_SIZE: u64 = 5;
    const ERROR: VarInt = VarInt(7);
    const OTHER_ERROR: VarInt = VarInt(8);
    /// How reading a RESET_STREAM_AT test stream ends
    const RESET: crate::ReadError = crate::ReadError::Reset {
        error_code: ERROR,
        final_size: FINAL_SIZE,
    };

    /// Open a stream to a peer that accepts RESET_STREAM_AT, and write `data` to it
    fn reset_at_sender(data: &[u8]) -> (StreamsState, StreamId, Retransmits) {
        let mut server = make(Side::Server);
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
        SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        }
        .write(data)
        .unwrap();
        (server, id, pending)
    }

    fn send_stream<'a>(
        state: &'a mut StreamsState,
        pending: &'a mut Retransmits,
        conn_state: &'a ConnState,
        id: StreamId,
    ) -> SendStream<'a> {
        SendStream {
            id,
            state,
            pending,
            conn_state,
        }
    }

    /// Write pending control frames, which must be a single RESET_STREAM_AT frame
    fn write_reset_at(
        server: &mut StreamsState,
        pending: &mut Retransmits,
        retransmits: &mut ThinRetransmits,
    ) -> frame::ResetStream {
        let mut buf = Vec::new();
        let mut stats = FrameStats::default();
        server.write_control_frames(&mut buf, pending, retransmits, &mut stats, 128);
        assert_eq!(stats.reset_stream_at, 1);
        let mut frames = frame::Iter::new(Bytes::from(buf)).unwrap();
        let frame = match frames.next().unwrap() {
            Ok(frame::Frame::ResetStream(frame)) => frame,
            x => panic!("unexpected frame {x:?}"),
        };
        assert_eq!(frame.final_offset, VarInt(FINAL_SIZE));
        frame
    }

    /// A RESET_STREAM_AT frame for a stream carrying `MSG`
    fn reset_at_frame(error_code: VarInt, reliable_size: u64) -> frame::ResetStream {
        frame::ResetStream {
            id: StreamId::new(Side::Server, Dir::Uni, 0),
            error_code,
            final_offset: VarInt(FINAL_SIZE),
            reliable_size: Some(VarInt(reliable_size)),
        }
    }

    fn msg(range: Range<u64>) -> &'static [u8] {
        &MSG[range.start as usize..range.end as usize]
    }

    /// Receive `range` of `MSG`
    fn receive_msg(client: &mut StreamsState, range: Range<u64>) {
        let data = msg(range.clone());
        let frame = frame::Stream {
            id: StreamId::new(Side::Server, Dir::Uni, 0),
            offset: range.start,
            fin: false,
            data: Bytes::from_static(data),
        };
        let _ = client.received(frame, data.len()).unwrap();
    }

    #[test]
    fn reset_at_retransmits_reliable_data_until_acked() {
        let (mut server, id, mut pending) = reset_at_sender(MSG);
        let state = ConnState::Established;
        send_stream(&mut server, &mut pending, &state, id)
            .reset_at(ERROR, RELIABLE_SIZE)
            .unwrap();
        assert_eq!(
            server.buffered_data, FINAL_SIZE,
            "the buffer with the reliable data is kept whole"
        );

        let mut retransmits = ThinRetransmits::default();
        let frame = write_reset_at(&mut server, &mut pending, &mut retransmits);
        assert_eq!(frame.reliable_size, Some(VarInt(RELIABLE_SIZE)));
        assert_eq!(
            retransmits.get().unwrap().reset_stream,
            &[(id, ERROR, Some(RELIABLE_SIZE))]
        );

        let sent = server.write_stream_frames(&mut Vec::new(), 128, false);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].offsets, 0..RELIABLE_SIZE);
        assert!(!sent[0].fin);
        assert!(!server.can_send_stream_data());

        server.reset_acked(id, Some(RELIABLE_SIZE));
        assert!(
            server.send.contains_key(&id),
            "reliable data is still unacknowledged"
        );
        server.retransmit(sent[0].clone());
        assert!(server.can_send_stream_data());
        let resent = server.write_stream_frames(&mut Vec::new(), 128, false);
        assert_eq!(resent[0].offsets, 0..RELIABLE_SIZE);
        server.received_ack_of(resent[0].clone());
        assert!(!server.send.contains_key(&id));
        assert_eq!(server.buffered_data, 0);
        assert!(server.poll().is_none(), "reset streams don't finish");
    }

    #[test]
    fn reset_at_ignores_abandoned_data() {
        let (mut server, id, mut pending) = reset_at_sender(MSG);
        let sent = server.write_stream_frames(&mut Vec::new(), 128, false);
        assert_eq!(sent[0].offsets, 0..FINAL_SIZE);
        let state = ConnState::Established;
        send_stream(&mut server, &mut pending, &state, id)
            .reset_at(ERROR, RELIABLE_SIZE)
            .unwrap();

        // Neither acknowledgement nor loss of data past the reliable size has any effect
        server.received_ack_of(frame::StreamMeta {
            id,
            offsets: RELIABLE_SIZE..FINAL_SIZE,
            fin: false,
        });
        server.retransmit(sent[0].clone());
        let resent = server.write_stream_frames(&mut Vec::new(), 128, false);
        assert_eq!(resent.len(), 1);
        assert_eq!(resent[0].offsets, 0..RELIABLE_SIZE);

        server.received_ack_of(resent[0].clone());
        assert!(server.send.contains_key(&id), "reset is unacknowledged");
        server.reset_acked(id, Some(RELIABLE_SIZE));
        assert!(!server.send.contains_key(&id));
    }

    #[test]
    fn reset_at_zero_sends_no_stream_data() {
        let (mut server, id, mut pending) = reset_at_sender(MSG);
        let state = ConnState::Established;
        send_stream(&mut server, &mut pending, &state, id)
            .reset_at(ERROR, 0)
            .unwrap();
        assert_eq!(server.buffered_data, 0);
        assert!(!server.can_send_stream_data());
        assert!(
            server
                .write_stream_frames(&mut Vec::new(), 128, false)
                .is_empty()
        );
    }

    #[test]
    fn reset_at_supersedes_fin() {
        let (mut server, id, mut pending) = reset_at_sender(MSG);
        let state = ConnState::Established;
        send_stream(&mut server, &mut pending, &state, id)
            .finish()
            .unwrap();
        let sent = server.write_stream_frames(&mut Vec::new(), 128, false);
        assert!(sent[0].fin);
        send_stream(&mut server, &mut pending, &state, id)
            .reset_at(ERROR, RELIABLE_SIZE)
            .unwrap();

        // The final size is carried by the reset, so a lost FIN is not retransmitted
        server.retransmit(sent[0].clone());
        let resent = server.write_stream_frames(&mut Vec::new(), 128, false);
        assert_eq!(resent[0].offsets, 0..RELIABLE_SIZE);
        assert!(!resent[0].fin);
        assert!(!server.can_send_stream_data());
    }

    #[test]
    fn reset_at_errors() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 64u32.into(),
            initial_max_stream_data_uni: 64u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let id = Streams {
            state: &mut server,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();
        assert_eq!(
            send_stream(&mut server, &mut pending, &state, id).reset_at(ERROR, 0),
            Err(ResetAtError::Unsupported)
        );

        let (mut server, id, mut pending) = reset_at_sender(MSG);
        let mut stream = send_stream(&mut server, &mut pending, &state, id);
        assert_eq!(
            stream.reset_at(ERROR, FINAL_SIZE + 1),
            Err(ResetAtError::ReliableSizeTooLarge)
        );
        stream.reset_at(ERROR, RELIABLE_SIZE).unwrap();
        assert_eq!(
            stream.reset_at(ERROR, RELIABLE_SIZE + 1),
            Err(ResetAtError::ReliableSizeTooLarge)
        );
        assert_eq!(
            stream.reset_at(OTHER_ERROR, 0),
            Err(ResetAtError::ErrorCodeChanged)
        );
        stream.reset(OTHER_ERROR).unwrap_err();
        assert_eq!(stream.reset_at(ERROR, RELIABLE_SIZE), Ok(()), "redundant");
        assert_eq!(server.buffered_data, FINAL_SIZE);

        let (mut server, id, mut pending) = reset_at_sender(MSG);
        let mut stream = send_stream(&mut server, &mut pending, &state, id);
        stream.reset(ERROR).unwrap();
        assert_eq!(stream.reset_at(ERROR, 0), Err(ResetAtError::ClosedStream));

        // A receive stream has no send half to reset
        let (mut server, _, mut pending) = reset_at_sender(MSG);
        let id = StreamId::new(Side::Client, Dir::Uni, 0);
        let frame = frame::Stream {
            id,
            offset: 0,
            fin: false,
            data: Bytes::from_static(MSG),
        };
        let _ = server.received(frame, MSG.len()).unwrap();
        assert_eq!(
            send_stream(&mut server, &mut pending, &state, id).reset_at(ERROR, 0),
            Err(ResetAtError::ClosedStream)
        );
    }

    #[test]
    fn reset_at_shrinks_reliable_size() {
        const SMALLER_SIZE: u64 = 2;
        let (mut server, id, mut pending) = reset_at_sender(MSG);
        let state = ConnState::Established;
        send_stream(&mut server, &mut pending, &state, id)
            .reset_at(ERROR, RELIABLE_SIZE)
            .unwrap();
        write_reset_at(&mut server, &mut pending, &mut ThinRetransmits::default());
        let sent = server.write_stream_frames(&mut Vec::new(), 128, false);
        assert_eq!(sent[0].offsets, 0..RELIABLE_SIZE);

        send_stream(&mut server, &mut pending, &state, id)
            .reset_at(ERROR, SMALLER_SIZE)
            .unwrap();
        assert_eq!(server.buffered_data, FINAL_SIZE);
        let frame = write_reset_at(&mut server, &mut pending, &mut ThinRetransmits::default());
        assert_eq!(frame.reliable_size, Some(VarInt(SMALLER_SIZE)));

        // Acknowledging the first frame doesn't mean the peer knows the smaller reliable size
        server.received_ack_of(sent[0].clone());
        assert_eq!(server.buffered_data, 0);
        server.reset_acked(id, Some(RELIABLE_SIZE));
        assert!(server.send.contains_key(&id));
        server.reset_acked(id, Some(SMALLER_SIZE));
        assert!(!server.send.contains_key(&id));
    }

    #[test]
    fn reset_after_reset_at_abandons_reliable_data() {
        let (mut server, id, mut pending) = reset_at_sender(MSG);
        let state = ConnState::Established;
        send_stream(&mut server, &mut pending, &state, id)
            .reset_at(ERROR, RELIABLE_SIZE)
            .unwrap();
        write_reset_at(&mut server, &mut pending, &mut ThinRetransmits::default());

        let mut stream = send_stream(&mut server, &mut pending, &state, id);
        stream.reset(ERROR).unwrap();
        stream.reset(ERROR).unwrap_err();
        assert_eq!(server.buffered_data, 0);
        assert!(!server.can_send_stream_data());

        // A RESET_STREAM_AT frame with a reliable size of zero stands in for RESET_STREAM
        let frame = write_reset_at(&mut server, &mut pending, &mut ThinRetransmits::default());
        assert_eq!(frame.reliable_size, Some(VarInt(0)));
        server.reset_acked(id, Some(RELIABLE_SIZE));
        assert!(server.send.contains_key(&id));
        server.reset_acked(id, Some(0));
        assert!(!server.send.contains_key(&id));
    }

    #[test]
    fn reset_at_releases_whole_buffers() {
        // Three buffers, as the application wrote them
        const BUFFER: u64 = 4;
        let mut server = make(Side::Server);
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
        let mut buffers = [
            Bytes::from_static(b"0123"),
            Bytes::from_static(b"4567"),
            Bytes::from_static(b"89ab"),
        ];
        send_stream(&mut server, &mut pending, &state, id)
            .write_chunks(&mut buffers)
            .unwrap();
        let sent = server.write_stream_frames(&mut Vec::new(), 128, false);
        assert_eq!(sent[0].offsets, 0..3 * BUFFER);
        assert_eq!(server.buffered_data, 3 * BUFFER);

        // A reliable size inside of the second buffer releases the third at once
        send_stream(&mut server, &mut pending, &state, id)
            .reset_at(ERROR, BUFFER + 2)
            .unwrap();
        assert_eq!(server.buffered_data, 2 * BUFFER);

        // The first buffer is released when its data is acknowledged, as usual
        let ack = |server: &mut StreamsState, offsets| {
            server.received_ack_of(frame::StreamMeta {
                id,
                offsets,
                fin: false,
            })
        };
        ack(&mut server, 0..BUFFER);
        assert_eq!(server.buffered_data, BUFFER);
        // The second is kept whole until all of its reliable data is acknowledged
        ack(&mut server, BUFFER..BUFFER + 1);
        assert_eq!(server.buffered_data, BUFFER);
        ack(&mut server, BUFFER + 1..BUFFER + 2);
        assert_eq!(server.buffered_data, 0);

        assert!(server.send.contains_key(&id), "reset is unacknowledged");
        server.reset_acked(id, Some(BUFFER + 2));
        assert!(!server.send.contains_key(&id));
    }

    #[test]
    fn reset_at_delivers_reliable_data_after_reordering() {
        const SPLIT: u64 = 3;
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        assert_eq!(client.data_recvd, FINAL_SIZE);
        // Only the abandoned data is credited right away
        assert_eq!(
            client.local_max_data - initial_max,
            FINAL_SIZE - RELIABLE_SIZE
        );

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(16), Err(crate::ReadError::Blocked));
        let _ = chunks.finalize();
        assert_eq!(recv.received_reset(), Ok(None));

        receive_msg(&mut client, SPLIT..RELIABLE_SIZE);
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(16), Err(crate::ReadError::Blocked));
        let _ = chunks.finalize();

        receive_msg(&mut client, 0..SPLIT);
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(16).unwrap().unwrap().bytes, msg(0..SPLIT));
        assert_eq!(
            chunks.next(16).unwrap().unwrap().bytes,
            msg(SPLIT..RELIABLE_SIZE)
        );
        assert_eq!(chunks.next(16), Err(RESET));
        let _ = chunks.finalize();

        // Reading the reliable data credited the rest of the stream, and nothing more
        assert_eq!(client.data_recvd, FINAL_SIZE);
        assert_eq!(client.local_max_data - initial_max, FINAL_SIZE);
    }

    #[test]
    fn reset_at_unordered_read_waits_for_reliable_data() {
        const SPLIT: u64 = 3;
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        receive_msg(&mut client, SPLIT..RELIABLE_SIZE);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(false).unwrap();
        assert_eq!(
            chunks.next(16).unwrap().unwrap().bytes,
            msg(SPLIT..RELIABLE_SIZE)
        );
        assert_eq!(chunks.next(16), Err(crate::ReadError::Blocked));
        let _ = chunks.finalize();

        receive_msg(&mut client, 0..SPLIT);
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(false).unwrap();
        assert_eq!(chunks.next(16).unwrap().unwrap().bytes, msg(0..SPLIT));
        assert_eq!(chunks.next(16), Err(RESET));
        let _ = chunks.finalize();
    }

    #[test]
    fn reset_at_discards_data_past_reliable_size() {
        for reset_first in [false, true] {
            let mut client = make(Side::Client);
            let id = StreamId::new(Side::Server, Dir::Uni, 0);
            let reset = reset_at_frame(ERROR, RELIABLE_SIZE);
            if reset_first {
                let _ = client.received_reset(reset).unwrap();
                receive_msg(&mut client, 0..FINAL_SIZE);
            } else {
                receive_msg(&mut client, 0..FINAL_SIZE);
                let _ = client.received_reset(reset).unwrap();
            }

            let mut pending = Retransmits::default();
            let mut recv = RecvStream {
                id,
                state: &mut client,
                pending: &mut pending,
            };
            let mut chunks = recv.read(true).unwrap();
            assert_eq!(
                chunks.next(usize::MAX).unwrap().unwrap().bytes,
                msg(0..RELIABLE_SIZE)
            );
            assert_eq!(chunks.next(usize::MAX), Err(RESET));
            let _ = chunks.finalize();
        }
    }

    #[test]
    fn reset_at_validation() {
        let mut client = make(Side::Client);
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        assert_eq!(
            client
                .received_reset(reset_at_frame(OTHER_ERROR, RELIABLE_SIZE - 1))
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_STATE_ERROR
        );
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    final_offset: VarInt(FINAL_SIZE - 1),
                    ..reset_at_frame(ERROR, RELIABLE_SIZE - 1)
                })
                .unwrap_err()
                .code,
            TransportErrorCode::FINAL_SIZE_ERROR
        );
    }

    #[test]
    fn reset_error_code_change_after_all_data_was_abandoned() {
        // A RESET_STREAM frame with the final size of `MSG`
        let reset_frame = |error_code| frame::ResetStream {
            reliable_size: None,
            ..reset_at_frame(error_code, 0)
        };
        let error_code = |result: Result<ShouldTransmit, TransportError>| result.unwrap_err().code;

        // RESET_STREAM_AT after RESET_STREAM
        let mut client = make(Side::Client);
        let _ = client.received_reset(reset_frame(ERROR)).unwrap();
        assert_eq!(
            error_code(client.received_reset(reset_at_frame(OTHER_ERROR, 0))),
            TransportErrorCode::STREAM_STATE_ERROR
        );

        // RESET_STREAM after RESET_STREAM_AT with a reliable size of zero
        let mut client = make(Side::Client);
        let _ = client.received_reset(reset_at_frame(ERROR, 0)).unwrap();
        assert_eq!(
            error_code(client.received_reset(reset_frame(OTHER_ERROR))),
            TransportErrorCode::STREAM_STATE_ERROR
        );

        // RESET_STREAM after a RESET_STREAM that followed RESET_STREAM_AT
        let mut client = make(Side::Client);
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        let _ = client.received_reset(reset_frame(ERROR)).unwrap();
        assert_eq!(
            error_code(client.received_reset(reset_frame(OTHER_ERROR))),
            TransportErrorCode::STREAM_STATE_ERROR
        );

        // Repeated RESET_STREAM frames are not compared, as without the extension
        let mut client = make(Side::Client);
        let _ = client.received_reset(reset_frame(ERROR)).unwrap();
        let _ = client.received_reset(reset_frame(OTHER_ERROR)).unwrap();
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        assert_eq!(recv.received_reset(), Ok(Some(ERROR)));
    }

    #[test]
    fn reset_at_smaller_reliable_size_unblocks_reader() {
        const SPLIT: u64 = 3;
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        receive_msg(&mut client, 0..SPLIT);
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(16).unwrap().unwrap().bytes, msg(0..SPLIT));
        assert_eq!(chunks.next(16), Err(crate::ReadError::Blocked));
        let _ = chunks.finalize();
        while client.poll().is_some() {}

        // A larger reliable size is ignored
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE + 1))
            .unwrap();
        assert!(client.poll().is_none());

        let _ = client.received_reset(reset_at_frame(ERROR, SPLIT)).unwrap();
        assert_eq!(client.poll(), Some(StreamEvent::Readable { id }));
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(16), Err(RESET));
        let _ = chunks.finalize();
    }

    #[test]
    fn stop_after_reset_at_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        receive_msg(&mut client, 0..RELIABLE_SIZE - 1);
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        assert_eq!(
            client.local_max_data - initial_max,
            FINAL_SIZE - RELIABLE_SIZE
        );

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        recv.stop(0u32.into()).unwrap();
        assert_eq!(pending.stop_sending.len(), 1, "reliable data is pending");
        // Stopping abandons the reliable data, which credits it exactly once
        assert_eq!(client.local_max_data - initial_max, FINAL_SIZE);
        assert!(!client.recv.contains_key(&id));
    }

    #[test]
    fn reset_at_keeps_unread_reliable_data_in_receive_window() {
        // The peer fills the whole connection window with data that stays deliverable
        const WINDOW: u64 = FINAL_SIZE;
        let mut client = StreamsState::new(
            Side::Client,
            128u32.into(),
            128u32.into(),
            1024 * 1024,
            VarInt(WINDOW),
            VarInt(WINDOW),
        );
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        receive_msg(&mut client, 0..FINAL_SIZE);
        let _ = client
            .received_reset(reset_at_frame(ERROR, FINAL_SIZE))
            .unwrap();
        assert_eq!(
            client.local_max_data, WINDOW,
            "buffered data isn't credited"
        );

        // It can't make us buffer more on another stream
        let other_stream_frame = || frame::Stream {
            id: StreamId::new(Side::Server, Dir::Uni, 1),
            offset: 0,
            fin: false,
            data: Bytes::from_static(b"x"),
        };
        assert_eq!(
            client.received(other_stream_frame(), 1).unwrap_err().code,
            TransportErrorCode::FLOW_CONTROL_ERROR
        );

        // Reading the data releases the window
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(usize::MAX).unwrap().unwrap().bytes, MSG);
        assert_eq!(chunks.next(usize::MAX), Err(RESET));
        let _ = chunks.finalize();
        assert_eq!(client.local_max_data, WINDOW + FINAL_SIZE);
        let _ = client.received(other_stream_frame(), 1).unwrap();
    }

    #[test]
    fn reset_at_repeated_with_full_receive_window() {
        // A reset whose reliable data is yet to arrive leaves no room in the connection window
        const WINDOW: u64 = FINAL_SIZE;
        let mut client = StreamsState::new(
            Side::Client,
            128u32.into(),
            128u32.into(),
            1024 * 1024,
            VarInt(WINDOW),
            VarInt(WINDOW),
        );
        let _ = client
            .received_reset(reset_at_frame(ERROR, FINAL_SIZE))
            .unwrap();
        assert_eq!(client.data_recvd, client.local_max_data);

        // Neither its retransmission nor a smaller reliable size uses the window again
        let _ = client
            .received_reset(reset_at_frame(ERROR, FINAL_SIZE))
            .unwrap();
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        assert_eq!(client.local_max_data, WINDOW + FINAL_SIZE - RELIABLE_SIZE);
        // Nor does the data itself
        receive_msg(&mut client, 0..FINAL_SIZE);
        assert_eq!(client.data_recvd, FINAL_SIZE);
    }

    #[test]
    fn reset_at_smaller_reliable_size_credits_abandoned_data() {
        const READ: u64 = 3;
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        receive_msg(&mut client, 0..FINAL_SIZE);
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(READ as usize).unwrap().unwrap().bytes,
            msg(0..READ)
        );
        let _ = chunks.finalize();
        assert_eq!(client.local_max_data - initial_max, READ);

        // Unread data before the reliable size stays in the window
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        assert_eq!(
            client.local_max_data - initial_max,
            FINAL_SIZE - (RELIABLE_SIZE - READ)
        );
        // A small step only stops data from being delivered: it stays buffered, and in the window
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE - 1))
            .unwrap();
        assert_eq!(
            client.local_max_data - initial_max,
            FINAL_SIZE - (RELIABLE_SIZE - READ)
        );
        // Halving the reliable size discards it. Data that was read already isn't credited again.
        let _ = client.received_reset(reset_at_frame(ERROR, 1)).unwrap();
        assert_eq!(client.local_max_data - initial_max, FINAL_SIZE);

        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(16), Err(RESET));
        let _ = chunks.finalize();
        assert_eq!(client.local_max_data - initial_max, FINAL_SIZE);
    }

    /// Data that a small step of the reliable size stops from being delivered is credited once
    /// the application is done with the stream, whichever way it learns of the reset
    #[test]
    fn reset_at_undelivered_data_is_credited_with_the_stream() {
        #[derive(Debug, Clone, Copy)]
        enum Done {
            Read,
            ReceivedReset,
            Stop,
        }
        for done in [Done::Read, Done::ReceivedReset, Done::Stop] {
            let mut client = make(Side::Client);
            let id = StreamId::new(Side::Server, Dir::Uni, 0);
            let initial_max = client.local_max_data;
            receive_msg(&mut client, 0..FINAL_SIZE);
            let _ = client
                .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
                .unwrap();
            let _ = client
                .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE - 1))
                .unwrap();
            assert_eq!(
                client.local_max_data - initial_max,
                FINAL_SIZE - RELIABLE_SIZE,
                "{done:?}"
            );

            let mut pending = Retransmits::default();
            let mut recv = RecvStream {
                id,
                state: &mut client,
                pending: &mut pending,
            };
            match done {
                Done::Read | Done::ReceivedReset => {
                    // The byte past the new reliable size is not delivered
                    let mut chunks = recv.read(true).unwrap();
                    assert_eq!(
                        chunks.next(16).unwrap().unwrap().bytes,
                        msg(0..RELIABLE_SIZE - 1)
                    );
                    if let Done::Read = done {
                        assert_eq!(chunks.next(16), Err(RESET));
                    }
                    let _ = chunks.finalize();
                    if let Done::ReceivedReset = done {
                        assert_eq!(client.local_max_data - initial_max, FINAL_SIZE - 1);
                        let mut recv = RecvStream {
                            id,
                            state: &mut client,
                            pending: &mut pending,
                        };
                        assert_eq!(recv.received_reset(), Ok(Some(ERROR)));
                    }
                }
                Done::Stop => recv.stop(0u32.into()).unwrap(),
            }
            assert_eq!(client.local_max_data - initial_max, FINAL_SIZE, "{done:?}");
            assert!(!client.recv.contains_key(&id), "{done:?}");
        }
    }

    /// A peer can't make the receiver go through the buffered data for every frame it sends
    #[test]
    fn reset_at_work_is_bounded() {
        const SIZE: u64 = 2048;
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let passes = |client: &StreamsState| {
            let recv = client.recv[&id].as_ref().unwrap().as_open_recv().unwrap();
            recv.assembler.passes()
        };
        let reset_at = |reliable_size: u64| frame::ResetStream {
            id,
            error_code: ERROR,
            final_offset: VarInt(SIZE),
            reliable_size: Some(VarInt(reliable_size)),
        };
        for ordered in [true, false] {
            let mut client = make(Side::Client);
            // Many small frames with gaps between them
            for offset in (0..SIZE).step_by(2) {
                let frame = frame::Stream {
                    id,
                    offset,
                    fin: false,
                    data: Bytes::from_static(b"x"),
                };
                let _ = client.received(frame, 1).unwrap();
            }
            if !ordered {
                // Reading out of order keeps track of every range that was received
                let mut pending = Retransmits::default();
                let mut recv = RecvStream {
                    id,
                    state: &mut client,
                    pending: &mut pending,
                };
                let mut chunks = recv.read(false).unwrap();
                assert!(chunks.next(1).unwrap().is_some());
                let _ = chunks.finalize();
            }

            let _ = client.received_reset(reset_at(SIZE)).unwrap();
            let after_reset = passes(&client);
            // Redundant frames, whether they repeat the reliable size or exceed it, and steps
            // that keep more than half of the data don't go through it
            for size in (SIZE / 2 + 1..=SIZE).rev() {
                let _ = client.received_reset(reset_at(size)).unwrap();
                let _ = client.received_reset(reset_at(size)).unwrap();
                let _ = client.received_reset(reset_at(SIZE)).unwrap();
            }
            assert_eq!(passes(&client), after_reset, "ordered {ordered}");
            // Shrinking the reliable size all the way, a byte at a time, discards data once per
            // halving. Each time takes up to three passes.
            for size in (0..=SIZE / 2).rev() {
                let _ = client.received_reset(reset_at(size)).unwrap();
            }
            let halvings = SIZE.ilog2() as usize + 1;
            assert!(
                passes(&client) - after_reset <= 3 * halvings,
                "ordered {ordered}: {} passes",
                passes(&client) - after_reset
            );

            // All of the stream is credited in the end
            let initial_max = make(Side::Client).local_max_data;
            let mut pending = Retransmits::default();
            let mut recv = RecvStream {
                id,
                state: &mut client,
                pending: &mut pending,
            };
            let mut chunks = recv.read(ordered).unwrap();
            assert_eq!(
                chunks.next(16),
                Err(crate::ReadError::Reset {
                    error_code: ERROR,
                    final_size: SIZE
                })
            );
            let _ = chunks.finalize();
            assert_eq!(
                client.local_max_data - initial_max,
                SIZE,
                "ordered {ordered}"
            );
        }
    }

    #[test]
    fn reset_at_unordered_read_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        // Unordered reads consume data on both sides of the eventual reliable size
        receive_msg(&mut client, 1..3);
        receive_msg(&mut client, 8..FINAL_SIZE);
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(false).unwrap();
        assert_eq!(chunks.next(16).unwrap().unwrap().bytes, msg(1..3));
        assert_eq!(chunks.next(16).unwrap().unwrap().bytes, msg(8..FINAL_SIZE));
        let _ = chunks.finalize();
        let read = 2 + (FINAL_SIZE - 8);
        assert_eq!(client.local_max_data - initial_max, read);

        // Of the data before the reliable size, bytes 0 and 3..5 are yet to be read
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        assert_eq!(client.local_max_data - initial_max, FINAL_SIZE - 3);

        receive_msg(&mut client, 0..1);
        receive_msg(&mut client, 3..FINAL_SIZE);
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(false).unwrap();
        assert_eq!(chunks.next(16).unwrap().unwrap().bytes, msg(0..1));
        assert_eq!(
            chunks.next(16).unwrap().unwrap().bytes,
            msg(3..RELIABLE_SIZE)
        );
        assert_eq!(chunks.next(16), Err(RESET));
        let _ = chunks.finalize();
        assert_eq!(client.local_max_data - initial_max, FINAL_SIZE);
    }

    /// Random interleavings of stream frames, resets, reads and stops on one stream, checked
    /// against a model of what the application may read and of what the receive window covers
    #[test]
    fn reset_at_random_receive_model() {
        use rand::{RngExt, SeedableRng, rngs::StdRng};

        const LEN: usize = 48;
        let stream = (0..LEN as u8).collect::<Vec<_>>();
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let mut rng = StdRng::seed_from_u64(0xb2);
        for round in 0..6_000 {
            let mut client = match rng.random_ratio(1, 2) {
                true => make(Side::Client),
                // No room in the windows beyond the stream itself
                false => StreamsState::new(
                    Side::Client,
                    128u32.into(),
                    128u32.into(),
                    1024 * 1024,
                    VarInt(LEN as u64),
                    VarInt(LEN as u64),
                ),
            };
            let initial_max = client.local_max_data;
            let mut pending = Retransmits::default();
            let ordered = rng.random_ratio(1, 2);
            // What the application can read now, and what it has read
            let mut buffered = [false; LEN];
            let mut read = [false; LEN];
            // Highest offset the peer sent data up to, and the final size once it is known
            let mut received = 0;
            let mut final_size = None::<usize>;
            // Whether the stream was finished, as opposed to reset
            let mut finished = false;
            // Smallest reliable size the peer announced, zero for RESET_STREAM
            let mut reliable = None::<usize>;
            let mut stopped = false;
            // Whether a frame for the stream arrived, which sets up its state
            let mut opened = false;
            // Whether the stream's state was disposed of
            let mut done = false;

            for step in 0..48 {
                let context = format!("round {round}, step {step}, ordered {ordered}");
                match rng.random_range(0..12) {
                    0..=5 => {
                        // Half of the frames carry on from where an ordered reader is waiting
                        let start = match rng.random_ratio(1, 2) {
                            true => (0..LEN).find(|&i| !read[i] && !buffered[i]).unwrap_or(0),
                            false => rng.random_range(0..LEN),
                        };
                        let end = rng.random_range(start..=LEN.min(start + 12));
                        let fin = rng.random_ratio(1, 6);
                        let frame = frame::Stream {
                            id,
                            offset: start as u64,
                            fin,
                            data: Bytes::copy_from_slice(&stream[start..end]),
                        };
                        let result = client.received(frame, end - start);
                        // Once the peer has abandoned all of the stream, frames are not looked at
                        let ignored = reliable == Some(0);
                        let legal = match final_size {
                            Some(final_size) => end <= final_size && (!fin || end == final_size),
                            None => !fin || end >= received,
                        };
                        if !ignored && !legal {
                            assert_eq!(
                                result.unwrap_err().code,
                                TransportErrorCode::FINAL_SIZE_ERROR,
                                "{context}"
                            );
                            // The connection would be closed
                            break;
                        }
                        let _ = result.expect(&context);
                        opened = true;
                        if !ignored {
                            received = received.max(end);
                            if fin {
                                final_size = Some(end);
                                finished |= reliable.is_none();
                            }
                            if stopped {
                                // A stopped stream is closed by the final frame
                                done = fin;
                            } else {
                                // Nothing at or past the reliable size is kept
                                for i in start..end.min(reliable.unwrap_or(LEN)) {
                                    buffered[i] = !read[i];
                                }
                            }
                        }
                    }
                    6 | 7 => {
                        // The final size of the reset agrees with what the peer said so far,
                        // except once in a while
                        let consistent = final_size.unwrap_or_else(|| LEN.max(received));
                        let final_offset = match rng.random_ratio(1, 8) {
                            true => rng.random_range(0..=LEN),
                            false => consistent,
                        };
                        let size = match (rng.random_range(0..5), reliable) {
                            (0, _) => None,
                            // A small step down from the reliable size so far
                            (1 | 2, Some(reliable)) => {
                                let step = rng.random_range(0..4);
                                Some(reliable.saturating_sub(step).min(final_offset))
                            }
                            _ => Some(rng.random_range(0..=final_offset)),
                        };
                        let frame = frame::ResetStream {
                            id,
                            error_code: ERROR,
                            final_offset: VarInt(final_offset as u64),
                            reliable_size: size.map(|x| VarInt(x as u64)),
                        };
                        let result = client.received_reset(frame);
                        let legal = match final_size {
                            Some(final_size) => final_offset == final_size,
                            None => final_offset >= received,
                        };
                        if !legal {
                            assert_eq!(
                                result.unwrap_err().code,
                                TransportErrorCode::FINAL_SIZE_ERROR,
                                "{context}"
                            );
                            break;
                        }
                        let _ = result.expect(&context);
                        opened = true;
                        final_size = Some(final_offset);
                        let size = size.unwrap_or(0);
                        let limit = reliable.map_or(size, |x| x.min(size));
                        reliable = Some(limit);
                        buffered[limit..].fill(false);
                        // A stopped stream is closed by the reset
                        done = stopped;
                    }
                    8..=10 if opened && !stopped => {
                        let mut recv = RecvStream {
                            id,
                            state: &mut client,
                            pending: &mut pending,
                        };
                        let mut chunks = recv.read(ordered).expect(&context);
                        let max = rng.random_range(1..=12);
                        loop {
                            // Offset of the next byte an ordered read yields
                            let position = read.iter().position(|x| !x).unwrap_or(LEN);
                            // Whether the application has read up to where the stream ends
                            let at_end = match reliable {
                                Some(reliable) => position >= reliable,
                                None => finished && Some(position) == final_size,
                            };
                            match chunks.next(max) {
                                Ok(Some(chunk)) => {
                                    let start = chunk.offset as usize;
                                    let end = start + chunk.bytes.len();
                                    assert_eq!(chunk.bytes, stream[start..end], "{context}");
                                    assert!(!ordered || start == position, "{context}");
                                    for i in start..end {
                                        assert!(buffered[i], "{context}: byte {i} can't be read");
                                        buffered[i] = false;
                                        read[i] = true;
                                    }
                                }
                                Ok(None) => {
                                    assert!(at_end && reliable.is_none(), "{context}");
                                    done = true;
                                    break;
                                }
                                Err(crate::ReadError::Blocked) => {
                                    match ordered {
                                        true => assert!(
                                            position == LEN || !buffered[position],
                                            "{context}"
                                        ),
                                        false => assert!(!buffered.contains(&true), "{context}"),
                                    }
                                    // The end of the stream is reported as soon as it is reached
                                    assert!(!at_end, "{context}");
                                    break;
                                }
                                Err(crate::ReadError::Reset {
                                    error_code,
                                    final_size: reported,
                                }) => {
                                    assert_eq!(error_code, ERROR, "{context}");
                                    assert!(at_end && reliable.is_some(), "{context}");
                                    assert_eq!(
                                        Some(reported),
                                        final_size.map(|x| x as u64),
                                        "{context}"
                                    );
                                    done = true;
                                    break;
                                }
                            }
                        }
                        let _ = chunks.finalize();
                    }
                    11 if opened && !stopped => {
                        RecvStream {
                            id,
                            state: &mut client,
                            pending: &mut pending,
                        }
                        .stop(0u32.into())
                        .expect(&context);
                        stopped = true;
                        buffered.fill(false);
                        // Nothing more is expected once the final size is known
                        done = final_size.is_some();
                    }
                    _ => {}
                }

                // The receive window covers at least what is buffered for the application
                let credited = client.local_max_data - initial_max;
                let unread = buffered.iter().filter(|&&x| x).count() as u64;
                assert!(credited <= client.data_recvd, "{context}");
                assert!(
                    client.data_recvd - credited >= unread,
                    "{context}: {unread} bytes unread, {} in the receive window",
                    client.data_recvd - credited
                );
                // It also covers data that stays buffered, whether it is delivered or not
                let recv = client.recv.get(&id).and_then(|x| x.as_ref());
                if let Some(recv) = recv.and_then(|x| x.as_open_recv()) {
                    assert!(
                        client.data_recvd - credited >= recv.assembler.unread_buffered(),
                        "{context}: {} bytes buffered, {} in the receive window",
                        recv.assembler.unread_buffered(),
                        client.data_recvd - credited
                    );
                }
                // The peer has used the window up to the highest offset it sent data for, or up
                // to the final size once that is known
                let used = final_size.unwrap_or(received) as u64;
                assert_eq!(client.data_recvd, used, "{context}");
                if done {
                    // All of the stream was credited, exactly once
                    assert_eq!(credited, used, "{context}");
                    assert!(!client.recv.contains_key(&id), "{context}");
                    break;
                }
            }
        }
    }

    /// The error code of a frame the receiver must reject
    fn error_code(result: Result<ShouldTransmit, TransportError>) -> TransportErrorCode {
        result.unwrap_err().code
    }

    #[test]
    fn reset_at_final_size_violations() {
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let stream_frame = |range: Range<u64>, fin| frame::Stream {
            id,
            offset: range.start,
            fin,
            data: Bytes::from_static(msg(range)),
        };

        // A final size below data that was received
        let mut client = make(Side::Client);
        receive_msg(&mut client, 0..FINAL_SIZE);
        assert_eq!(
            error_code(client.received_reset(frame::ResetStream {
                final_offset: VarInt(FINAL_SIZE - 1),
                ..reset_at_frame(ERROR, RELIABLE_SIZE)
            })),
            TransportErrorCode::FINAL_SIZE_ERROR
        );

        // A final size other than that of the frame which finished the stream
        let mut client = make(Side::Client);
        let _ = client
            .received(stream_frame(0..FINAL_SIZE - 1, true), MSG.len())
            .unwrap();
        assert_eq!(
            error_code(client.received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))),
            TransportErrorCode::FINAL_SIZE_ERROR
        );

        // Data past the final size, while the receiver still accepts data
        let mut client = make(Side::Client);
        let _ = client
            .received_reset(frame::ResetStream {
                final_offset: VarInt(FINAL_SIZE - 1),
                ..reset_at_frame(ERROR, RELIABLE_SIZE)
            })
            .unwrap();
        assert_eq!(
            error_code(client.received(stream_frame(0..FINAL_SIZE, false), MSG.len())),
            TransportErrorCode::FINAL_SIZE_ERROR
        );

        // The stream finished at another offset after all
        let mut client = make(Side::Client);
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        assert_eq!(
            error_code(client.received(stream_frame(0..RELIABLE_SIZE, true), MSG.len())),
            TransportErrorCode::FINAL_SIZE_ERROR
        );

        // Finishing at the final size is consistent, and the stream stays reset
        let mut client = make(Side::Client);
        let _ = client
            .received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))
            .unwrap();
        let _ = client
            .received(stream_frame(0..FINAL_SIZE, true), MSG.len())
            .unwrap();
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(usize::MAX).unwrap().unwrap().bytes,
            msg(0..RELIABLE_SIZE)
        );
        assert_eq!(chunks.next(usize::MAX), Err(RESET));
        let _ = chunks.finalize();
    }

    #[test]
    fn reset_at_flow_control_violations() {
        let with_windows = |connection: u64, stream: u64| {
            StreamsState::new(
                Side::Client,
                128u32.into(),
                128u32.into(),
                1024 * 1024,
                VarInt(connection),
                VarInt(stream),
            )
        };
        // The final size is subject to flow control, however little of the stream is reliable
        let mut client = with_windows(1024, FINAL_SIZE - 1);
        assert_eq!(
            error_code(client.received_reset(reset_at_frame(ERROR, 0))),
            TransportErrorCode::FLOW_CONTROL_ERROR
        );
        let mut client = with_windows(FINAL_SIZE - 1, 1024);
        assert_eq!(
            error_code(client.received_reset(reset_at_frame(ERROR, 0))),
            TransportErrorCode::FLOW_CONTROL_ERROR
        );
        let mut client = with_windows(FINAL_SIZE, FINAL_SIZE);
        let _ = client.received_reset(reset_at_frame(ERROR, 0)).unwrap();
    }

    #[test]
    fn reset_at_stream_violations() {
        // A stream that only we send on
        let mut server = make(Side::Server);
        assert_eq!(
            error_code(server.received_reset(reset_at_frame(ERROR, RELIABLE_SIZE))),
            TransportErrorCode::STREAM_STATE_ERROR
        );
        // A bidirectional stream of ours that we haven't opened
        let mut client = make(Side::Client);
        assert_eq!(
            error_code(client.received_reset(frame::ResetStream {
                id: StreamId::new(Side::Client, Dir::Bi, 0),
                ..reset_at_frame(ERROR, RELIABLE_SIZE)
            })),
            TransportErrorCode::STREAM_STATE_ERROR
        );
        // A stream past the limit
        assert_eq!(
            error_code(client.received_reset(frame::ResetStream {
                id: StreamId::new(Side::Server, Dir::Uni, 128),
                ..reset_at_frame(ERROR, RELIABLE_SIZE)
            })),
            TransportErrorCode::STREAM_LIMIT_ERROR
        );
        // A reliable size past the final size, should frame decoding ever let it through
        assert_eq!(
            error_code(client.received_reset(frame::ResetStream {
                final_offset: VarInt(RELIABLE_SIZE - 1),
                ..reset_at_frame(ERROR, RELIABLE_SIZE)
            })),
            TransportErrorCode::FRAME_ENCODING_ERROR
        );
    }

    #[test]
    fn reset_at_opens_streams() {
        // The frame may be the first that the receiver sees of a stream, and of those before it
        let mut client = make(Side::Client);
        let _ = client
            .received_reset(frame::ResetStream {
                id: StreamId::new(Side::Server, Dir::Uni, 2),
                ..reset_at_frame(ERROR, RELIABLE_SIZE)
            })
            .unwrap();
        assert_eq!(client.poll(), Some(StreamEvent::Opened { dir: Dir::Uni }));
        let state = ConnState::Established;
        let mut streams = Streams {
            state: &mut client,
            conn_state: &state,
        };
        for index in 0..3 {
            assert_eq!(
                streams.accept(Dir::Uni),
                Some(StreamId::new(Side::Server, Dir::Uni, index))
            );
        }
        assert_eq!(streams.accept(Dir::Uni), None);
    }

    /// Random interleavings of writes, resets, transmissions, acknowledgements and losses on one
    /// stream, checked against a model of what may be sent and of when the stream is done
    #[test]
    fn reset_at_random_send_model() {
        use rand::{RngExt, SeedableRng, rngs::StdRng};

        const LIMIT: usize = 4096;
        let state = ConnState::Established;
        let mut rng = StdRng::seed_from_u64(0x5e_b2);
        for round in 0..4_000 {
            let mut server = make(Side::Server);
            server.set_params(&TransportParameters {
                initial_max_streams_uni: 1u32.into(),
                initial_max_data: (LIMIT as u32).into(),
                initial_max_stream_data_uni: (LIMIT as u32).into(),
                reset_stream_at: true,
                ..TransportParameters::default()
            });
            let mut pending = Retransmits::default();
            let id = Streams {
                state: &mut server,
                conn_state: &state,
            }
            .open(Dir::Uni)
            .unwrap();

            // What the application did
            let mut written = 0u64;
            let mut finished = false;
            // Whether `reset()` was called before any `reset_at()`
            let mut plain_reset = false;
            // Reliable size of the latest `reset_at()`, zero if `reset()` followed it
            let mut reliable = None::<u64>;
            // What the peer acknowledged
            let mut acked = [false; LIMIT];
            let mut fin_acked = false;
            let mut reset_acked = false;
            // Frames in flight
            let mut stream_frames = Vec::<frame::StreamMeta>::new();
            let mut reset_frames = Vec::<Option<u64>>::new();

            for step in 0..64 {
                let context = format!("round {round}, step {step}");
                let is_reset = plain_reset || reliable.is_some();
                let mut stream = send_stream(&mut server, &mut pending, &state, id);
                match rng.random_range(0..12) {
                    0..=2 => {
                        let data = vec![0; rng.random_range(1..=24)];
                        match stream.write(&data) {
                            Ok(n) => {
                                assert!(!is_reset && !finished, "{context}");
                                assert_eq!(n, data.len(), "{context}");
                                written += n as u64;
                            }
                            Err(e) => {
                                assert_eq!(e, WriteError::ClosedStream, "{context}");
                                assert!(is_reset || finished, "{context}");
                            }
                        }
                    }
                    3 => {
                        assert_eq!(stream.finish().is_ok(), !is_reset && !finished, "{context}");
                        finished |= !is_reset;
                    }
                    4 | 5 => {
                        let size = rng.random_range(0..=written + 1);
                        let expected = match reliable {
                            _ if plain_reset => Err(ResetAtError::ClosedStream),
                            Some(old) if size > old => Err(ResetAtError::ReliableSizeTooLarge),
                            None if size > written => Err(ResetAtError::ReliableSizeTooLarge),
                            _ => Ok(()),
                        };
                        assert_eq!(stream.reset_at(ERROR, size), expected, "{context}");
                        if expected.is_ok() && reliable != Some(size) {
                            reliable = Some(size);
                            reset_acked = false;
                        }
                    }
                    6 => {
                        let expected = !plain_reset && reliable != Some(0);
                        assert_eq!(stream.reset(ERROR).is_ok(), expected, "{context}");
                        if expected {
                            match reliable {
                                // The reliable size drops to zero
                                Some(_) => reliable = Some(0),
                                None => plain_reset = true,
                            }
                            reset_acked = false;
                        }
                    }
                    7 | 8 => {
                        // Transmit
                        let mut buf = Vec::new();
                        server.write_control_frames(
                            &mut buf,
                            &mut pending,
                            &mut ThinRetransmits::default(),
                            &mut FrameStats::default(),
                            1200,
                        );
                        if !buf.is_empty() {
                            for frame in frame::Iter::new(Bytes::from(buf)).unwrap() {
                                let frame = match frame.unwrap() {
                                    frame::Frame::ResetStream(frame) => frame,
                                    frame => panic!("{context}: unexpected {frame:?}"),
                                };
                                assert!(is_reset, "{context}");
                                assert_eq!(frame.error_code, ERROR, "{context}");
                                assert_eq!(frame.final_offset, VarInt(written), "{context}");
                                // The frame carries the current reliable size, never a stale one
                                assert_eq!(
                                    frame.reliable_size.map(u64::from),
                                    reliable,
                                    "{context}"
                                );
                                reset_frames.push(reliable);
                            }
                        }
                        let max_size = rng.random_range(64..256);
                        for meta in server.write_stream_frames(&mut Vec::new(), max_size, false) {
                            // Nothing at or past the reliable size is sent, not even a FIN
                            assert!(!plain_reset, "{context}");
                            assert!(
                                meta.offsets.end <= reliable.unwrap_or(written),
                                "{context}: sent {:?}",
                                meta.offsets
                            );
                            assert!(!meta.fin || (finished && reliable.is_none()), "{context}");
                            stream_frames.push(meta);
                        }
                    }
                    9 | 10 => {
                        // Acknowledge something
                        if !stream_frames.is_empty() && rng.random_ratio(2, 3) {
                            let index = rng.random_range(0..stream_frames.len());
                            let meta = stream_frames.swap_remove(index);
                            acked[meta.offsets.start as usize..meta.offsets.end as usize]
                                .fill(true);
                            fin_acked |= meta.fin;
                            server.received_ack_of(meta);
                        } else if !reset_frames.is_empty() {
                            let index = rng.random_range(0..reset_frames.len());
                            let frame = reset_frames.swap_remove(index);
                            // Only a frame with the current reliable size counts
                            reset_acked |= frame == reliable;
                            server.reset_acked(id, frame);
                        }
                    }
                    _ => {
                        // Lose something
                        if !stream_frames.is_empty() && rng.random_ratio(2, 3) {
                            let index = rng.random_range(0..stream_frames.len());
                            server.retransmit(stream_frames.swap_remove(index));
                        } else if !reset_frames.is_empty() {
                            let index = rng.random_range(0..reset_frames.len());
                            let frame = reset_frames.swap_remove(index);
                            pending.reset_stream.push((id, ERROR, frame));
                        }
                    }
                }

                // The stream is done once the peer knows how it ended and has all the data that
                // is still due
                let due = match plain_reset {
                    true => 0,
                    false => reliable.unwrap_or(written),
                };
                let data_acked = acked[..due as usize].iter().all(|&x| x);
                let done = match plain_reset || reliable.is_some() {
                    true => reset_acked && data_acked,
                    false => finished && fin_acked && data_acked,
                };
                assert_eq!(!server.send.contains_key(&id), done, "{context}");
                assert!(server.buffered_data <= written, "{context}");
                if done {
                    assert_eq!(server.buffered_data, 0, "{context}");
                    assert_eq!(server.send_streams, 0, "{context}");
                    // Only a stream that finished says so
                    let finished_event = std::iter::from_fn(|| server.poll())
                        .any(|event| event == StreamEvent::Finished { id });
                    assert_eq!(
                        finished_event,
                        !plain_reset && reliable.is_none(),
                        "{context}"
                    );
                    break;
                }
            }
        }
    }

    #[test]
    fn stop_after_reset_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        let _ = client
            .received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: false,
                    data: Bytes::from_static(&[0; 32]),
                },
                32,
            )
            .unwrap();
        let _ = client
            .received_reset(frame::ResetStream {
                id,
                error_code: 0u32.into(),
                final_offset: 48u32.into(),
                reliable_size: None,
            })
            .unwrap();
        assert_eq!(client.local_max_data - initial_max, 48);

        let mut pending = Retransmits::default();
        RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        }
        .stop(0u32.into())
        .unwrap();
        assert_eq!(client.local_max_data - initial_max, 48);
    }

    #[test]
    fn final_size_below_received_data() {
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let stream_frame = |offset, len, fin| frame::Stream {
            id,
            offset,
            fin,
            data: Bytes::from_static(&[0; 16][..len]),
        };
        for stopped in [false, true] {
            let mut client = make(Side::Client);
            let _ = client.received(stream_frame(0, 10, false), 10).unwrap();
            if stopped {
                let mut pending = Retransmits::default();
                RecvStream {
                    id,
                    state: &mut client,
                    pending: &mut pending,
                }
                .stop(0u32.into())
                .unwrap();
            }
            // The stream can't end before data that was already received
            for (offset, len) in [(0, 0), (0, 5), (9, 0)] {
                assert_eq!(
                    client
                        .received(stream_frame(offset, len, true), len)
                        .unwrap_err()
                        .code,
                    TransportErrorCode::FINAL_SIZE_ERROR,
                    "final size {} with 10 bytes received, stopped: {stopped}",
                    offset + len as u64
                );
            }
            // It can end where that data ends
            let _ = client.received(stream_frame(10, 0, true), 0).unwrap();
            assert_eq!(client.data_recvd, 10);
        }
    }

    #[test]
    fn stream_limit_fixed() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
        // Try to open stream 128, exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Free stream 127
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 127),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn stream_limit_grows() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
        // Try to open stream 128, exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Relax limit by one
        client.set_max_concurrent(Dir::Uni, 129u32.into());

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn stream_limit_shrinks() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );

        // Tighten limit by one
        client.set_max_concurrent(Dir::Uni, 127u32.into());

        // Free stream 127
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 127),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Try to open stream 128, still exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Free stream 126
        assert_eq!(
            client.received_reset(frame::ResetStream {
                id: StreamId::new(Side::Server, Dir::Uni, 126),
                error_code: 0u32.into(),
                final_offset: 0u32.into(),
                reliable_size: None,
            }),
            Ok(ShouldTransmit(false))
        );
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 126),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn remote_stream_capacity() {
        let mut client = make(Side::Client);
        for _ in 0..2 {
            client.set_max_concurrent(Dir::Uni, 200u32.into());
            client.set_max_concurrent(Dir::Bi, 201u32.into());
            assert_eq!(client.max_remote[Dir::Uni as usize], 200);
            assert_eq!(client.max_remote[Dir::Bi as usize], 201);
            assert_eq!(client.allocated_remote_count[Dir::Uni as usize], 200);
            assert_eq!(client.allocated_remote_count[Dir::Bi as usize], 201);
            // Slots are allocated lazily, so no stream exists yet
            assert!(client.recv.is_empty());
            assert!(client.send.is_empty());
        }
    }

    #[test]
    fn lazy_remote_allocation_starts_empty() {
        let client = StreamsState::new(
            Side::Client,
            10_000u32.into(),
            10_000u32.into(),
            1024 * 1024,
            (1024 * 1024u32).into(),
            (1024 * 1024u32).into(),
        );
        assert!(client.recv.is_empty());
        assert!(client.send.is_empty());
        assert_eq!(client.recv.capacity(), 0);
        assert_eq!(client.send.capacity(), 0);
    }

    #[test]
    fn out_of_order_implicit_open() {
        // Receiving index 5 implicitly opens 0..=4, so a later frame for 3 must still work
        let mut client = make(Side::Client);
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 5),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[0; 8]),
                },
                8,
            ),
            Ok(ShouldTransmit(false))
        );
        assert_eq!(client.next_remote[Dir::Uni as usize], 6);
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 3),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[0; 4]),
                },
                4,
            ),
            Ok(ShouldTransmit(false))
        );
        let id = StreamId::new(Side::Server, Dir::Uni, 3);
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(4).unwrap().unwrap().bytes.len(), 4);
        let _ = chunks.finalize();
    }

    #[test]
    fn frame_for_closed_stream_is_dropped() {
        // Below the frontier, absence from the map means closed
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        assert_eq!(
            client.received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[0; 4]),
                },
                4,
            ),
            Ok(ShouldTransmit(false))
        );
        // Drain the stream so it's fully freed
        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(chunks.next(4).unwrap().unwrap().bytes.len(), 4);
        assert!(chunks.next(4).unwrap().is_none());
        let _ = chunks.finalize();
        assert!(!client.recv.contains_key(&id));

        // A stray retransmit must not resurrect the stream
        assert_eq!(
            client.received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[0; 4]),
                },
                4,
            ),
            Ok(ShouldTransmit(false))
        );
        assert!(!client.recv.contains_key(&id));
    }

    #[test]
    fn churn_keeps_maps_bounded() {
        // Opening and closing many streams must not accumulate state
        let mut client = make(Side::Client);
        const N: u64 = 5_000;
        for i in 0..N {
            // Give ourselves room as we churn through ids
            client.set_max_concurrent(Dir::Uni, (i + 200).try_into().unwrap());
            let id = StreamId::new(Side::Server, Dir::Uni, i);
            assert_eq!(
                client.received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[0; 1]),
                    },
                    1,
                ),
                Ok(ShouldTransmit(false))
            );
            let mut pending = Retransmits::default();
            let mut recv = RecvStream {
                id,
                state: &mut client,
                pending: &mut pending,
            };
            let mut chunks = recv.read(true).unwrap();
            let _ = chunks.next(1).unwrap();
            assert!(chunks.next(1).unwrap().is_none());
            let _ = chunks.finalize();
        }
        assert_eq!(client.recv.len(), 0);
        assert_eq!(client.send.len(), 0);
    }

    #[test]
    fn expand_receive_window() {
        let mut server = make(Side::Server);
        let new_receive_window = 2 * server.receive_window as u32;
        let expanded = server.set_receive_window(new_receive_window.into());
        assert!(expanded);
        assert_eq!(server.receive_window, new_receive_window as u64);
        assert_eq!(server.local_max_data, new_receive_window as u64);
        assert_eq!(server.receive_window_shrink_debt, 0);
        let prev_local_max_data = server.local_max_data;

        // credit, expecting all of them added to local_max_data
        let credits = 1024u64;
        let should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, prev_local_max_data + credits);
        assert!(should_transmit.should_transmit());
    }

    #[test]
    fn shrink_receive_window() {
        let mut server = make(Side::Server);
        let new_receive_window = server.receive_window as u32 / 2;
        let prev_local_max_data = server.local_max_data;

        // shrink the receive_winbow, local_max_data is not expected to be changed
        let shrink_diff = server.receive_window - new_receive_window as u64;
        let expanded = server.set_receive_window(new_receive_window.into());
        assert!(!expanded);
        assert_eq!(server.receive_window, new_receive_window as u64);
        assert_eq!(server.local_max_data, prev_local_max_data);
        assert_eq!(server.receive_window_shrink_debt, shrink_diff);
        let prev_local_max_data = server.local_max_data;

        // credit twice, local_max_data does not change as it is absorbed by receive_window_shrink_debt
        let credits = 1024u64;
        for _ in 0..2 {
            let expected_receive_window_shrink_debt = server.receive_window_shrink_debt - credits;
            let should_transmit = server.add_read_credits(credits);
            assert_eq!(
                server.receive_window_shrink_debt,
                expected_receive_window_shrink_debt
            );
            assert_eq!(server.local_max_data, prev_local_max_data);
            assert!(!should_transmit.should_transmit());
        }

        // credit again which exceeds all remaining expected_receive_window_shrink_debt
        let credits = 1024 * 512;
        let prev_local_max_data = server.local_max_data;
        let expected_local_max_data =
            server.local_max_data + (credits - server.receive_window_shrink_debt);
        let _should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, expected_local_max_data);
        assert!(server.local_max_data > prev_local_max_data);

        // credit again, all should be added to local_max_data
        let credits = 1024 * 512;
        let expected_local_max_data = server.local_max_data + credits;
        let should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, expected_local_max_data);
        assert!(should_transmit.should_transmit());
    }

    #[test]
    fn expand_send_window() {
        let mut server = make(Side::Server);

        let initial_send_window = server.send_window;
        let larger_send_window = initial_send_window * 2;

        // Set `initial_max_data` larger than `send_window` so we're limited by local flow control
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: VarInt::from_u32(100),
            ..TransportParameters::default()
        });

        assert_eq!(server.write_limit(), initial_send_window);
        assert_eq!(server.poll(), None);

        let mut retransmits = Retransmits::default();
        let conn_state = ConnState::Established;

        let stream_id = Streams {
            state: &mut server,
            conn_state: &conn_state,
        }
        .open(Dir::Uni)
        .expect("should be able to open a stream");

        let mut stream = SendStream {
            id: stream_id,
            state: &mut server,
            pending: &mut retransmits,
            conn_state: &conn_state,
        };

        // Check that the stream accepts `initial_send_window` bytes
        let initial_send_len = initial_send_window as usize;
        let data = vec![0xFFu8; initial_send_len];

        assert_eq!(stream.write(&data), Ok(initial_send_len));

        // Try to write the same data again, observe that it's blocked
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Check that we get a `Writable` event after increasing the send window
        stream.state.set_send_window(larger_send_window);
        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );

        // Check that the stream accepts the exact same amount of data again
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        assert_eq!(stream.state.poll(), None);

        // Ack the data
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: 0..larger_send_window,
            fin: false,
        });

        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );

        // Check that our full send window is available again
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));
    }

    #[test]
    fn shrink_send_window() {
        let mut server = make(Side::Server);

        let initial_send_window = server.send_window;
        let smaller_send_window = server.send_window / 2;

        // Set `initial_max_data` larger than `send_window` so we're limited by local flow control
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: VarInt::from_u32(100),
            ..TransportParameters::default()
        });

        assert_eq!(server.write_limit(), initial_send_window);
        assert_eq!(server.poll(), None);

        let mut retransmits = Retransmits::default();
        let conn_state = ConnState::Established;

        let stream_id = Streams {
            state: &mut server,
            conn_state: &conn_state,
        }
        .open(Dir::Uni)
        .expect("should be able to open a stream");

        let mut stream = SendStream {
            id: stream_id,
            state: &mut server,
            pending: &mut retransmits,
            conn_state: &conn_state,
        };

        let initial_send_len = initial_send_window as usize;

        let data = vec![0xFFu8; initial_send_len];

        // Assert that the full send window is accepted
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        assert_eq!(stream.state.write_limit(), 0);
        assert_eq!(stream.state.poll(), None);

        // Shrink our send window, assert that it's still not writable
        stream.state.set_send_window(smaller_send_window);
        assert_eq!(stream.state.write_limit(), 0);
        assert_eq!(stream.state.poll(), None);

        // Assert that data is still not accepted
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Ack some data, assert that writes are still not accepted due to outstanding sends
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: 0..smaller_send_window,
            fin: false,
        });

        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Ack the rest of the data
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: smaller_send_window..initial_send_window,
            fin: false,
        });

        // This should generate a `Writable` event
        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );
        assert_eq!(stream.state.write_limit(), smaller_send_window);

        // Assert that only `smaller_send_window` bytes are accepted
        assert_eq!(stream.write(&data), Ok(smaller_send_window as usize));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));
    }

    #[test]
    fn max_stream_data_over_stream_limit() {
        let mut server = make(Side::Server);
        // The limit is 128 streams, so the client may open the streams 0 to 127.
        let id = StreamId::new(Side::Client, Dir::Bi, 1 << 40);
        let result = server.received_max_stream_data(id, 1);
        assert_eq!(
            result.map_err(|e| e.code),
            Err(TransportErrorCode::STREAM_LIMIT_ERROR),
            "next_remote is now {}",
            server.next_remote[Dir::Bi as usize]
        );
    }
}

#[cfg(test)]
#[path = "state_reset_at_tests.rs"]
mod reset_at_tests;
