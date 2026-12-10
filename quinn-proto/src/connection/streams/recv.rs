use std::collections::hash_map::Entry;
use std::mem;

use thiserror::Error;
use tracing::debug;

use super::state::get_or_insert_recv;
use super::{ClosedStream, Retransmits, ShouldTransmit, StreamId, StreamsState};
use crate::connection::assembler::{Assembler, Chunk, IllegalOrderedRead};
use crate::connection::streams::state::StreamRecv;
use crate::{TransportError, VarInt, frame};

#[derive(Debug, Default)]
pub(super) struct Recv {
    // NB: when adding or removing fields, remember to update `reinit`.
    pub(super) state: RecvState,
    pub(super) assembler: Assembler,
    sent_max_stream_data: u64,
    receive_window: u64,
    pub(super) end: u64,
    pub(super) stopped: bool,
}

impl Recv {
    pub(super) fn new(receive_window: u64) -> Box<Self> {
        Box::new(Self {
            state: RecvState::default(),
            assembler: Assembler::new(),
            sent_max_stream_data: receive_window,
            receive_window,
            end: 0,
            stopped: false,
        })
    }

    /// Reset to the initial state
    pub(super) fn reinit(&mut self, receive_window: u64) {
        self.state = RecvState::default();
        self.assembler.reinit();
        self.sent_max_stream_data = receive_window;
        self.receive_window = receive_window;
        self.end = 0;
        self.stopped = false;
    }

    /// Process a STREAM frame
    ///
    /// Return value is `(number_of_new_bytes_ingested, stream_is_closed)`
    pub(super) fn ingest(
        &mut self,
        frame: frame::Stream,
        payload_len: usize,
        received: u64,
        max_data: u64,
    ) -> Result<(u64, bool), TransportError> {
        let end = frame.offset + frame.data.len() as u64;
        if end >= 2u64.pow(62) {
            return Err(TransportError::FLOW_CONTROL_ERROR(
                "maximum stream offset too large",
            ));
        }

        if let Some(final_offset) = self.final_offset()
            && (end > final_offset || (frame.fin && end != final_offset))
        {
            debug!(end, final_offset, "final size error");
            return Err(TransportError::FINAL_SIZE_ERROR(""));
        } else if frame.fin && end < self.end {
            debug!(end, received = self.end, "final size error");
            return Err(TransportError::FINAL_SIZE_ERROR(
                "lower than high water mark",
            ));
        }

        // A reset already accounted for the final size in connection-level flow control
        let new_bytes = if self.state.is_reset() {
            0
        } else {
            self.credit_consumed_by(end, received, max_data)?
        };

        // Stopped streams don't need to wait for the actual data, they just need to know
        // how much there was.
        if frame.fin
            && !self.stopped
            && let RecvState::Recv { size } = &mut self.state
        {
            *size = Some(end);
        }

        self.end = self.end.max(end);
        // Don't bother storing data or releasing stream-level flow control credit if the stream's
        // already stopped
        if !self.stopped {
            let mut data = frame.data;
            if let RecvState::ResetRecvd { reliable_size, .. } = self.state {
                // Data past the reliable size will never be read
                let keep = reliable_size.saturating_sub(frame.offset);
                data.truncate(keep.min(data.len() as u64) as usize);
            }
            self.assembler
                .insert(frame.offset, data, payload_len)
                .map_err(|_| TransportError::INTERNAL_ERROR("too many gaps in stream buffer"))?;
        }

        Ok((new_bytes, frame.fin && self.stopped))
    }

    pub(super) fn stop(&mut self) -> Result<(u64, ShouldTransmit), ClosedStream> {
        if self.stopped {
            return Err(ClosedStream { _private: () });
        }

        self.stopped = true;
        // Issue flow control credit for unread data. A reset already did so, except for the data
        // it left buffered.
        let read_credits = match self.state {
            RecvState::ResetRecvd { .. } => self.unread_before_truncation(),
            _ => self.end - self.assembler.bytes_read(),
        };
        self.assembler.clear();
        // This may send a spurious STOP_SENDING if we've already received all data, but it's a bit
        // fiddly to distinguish that from the case where we've received a FIN but are missing some
        // data that the peer might still be trying to retransmit, in which case a STOP_SENDING is
        // still useful.
        Ok((read_credits, ShouldTransmit(self.is_receiving())))
    }

    /// Returns the window that should be advertised in a `MAX_STREAM_DATA` frame
    ///
    /// The method returns a tuple which consists of the window that should be
    /// announced, as well as a boolean parameter which indicates if a new
    /// transmission of the value is recommended. If the boolean value is
    /// `false` the new window should only be transmitted if a previous transmission
    /// had failed.
    pub(super) fn max_stream_data(&mut self) -> (u64, ShouldTransmit) {
        let max_stream_data =
            (self.assembler.bytes_read() + self.receive_window).max(self.sent_max_stream_data);

        // Only announce a window update if it's significant enough
        // to make it worthwhile sending a MAX_STREAM_DATA frame.
        // We use here a fraction of the stream's receive window to make
        // the decision, and accommodate for streams using bigger windows requiring
        // less updates. A fixed size would also work - but it would need to be
        // smaller than `stream_receive_window` in order to make sure the stream
        // does not get stuck.
        let diff = max_stream_data - self.sent_max_stream_data;
        let transmit = self.can_send_flow_control() && diff >= (self.receive_window / 8).max(1);
        (max_stream_data, ShouldTransmit(transmit))
    }

    /// Records that a `MAX_STREAM_DATA` announcing a certain window was sent
    ///
    /// This will suppress enqueuing further `MAX_STREAM_DATA` frames unless
    /// either the previous transmission was not acknowledged or the window
    /// further increased.
    pub(super) fn record_sent_max_stream_data(&mut self, sent_value: u64) {
        if sent_value > self.sent_max_stream_data {
            self.sent_max_stream_data = sent_value;
        }
    }

    pub(super) fn set_window(&mut self, window: u64) -> ShouldTransmit {
        self.receive_window = window;
        self.max_stream_data().1
    }

    /// Whether the total amount of data that the peer will send on this stream is unknown
    ///
    /// True until we've received either a reset or the final frame.
    ///
    /// Implies that the sender might benefit from stream-level flow control updates, and we might
    /// need to issue connection-level flow control updates due to flow control budget use by this
    /// stream in the future, even if it's been stopped.
    pub(super) fn final_offset_unknown(&self) -> bool {
        matches!(self.state, RecvState::Recv { size: None })
    }

    /// Whether stream-level flow control updates should be sent for this stream
    pub(super) fn can_send_flow_control(&self) -> bool {
        // Stream-level flow control is redundant if the sender has already sent the whole stream,
        // and moot if we no longer want data on this stream.
        self.final_offset_unknown() && !self.stopped
    }

    /// Whether data is still being accepted from the peer
    pub(super) fn is_receiving(&self) -> bool {
        match self.state {
            RecvState::Recv { .. } => true,
            // Data before the reliable size of RESET_STREAM_AT is still delivered
            RecvState::ResetRecvd { reliable_size, .. } => reliable_size > 0,
        }
    }

    fn final_offset(&self) -> Option<u64> {
        match self.state {
            RecvState::Recv { size } => size,
            RecvState::ResetRecvd { size, .. } => Some(size),
        }
    }

    /// Returns `None` iff the reset was redundant. Otherwise, the number of unread bytes that a
    /// stream which had been reset before discarded by shrinking its reliable size: these are no
    /// longer subject to connection-level flow control.
    ///
    /// `reliable_size` is set for RESET_STREAM_AT frames.
    pub(super) fn reset(
        &mut self,
        error_code: VarInt,
        final_offset: VarInt,
        reliable_size: Option<VarInt>,
        received: u64,
        max_data: u64,
    ) -> Result<Option<u64>, TransportError> {
        // Validate final_offset
        if let Some(offset) = self.final_offset() {
            if offset != final_offset.into_inner() {
                return Err(TransportError::FINAL_SIZE_ERROR("inconsistent value"));
            }
        } else if self.end > u64::from(final_offset) {
            return Err(TransportError::FINAL_SIZE_ERROR(
                "lower than high water mark",
            ));
        }
        // An earlier reset already accounted for the final size in connection-level flow control,
        // which need not have any room left while data before the reliable size is unread
        if !self.state.is_reset() {
            self.credit_consumed_by(final_offset.into(), received, max_data)?;
        }

        let new_reliable_size = reliable_size.map_or(0, u64::from);
        let mut unread = None;
        if let RecvState::ResetRecvd {
            error_code: old_error_code,
            reliable_size: old_reliable_size,
            truncated_size,
            reset_at,
            ..
        } = &mut self.state
        {
            // Once RESET_STREAM_AT is involved, a later frame may shrink the reliable size but
            // must not change the error code, whichever of the two frame types it is. Repeated
            // RESET_STREAM frames by themselves are not compared, as RFC 9000 doesn't ask for it.
            let either_reset_at = *reset_at || reliable_size.is_some();
            if either_reset_at && *old_error_code != error_code {
                return Err(TransportError::STREAM_STATE_ERROR(
                    "reset error code changed",
                ));
            }
            *reset_at = either_reset_at;
            // Only the smallest reliable size counts. At zero, all data has been abandoned.
            if new_reliable_size >= *old_reliable_size {
                return Ok(None);
            }
            *old_reliable_size = new_reliable_size;
            // Going through the buffered data for every frame would let a peer that shrinks the
            // reliable size a byte at a time cause work out of proportion to what it sends.
            // Data is therefore discarded right away only by a frame that at least halves the
            // size it was last truncated at, as RESET_STREAM always does: that bounds the passes
            // over the data by the logarithm of the first reliable size. A smaller step just
            // stops the data from being delivered, and leaves it to be discarded, and credited,
            // together with the stream.
            if new_reliable_size > *truncated_size / 2 {
                self.assembler.stop_reads_at(new_reliable_size);
                return Ok(Some(0));
            }
            unread = Some(*truncated_size - self.assembler.bytes_read_before(*truncated_size));
            *truncated_size = new_reliable_size;
        } else {
            self.state = RecvState::ResetRecvd {
                size: final_offset.into(),
                error_code,
                reliable_size: new_reliable_size,
                truncated_size: new_reliable_size,
                reset_at: reliable_size.is_some(),
            };
        }
        // Data past the reliable size will never be read. Without a reliable size, this nukes all
        // buffers so that future reads fail immediately.
        self.assembler.truncate(new_reliable_size);
        Ok(Some(unread.map_or(0, |unread| {
            unread - self.unread_before_truncation()
        })))
    }

    /// Number of bytes before the offset that a reset last truncated the stream's data at which
    /// the application hasn't read
    ///
    /// These stay subject to connection-level flow control until they are read, discarded by a
    /// later reset, or credited together with the stream. Zero unless the stream was reset by
    /// RESET_STREAM_AT.
    pub(super) fn unread_before_truncation(&self) -> u64 {
        match self.state {
            RecvState::ResetRecvd { truncated_size, .. } => {
                truncated_size - self.assembler.bytes_read_before(truncated_size)
            }
            RecvState::Recv { .. } => 0,
        }
    }

    /// The reset error code, once any reliable data has been read
    pub(super) fn reset_code(&self) -> Option<VarInt> {
        match self.state {
            RecvState::ResetRecvd {
                error_code,
                reliable_size,
                ..
            } if self.assembler.has_read_prefix(reliable_size) => Some(error_code),
            _ => None,
        }
    }

    /// Compute the amount of flow control credit consumed, or return an error if more was consumed
    /// than issued
    fn credit_consumed_by(
        &self,
        offset: u64,
        received: u64,
        max_data: u64,
    ) -> Result<u64, TransportError> {
        let prev_end = self.end;
        let new_bytes = offset.saturating_sub(prev_end);
        if offset > self.sent_max_stream_data || received + new_bytes > max_data {
            debug!(
                received,
                new_bytes,
                max_data,
                offset,
                stream_max_data = self.sent_max_stream_data,
                "flow control error"
            );
            return Err(TransportError::FLOW_CONTROL_ERROR(""));
        }

        Ok(new_bytes)
    }
}

/// Chunks returned from [`RecvStream::read()`][crate::RecvStream::read].
///
/// ### Note: Finalization Needed
/// Bytes read from the stream are not released from the congestion window until
/// either [`Self::finalize()`] is called, or this type is dropped.
///
/// It is recommended that you call [`Self::finalize()`] because it returns a flag
/// telling you whether reading from the stream has resulted in the need to transmit a packet.
///
/// If this type is leaked, the stream will remain blocked on the remote peer until
/// another read from the stream is done.
pub struct Chunks<'a> {
    id: StreamId,
    ordered: bool,
    streams: &'a mut StreamsState,
    pending: &'a mut Retransmits,
    state: ChunksState,
    read: u64,
}

impl<'a> Chunks<'a> {
    pub(super) fn new(
        id: StreamId,
        ordered: bool,
        streams: &'a mut StreamsState,
        pending: &'a mut Retransmits,
    ) -> Result<Self, ReadableError> {
        let mut entry = match streams.recv.entry(id) {
            Entry::Occupied(entry) => entry,
            Entry::Vacant(_) => return Err(ReadableError::ClosedStream),
        };

        let recv = get_or_insert_recv(entry.get_mut(), streams.stream_receive_window);
        if recv.stopped {
            return Err(ReadableError::ClosedStream);
        }
        recv.assembler.ensure_ordering(ordered)?;
        let recv = entry.remove().unwrap().into_inner(); // initialized above
        Ok(Self {
            id,
            ordered,
            streams,
            pending,
            state: ChunksState::Readable(recv),
            read: 0,
        })
    }

    /// Next
    ///
    /// Should call finalize() when done calling this.
    pub fn next(&mut self, max_length: usize) -> Result<Option<Chunk>, ReadError> {
        let rs = match &mut self.state {
            ChunksState::Readable(rs) => rs,
            ChunksState::Reset {
                error_code,
                final_size,
            } => {
                return Err(ReadError::Reset {
                    error_code: *error_code,
                    final_size: *final_size,
                });
            }
            ChunksState::Finished => {
                return Ok(None);
            }
            ChunksState::Finalized => panic!("must not call next() after finalize()"),
        };

        if let Some(chunk) = rs.assembler.read(max_length, self.ordered) {
            self.read += chunk.bytes.len() as u64;
            return Ok(Some(chunk));
        }

        match rs.state {
            RecvState::ResetRecvd {
                size: final_size,
                error_code,
                reliable_size,
                ..
            } => {
                if !rs.assembler.has_read_prefix(reliable_size) {
                    // Wait for the rest of the data before the reliable size
                    return Err(ReadError::Blocked);
                }
                debug_assert!(
                    reliable_size > 0 || self.read == 0,
                    "reset streams have empty buffers"
                );
                // Data that a smaller reliable size stopped from being delivered is credited with
                // the stream
                self.read += rs.unread_before_truncation();
                let state = mem::replace(
                    &mut self.state,
                    ChunksState::Reset {
                        error_code,
                        final_size,
                    },
                );
                // At this point if we have `rs` self.state must be `ChunksState::Readable`
                let recv = match state {
                    ChunksState::Readable(recv) => StreamRecv::Open(recv),
                    _ => unreachable!("state must be ChunkState::Readable"),
                };
                self.streams.stream_recv_freed(self.id, recv);
                Err(ReadError::Reset {
                    error_code,
                    final_size,
                })
            }
            RecvState::Recv { size } => {
                if size == Some(rs.end) && rs.assembler.bytes_read() == rs.end {
                    let state = mem::replace(&mut self.state, ChunksState::Finished);
                    // At this point if we have `rs` self.state must be `ChunksState::Readable`
                    let recv = match state {
                        ChunksState::Readable(recv) => StreamRecv::Open(recv),
                        _ => unreachable!("state must be ChunkState::Readable"),
                    };
                    self.streams.stream_recv_freed(self.id, recv);
                    Ok(None)
                } else {
                    // We don't need a distinct `ChunksState` variant for a blocked stream because
                    // retrying a read harmlessly re-traces our steps back to returning
                    // `Err(Blocked)` again. The buffers can't refill and the stream's own state
                    // can't change so long as this `Chunks` exists.
                    Err(ReadError::Blocked)
                }
            }
        }
    }

    /// Mark the read data as consumed from the stream.
    ///
    /// The number of read bytes will be released from the congestion window,
    /// allowing the remote peer to send more data if it was previously blocked.
    ///
    /// If [`ShouldTransmit::should_transmit()`] returns `true`,
    /// a packet needs to be sent to the peer informing them that the stream is unblocked.
    /// This means that you should call [`Connection::poll_transmit()`][crate::Connection::poll_transmit]
    /// and send the returned packet as soon as is reasonable, to unblock the remote peer.
    pub fn finalize(mut self) -> ShouldTransmit {
        self.finalize_inner()
    }

    fn finalize_inner(&mut self) -> ShouldTransmit {
        let state = mem::replace(&mut self.state, ChunksState::Finalized);
        if let ChunksState::Finalized = state {
            // Noop on repeated calls
            return ShouldTransmit(false);
        }

        // We issue additional stream ID credit after the application is notified that a previously
        // open stream has finished or been reset and we've therefore disposed of its state, as
        // recorded by `stream_freed` calls in `next`.
        let mut should_transmit = self.streams.queue_max_stream_id(self.pending);

        // If the stream hasn't finished, we may need to issue stream-level flow control credit
        if let ChunksState::Readable(mut rs) = state {
            let (_, max_stream_data) = rs.max_stream_data();
            should_transmit |= max_stream_data.0;
            if max_stream_data.0 {
                self.pending.max_stream_data.insert(self.id);
            }
            // Return the stream to storage for future use
            self.streams
                .recv
                .insert(self.id, Some(StreamRecv::Open(rs)));
        }

        // Issue connection-level flow control credit for any data we read regardless of state. A
        // reset credits the data it abandons, but not the data before its reliable size.
        let max_data = self.streams.add_read_credits(self.read);
        self.pending.max_data |= max_data.0;
        should_transmit |= max_data.0;
        ShouldTransmit(should_transmit)
    }
}

impl Drop for Chunks<'_> {
    fn drop(&mut self) {
        let _ = self.finalize_inner();
    }
}

enum ChunksState {
    Readable(Box<Recv>),
    Reset { error_code: VarInt, final_size: u64 },
    Finished,
    Finalized,
}

/// Errors triggered when reading from a recv stream
#[derive(Debug, Error, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ReadError {
    /// No more data is currently available on this stream.
    ///
    /// If more data on this stream is received from the peer, an `Event::StreamReadable` will be
    /// generated for this stream, indicating that retrying the read might succeed.
    #[error("blocked")]
    Blocked,
    /// The peer abandoned transmitting data on this stream.
    #[error("reset by peer: code {error_code}")]
    Reset {
        /// Application-defined error code supplied by the peer
        error_code: VarInt,
        /// Final size of the stream, including data that will never be read
        ///
        /// Protocols with their own flow control, such as WebTransport over HTTP/3, need this to
        /// account for data abandoned by the reset.
        final_size: u64,
    },
}

/// Errors triggered when opening a recv stream for reading
#[derive(Debug, Error, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ReadableError {
    /// The stream has not been opened or was already stopped, finished, or reset
    #[error("closed stream")]
    ClosedStream,
    /// Attempted an ordered read following an unordered read
    ///
    /// Performing an unordered read allows discontinuities to arise in the receive buffer of a
    /// stream which cannot be recovered, making further ordered reads impossible.
    #[error("ordered read after unordered read")]
    IllegalOrderedRead,
}

impl From<IllegalOrderedRead> for ReadableError {
    fn from(_: IllegalOrderedRead) -> Self {
        Self::IllegalOrderedRead
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) enum RecvState {
    Recv {
        size: Option<u64>,
    },
    ResetRecvd {
        size: u64,
        error_code: VarInt,
        /// Data before this offset is delivered before the reset, per RESET_STREAM_AT
        reliable_size: u64,
        /// Offset that the stream's data was last truncated at, no lower than `reliable_size`
        ///
        /// Data between the two is not delivered anymore. It stays buffered, and subject to
        /// connection-level flow control, until a later reset truncates it or the stream is
        /// disposed of.
        truncated_size: u64,
        /// Whether any of the frames that reset the stream was a RESET_STREAM_AT
        reset_at: bool,
    },
}

impl RecvState {
    /// Whether the peer reset the stream
    pub(super) fn is_reset(&self) -> bool {
        matches!(self, Self::ResetRecvd { .. })
    }
}

impl Default for RecvState {
    fn default() -> Self {
        Self::Recv { size: None }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use crate::{Dir, Side};

    use super::*;

    #[test]
    fn reordered_frames_while_stopped() {
        const INITIAL_BYTES: u64 = 3;
        const INITIAL_OFFSET: u64 = 3;
        const RECV_WINDOW: u64 = 8;
        let mut s = Recv::new(RECV_WINDOW);
        let mut data_recvd = 0;
        // Receive bytes 3..6
        let (new_bytes, is_closed) = s
            .ingest(
                frame::Stream {
                    id: StreamId::new(Side::Client, Dir::Uni, 0),
                    offset: INITIAL_OFFSET,
                    fin: false,
                    data: Bytes::from_static(&[0; INITIAL_BYTES as usize]),
                },
                123,
                data_recvd,
                data_recvd + 1024,
            )
            .unwrap();
        data_recvd += new_bytes;
        assert_eq!(new_bytes, INITIAL_OFFSET + INITIAL_BYTES);
        assert!(!is_closed);

        let (credits, transmit) = s.stop().unwrap();
        assert!(transmit.should_transmit());
        assert_eq!(
            credits,
            INITIAL_OFFSET + INITIAL_BYTES,
            "full connection flow control credit is issued by stop"
        );

        let (max_stream_data, transmit) = s.max_stream_data();
        assert!(!transmit.should_transmit());
        assert_eq!(
            max_stream_data, RECV_WINDOW,
            "stream flow control credit isn't issued by stop"
        );

        // Receive byte 7
        let (new_bytes, is_closed) = s
            .ingest(
                frame::Stream {
                    id: StreamId::new(Side::Client, Dir::Uni, 0),
                    offset: RECV_WINDOW - 1,
                    fin: false,
                    data: Bytes::from_static(&[0; 1]),
                },
                123,
                data_recvd,
                data_recvd + 1024,
            )
            .unwrap();
        data_recvd += new_bytes;
        assert_eq!(new_bytes, RECV_WINDOW - (INITIAL_OFFSET + INITIAL_BYTES));
        assert!(!is_closed);

        let (max_stream_data, transmit) = s.max_stream_data();
        assert!(!transmit.should_transmit());
        assert_eq!(
            max_stream_data, RECV_WINDOW,
            "stream flow control credit isn't issued after stop"
        );

        // Receive bytes 0..3
        let (new_bytes, is_closed) = s
            .ingest(
                frame::Stream {
                    id: StreamId::new(Side::Client, Dir::Uni, 0),
                    offset: 0,
                    fin: false,
                    data: Bytes::from_static(&[0; INITIAL_OFFSET as usize]),
                },
                123,
                data_recvd,
                data_recvd + 1024,
            )
            .unwrap();
        assert_eq!(
            new_bytes, 0,
            "reordered frames don't issue connection-level flow control for stopped streams"
        );
        assert!(!is_closed);

        let (max_stream_data, transmit) = s.max_stream_data();
        assert!(!transmit.should_transmit());
        assert_eq!(
            max_stream_data, RECV_WINDOW,
            "stream flow control credit isn't issued after stop"
        );
    }
}
