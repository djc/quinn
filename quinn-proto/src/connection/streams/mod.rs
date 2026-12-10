use std::{
    collections::{BinaryHeap, hash_map},
    io,
};

use bytes::Bytes;
use thiserror::Error;
use tracing::trace;

use super::spaces::{Retransmits, ThinRetransmits};
use crate::{Dir, StreamId, VarInt, connection::streams::state::get_or_insert_recv, frame};

mod recv;
use recv::Recv;
pub use recv::{Chunks, ReadError, ReadableError};

mod send;
pub use send::{FinishError, ResetAtError, WriteError, Written};
use send::{Send, SendState};

mod state;
#[allow(unreachable_pub)] // fuzzing only
pub use state::StreamsState;

/// Access to streams
pub struct Streams<'a> {
    pub(super) state: &'a mut StreamsState,
    pub(super) conn_state: &'a super::State,
}

#[allow(clippy::needless_lifetimes)] // Needed for cfg(fuzzing)
impl<'a> Streams<'a> {
    #[cfg(fuzzing)]
    pub fn new(state: &'a mut StreamsState, conn_state: &'a super::State) -> Self {
        Self { state, conn_state }
    }

    /// Open a single stream if possible
    ///
    /// Returns `None` if the streams in the given direction are currently exhausted.
    pub fn open(&mut self, dir: Dir) -> Option<StreamId> {
        if self.conn_state.is_closed() {
            return None;
        }

        if self.state.next[dir as usize] >= self.state.max[dir as usize] {
            self.state.streams_blocked[dir as usize] = true;
            return None;
        }

        self.state.next[dir as usize] += 1;
        let id = StreamId::new(self.state.side, dir, self.state.next[dir as usize] - 1);
        self.state.insert_local(id);
        self.state.send_streams += 1;
        Some(id)
    }

    /// Accept a remotely initiated stream of a certain directionality, if possible
    ///
    /// Returns `None` if there are no new incoming streams for this connection.
    /// Has no impact on the data flow-control or stream concurrency limits.
    pub fn accept(&mut self, dir: Dir) -> Option<StreamId> {
        if self.state.next_remote[dir as usize] == self.state.next_reported_remote[dir as usize] {
            return None;
        }

        let x = self.state.next_reported_remote[dir as usize];
        self.state.next_reported_remote[dir as usize] = x + 1;
        if dir == Dir::Bi {
            self.state.send_streams += 1;
        }

        Some(StreamId::new(!self.state.side, dir, x))
    }

    #[cfg(fuzzing)]
    pub fn state(&mut self) -> &mut StreamsState {
        self.state
    }

    /// The number of streams that may have unacknowledged data.
    pub fn send_streams(&self) -> usize {
        self.state.send_streams
    }

    /// The number of remotely initiated open streams of a certain directionality.
    ///
    /// Includes remotely initiated streams, which have not been accepted via [`accept`](Self::accept).
    /// These streams count against the respective concurrency limit reported by
    /// [`Connection::max_concurrent_streams`](super::Connection::max_concurrent_streams).
    pub fn remote_open_streams(&self, dir: Dir) -> u64 {
        // total opened - total closed = total opened - ( total permitted - total permitted unclosed )
        self.state.next_remote[dir as usize]
            - (self.state.max_remote[dir as usize]
                - self.state.allocated_remote_count[dir as usize])
    }
}

/// Access to streams
pub struct RecvStream<'a> {
    pub(super) id: StreamId,
    pub(super) state: &'a mut StreamsState,
    pub(super) pending: &'a mut Retransmits,
}

#[allow(clippy::needless_lifetimes)] // Needed for cfg(fuzzing)
impl<'a> RecvStream<'a> {
    #[cfg(fuzzing)]
    pub fn new(id: StreamId, state: &'a mut StreamsState, pending: &'a mut Retransmits) -> Self {
        Self { id, state, pending }
    }

    /// Read from the given recv stream
    ///
    /// `max_length` limits the maximum size of the returned `Bytes` value; passing `usize::MAX`
    /// will yield the best performance. `ordered` will make sure the returned chunk's offset will
    /// have an offset exactly equal to the previously returned offset plus the previously returned
    /// bytes' length.
    ///
    /// Yields `Ok(None)` if the stream was finished. Otherwise, yields a segment of data and its
    /// offset in the stream. If `ordered` is `false`, segments may be received in any order, and
    /// the `Chunk`'s `offset` field can be used to determine ordering in the caller.
    ///
    /// While most applications will prefer to consume stream data in order, unordered reads can
    /// improve performance when packet loss occurs and data cannot be retransmitted before the flow
    /// control window is filled. On any given stream, you can switch from ordered to unordered
    /// reads, but ordered reads on streams that have seen previous unordered reads will return
    /// `ReadError::IllegalOrderedRead`.
    pub fn read(&mut self, ordered: bool) -> Result<Chunks<'_>, ReadableError> {
        Chunks::new(self.id, ordered, self.state, self.pending)
    }

    /// Stop accepting data on the given receive stream
    ///
    /// Discards unread data and notifies the peer to stop transmitting. Once stopped, further
    /// attempts to operate on a stream will yield `ClosedStream` errors.
    pub fn stop(&mut self, error_code: VarInt) -> Result<(), ClosedStream> {
        let mut entry = match self.state.recv.entry(self.id) {
            hash_map::Entry::Occupied(s) => s,
            hash_map::Entry::Vacant(_) => return Err(ClosedStream { _private: () }),
        };
        let stream = get_or_insert_recv(entry.get_mut(), self.state.stream_receive_window);

        let (read_credits, stop_sending) = stream.stop()?;
        if stop_sending.should_transmit() {
            self.pending.stop_sending.push(frame::StopSending {
                id: self.id,
                error_code,
            });
        }

        // We need to keep stopped streams around until they're finished or reset so we can update
        // connection-level flow control to account for discarded data. Otherwise, we can discard
        // state immediately.
        if !stream.final_offset_unknown() {
            let recv = entry.remove().expect("must have recv when stopping");
            self.state.stream_recv_freed(self.id, recv);
        }

        if self.state.add_read_credits(read_credits).should_transmit() {
            self.pending.max_data = true;
        }

        Ok(())
    }

    /// Check whether this stream has been reset by the peer, returning the reset error code if so
    ///
    /// After returning `Ok(Some(_))` once, stream state will be discarded and all future calls will
    /// return `Err(ClosedStream)`.
    pub fn received_reset(&mut self) -> Result<Option<VarInt>, ClosedStream> {
        let hash_map::Entry::Occupied(entry) = self.state.recv.entry(self.id) else {
            return Err(ClosedStream { _private: () });
        };
        let Some(s) = entry.get().as_ref().and_then(|s| s.as_open_recv()) else {
            return Ok(None);
        };
        if s.stopped {
            return Err(ClosedStream { _private: () });
        }
        let Some(code) = s.reset_code() else {
            return Ok(None);
        };
        // Data that a smaller reliable size stopped from being delivered is credited with the
        // stream
        let unread = s.unread_before_truncation();

        // Clean up state after application observes the reset, since there's no reason for the
        // application to attempt to read or stop the stream once it knows it's reset
        let (_, recv) = entry.remove_entry();
        self.state
            .stream_recv_freed(self.id, recv.expect("must have recv on reset"));
        self.state.queue_max_stream_id(self.pending);
        if self.state.add_read_credits(unread).should_transmit() {
            self.pending.max_data = true;
        }

        Ok(Some(code))
    }

    /// Override [`TransportConfig::stream_receive_window()`] for this stream
    ///
    /// Useful when streams on the same connection have different flow control needs, such as
    /// raising the window on a large transfer for higher throughput without letting other streams
    /// buffer as much, or lowering it (down to `0`) to throttle or pause a stream that the
    /// application is not ready to read from yet.
    ///
    /// Lowering the window does not retract credit already advertised to the peer, so data up to
    /// that limit may still arrive, and no new credit is issued until reads consume the excess.
    ///
    /// [`TransportConfig::stream_receive_window()`]: crate::TransportConfig::stream_receive_window
    pub fn set_window(&mut self, window: VarInt) -> Result<(), ClosedStream> {
        let hash_map::Entry::Occupied(mut entry) = self.state.recv.entry(self.id) else {
            return Err(ClosedStream { _private: () });
        };
        let stream = get_or_insert_recv(entry.get_mut(), self.state.stream_receive_window);
        if stream.stopped {
            return Err(ClosedStream { _private: () });
        }
        if stream.set_window(window.into()).should_transmit() {
            self.pending.max_stream_data.insert(self.id);
        }
        Ok(())
    }
}

/// Access to streams
pub struct SendStream<'a> {
    pub(super) id: StreamId,
    pub(super) state: &'a mut StreamsState,
    pub(super) pending: &'a mut Retransmits,
    pub(super) conn_state: &'a super::State,
}

#[allow(clippy::needless_lifetimes)] // Needed for cfg(fuzzing)
impl<'a> SendStream<'a> {
    #[cfg(fuzzing)]
    pub fn new(
        id: StreamId,
        state: &'a mut StreamsState,
        pending: &'a mut Retransmits,
        conn_state: &'a super::State,
    ) -> Self {
        Self {
            id,
            state,
            pending,
            conn_state,
        }
    }

    /// Send data on the given stream
    ///
    /// Returns the number of bytes successfully written.
    pub fn write(&mut self, data: &[u8]) -> Result<usize, WriteError> {
        let prefix_len = self.write_limit_or_mark_blocked()?.min(data.len());
        self.write_immediate(Bytes::copy_from_slice(&data[..prefix_len]));
        Ok(prefix_len)
    }

    /// Send data on the given stream
    ///
    /// Returns the number of bytes and chunks successfully written.
    /// Note that this method might also write a partial chunk. In this case
    /// [`Written::chunks`] will not count this chunk as fully written. However
    /// the chunk will be advanced and contain only non-written data after the call.
    pub fn write_chunks(&mut self, data: &mut [Bytes]) -> Result<Written, WriteError> {
        let write_limit = self.write_limit_or_mark_blocked()?;
        let mut written = Written::default();
        for chunk in data {
            let prefix = chunk.split_to(chunk.len().min(write_limit - written.bytes));
            written.bytes += prefix.len();
            debug_assert!(written.bytes <= write_limit);
            self.write_immediate(prefix);

            if chunk.is_empty() {
                written.chunks += 1;
            } else {
                break;
            }
        }
        Ok(written)
    }

    /// Get a non-zero [`write_limit()`][1] value, or call [`mark_blocked()`][2] and return
    /// [`WriteError::Blocked`]
    ///
    /// [1]: Self::write_limit
    /// [2]: Self::mark_blocked
    pub fn write_limit_or_mark_blocked(&mut self) -> Result<usize, WriteError> {
        let limit = self.write_limit()?;
        if limit == 0 {
            self.mark_blocked();
            return Err(WriteError::Blocked);
        }
        Ok(limit)
    }

    /// Get how many bytes could be written immediately
    ///
    /// Always returns `Ok(0)` if blocked, never returns `WriteError::Blocked`.
    pub fn write_limit(&self) -> Result<usize, WriteError> {
        if self.conn_state.is_closed() {
            return Ok(0);
        }

        let connection_limit = self.state.write_limit();
        let stream_limit = match self.state.send.get(&self.id) {
            None => return Err(WriteError::ClosedStream),
            Some(Some(stream)) => stream.write_limit()?,
            Some(None) => self.state.max_send_data(self.id).into(),
        };
        Ok(connection_limit.min(stream_limit) as usize)
    }

    /// Ensure that a [`StreamEvent::Writable`] event is emitted once [`write_limit`][2]
    /// transitions from `Ok(0)` to a non-zero value
    ///
    /// # Panics
    ///
    /// Panics if `self.write_limit() != Ok(0)`.
    ///
    /// [2]: Self::write_limit
    pub fn mark_blocked(&mut self) {
        assert_eq!(
            self.write_limit(),
            Ok(0),
            "Called mark_blocked when write_limit is not Ok(0)"
        );

        if self.conn_state.is_closed() {
            trace!(%self.id, "write blocked; connection draining");
            return;
        }

        let connection_limit = self.state.write_limit();

        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .unwrap() // Unwrap safety: write_limit() would have returned Err(ClosedStream)
            .get_or_insert_with(|| Send::new(max_send_data));

        if connection_limit == 0 {
            trace!(
                stream = %self.id, max_data = self.state.max_data, data_sent = self.state.data_sent,
                "write blocked by connection-level flow control or send window"
            );
            if !stream.connection_blocked {
                stream.connection_blocked = true;
                self.state.connection_blocked.push(self.id);
            }
            // Only report blocking on the peer's limit, not on our own send window
            if self.state.data_sent == self.state.max_data
                && self.state.data_blocked_limit != Some(self.state.max_data)
            {
                self.state.data_blocked_limit = Some(self.state.max_data);
                self.pending.data_blocked = true;
            }
        } else if stream.data_blocked_limit != Some(stream.max_data) {
            stream.data_blocked_limit = Some(stream.max_data);
            self.pending.stream_data_blocked.insert(self.id);
        }
    }

    /// Immediately write the entirety of `chunk` on the given stream, which must fit within
    /// `write_limit`
    ///
    /// # Panics
    ///
    /// Panics if `self.write_limit()` is `Err` or less than `chunk.len()`.
    pub fn write_immediate(&mut self, chunk: Bytes) {
        assert!(
            self.write_limit()
                .is_ok_and(|write_limit| write_limit >= chunk.len()),
            "Called write_immediate when write_limit is Err or less than chunk.len()"
        );

        if chunk.is_empty() {
            return;
        }

        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .unwrap() // Unwrap safety: would have already panicked or short-circuited
            .get_or_insert_with(|| Send::new(max_send_data));

        let was_pending = stream.is_pending();
        self.state.data_sent += chunk.len() as u64;
        self.state.buffered_data += chunk.len() as u64;
        trace!(stream = %self.id, "wrote {} bytes", chunk.len());
        stream.pending.write(chunk);
        if !was_pending {
            self.state.pending.push_pending(self.id, stream.priority);
        }
    }

    /// Check if this stream was stopped, get the reason if it was
    pub fn stopped(&self) -> Result<Option<VarInt>, ClosedStream> {
        match self.state.send.get(&self.id).as_ref() {
            Some(Some(s)) => Ok(s.stop_reason),
            Some(None) => Ok(None),
            None => Err(ClosedStream { _private: () }),
        }
    }

    /// Finish a send stream, signalling that no more data will be sent.
    ///
    /// If this fails, no [`StreamEvent::Finished`] will be generated.
    ///
    /// [`StreamEvent::Finished`]: crate::StreamEvent::Finished
    pub fn finish(&mut self) -> Result<(), FinishError> {
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .ok_or(FinishError::ClosedStream)?
            .get_or_insert_with(|| Send::new(max_send_data));

        let was_pending = stream.is_pending();
        stream.finish()?;
        if !was_pending {
            self.state.pending.push_pending(self.id, stream.priority);
        }

        Ok(())
    }

    /// Abandon transmitting data on a stream
    ///
    /// After [`reset_at()`](Self::reset_at), this abandons the remaining reliable data too, and
    /// fails if `error_code` differs.
    ///
    /// # Panics
    /// - when applied to a receive stream
    pub fn reset(&mut self, error_code: VarInt) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .ok_or(ClosedStream { _private: () })?
            .get_or_insert_with(|| Send::new(max_send_data));

        match stream.state {
            SendState::Ready | SendState::DataSent { .. } => {}
            SendState::ResetAtSent { reliable_size, .. } if reliable_size > 0 => {
                // RESET_STREAM_AT with a reliable size of zero is equivalent to RESET_STREAM, and
                // keeps the final size of the earlier RESET_STREAM_AT
                return self
                    .reset_at(error_code, 0)
                    .map_err(|_| ClosedStream { _private: () });
            }
            SendState::ResetSent | SendState::ResetAtSent { .. } => {
                // Redundant reset call
                return Err(ClosedStream { _private: () });
            }
        }

        // Restore the portion of the send window consumed by the data that we aren't about to
        // send. We leave flow control alone because the peer's responsible for issuing additional
        // credit based on the final offset communicated in the RESET_STREAM frame we send.
        self.state.buffered_data -= stream.pending.buffered();
        stream.reset();
        self.pending.reset_stream.push((self.id, error_code, None));

        // Don't reopen an already-closed stream we haven't forgotten yet
        Ok(())
    }

    /// Abandon transmitting data on a stream, except for the first `reliable_size` bytes
    ///
    /// Sends a RESET_STREAM_AT frame, defined by [draft-ietf-quic-reliable-stream-reset]. Data
    /// before `reliable_size` is still retransmitted until acknowledged.
    ///
    /// This is useful when a stream starts with data the peer needs even if the rest of the stream
    /// is abandoned, such as a header saying what the stream is for. After a plain
    /// [`reset()`](Self::reset), the peer may never receive that header, and so can't tell which
    /// stream was reset. For example, WebTransport over HTTP/3 uses this to deliver the session ID
    /// at the start of each stream.
    ///
    /// May be called again to shrink the reliable size. The error code must stay the same.
    ///
    /// Requires the peer to accept reliable stream resets, see
    /// [`Connection::peer_supports_reset_stream_at()`].
    ///
    /// [draft-ietf-quic-reliable-stream-reset]: https://datatracker.ietf.org/doc/draft-ietf-quic-reliable-stream-reset/
    /// [`Connection::peer_supports_reset_stream_at()`]: crate::Connection::peer_supports_reset_stream_at
    pub fn reset_at(&mut self, error_code: VarInt, reliable_size: u64) -> Result<(), ResetAtError> {
        if !self.state.peer_reset_stream_at {
            return Err(ResetAtError::Unsupported);
        }
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .ok_or(ResetAtError::ClosedStream)?
            .get_or_insert_with(|| Send::new(max_send_data));

        match stream.state {
            SendState::Ready | SendState::DataSent { .. } => {}
            SendState::ResetSent => return Err(ResetAtError::ClosedStream),
            SendState::ResetAtSent {
                error_code: sent_error_code,
                reliable_size: sent_reliable_size,
                ..
            } => {
                if error_code != sent_error_code {
                    return Err(ResetAtError::ErrorCodeChanged);
                }
                if reliable_size == sent_reliable_size {
                    // Redundant reset call
                    return Ok(());
                }
            }
        }
        // After an earlier RESET_STREAM_AT, only data before its reliable size remains
        if reliable_size > stream.offset() {
            return Err(ResetAtError::ReliableSizeTooLarge);
        }

        // Restore the portion of the send window consumed by data that we won't send
        let buffered = stream.pending.buffered();
        stream.reset_at(error_code, reliable_size);
        self.state.buffered_data -= buffered - stream.pending.buffered();
        self.pending
            .reset_stream
            .push((self.id, error_code, Some(reliable_size)));
        Ok(())
    }

    /// Set the priority of a stream
    ///
    /// # Panics
    /// - when applied to a receive stream
    pub fn set_priority(&mut self, priority: i32) -> Result<(), ClosedStream> {
        let max_send_data = self.state.max_send_data(self.id);
        let stream = self
            .state
            .send
            .get_mut(&self.id)
            .ok_or(ClosedStream { _private: () })?
            .get_or_insert_with(|| Send::new(max_send_data));

        stream.priority = priority;
        Ok(())
    }

    /// Get the priority of a stream
    ///
    /// # Panics
    /// - when applied to a receive stream
    pub fn priority(&self) -> Result<i32, ClosedStream> {
        let stream = self
            .state
            .send
            .get(&self.id)
            .ok_or(ClosedStream { _private: () })?;

        Ok(stream.as_ref().map(|s| s.priority).unwrap_or_default())
    }
}

/// A queue of streams with pending outgoing data, sorted by priority
struct PendingStreamsQueue {
    streams: BinaryHeap<PendingStream>,
    /// The next stream to write out. This is `Some` when `TransportConfig::send_fairness(false)` and writing a stream is
    /// interrupted while the stream still has some pending data. See `reinsert_pending()`.
    next: Option<PendingStream>,
    /// A monotonically decreasing counter, used to implement round-robin scheduling for streams of the same priority.
    /// Underflowing is not a practical concern, as it is initialized to u64::MAX and only decremented by 1 in `push_pending`
    recency: u64,
}

impl PendingStreamsQueue {
    fn new() -> Self {
        Self {
            streams: BinaryHeap::new(),
            next: None,
            recency: u64::MAX,
        }
    }

    /// Reinsert a stream that was pending and still contains unsent data.
    fn reinsert_pending(&mut self, id: StreamId, priority: i32) {
        assert!(self.next.is_none());

        self.next = Some(PendingStream {
            priority,
            recency: self.recency, // the value here doesn't really matter
            id,
        });
    }

    /// Push a pending stream ID with the given priority, queued after any already-queued streams for the priority
    fn push_pending(&mut self, id: StreamId, priority: i32) {
        // Note that in the case where fairness is disabled, if we have a reinserted stream we don't
        // bump it even if priority > next.priority. In order to minimize fragmentation we
        // always try to complete a stream once part of it has been written.

        // As the recency counter is monotonically decreasing, we know that using its value to sort this stream will queue it
        // after all other queued streams of the same priority.
        // This is enough to implement round-robin scheduling for streams that are still pending even after being handled,
        // as in that case they are removed from the `BinaryHeap`, handled, and then immediately reinserted.
        self.recency -= 1;
        self.streams.push(PendingStream {
            priority,
            recency: self.recency,
            id,
        });
    }

    fn pop(&mut self) -> Option<PendingStream> {
        self.next.take().or_else(|| self.streams.pop())
    }

    fn clear(&mut self) {
        self.next = None;
        self.streams.clear();
    }

    fn iter(&self) -> impl Iterator<Item = &PendingStream> {
        self.next.iter().chain(self.streams.iter())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.streams.len() + self.next.is_some() as usize
    }
}

/// The [`StreamId`] of a stream with pending data queued, ordered by its priority and recency
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PendingStream {
    /// The priority of the stream
    // Note that this field should be kept above the `recency` field, in order for the `Ord` derive to be correct
    // (See https://doc.rust-lang.org/stable/std/cmp/trait.Ord.html#derivable)
    priority: i32,
    /// A tie-breaker for streams of the same priority, used to improve fairness by implementing round-robin scheduling:
    /// Larger values are prioritized, so it is initialised to `u64::MAX`, and when a stream writes data, we know
    /// that it currently has the highest recency value, so it is deprioritized by setting its recency to 1 less than the
    /// previous lowest recency value, such that all other streams of this priority will get processed once before we get back
    /// round to this one
    recency: u64,
    /// The ID of the stream
    // The way this type is used ensures that every instance has a unique `recency` value, so this field should be kept below
    // the `priority` and `recency` fields, so that it does not interfere with the behaviour of the `Ord` derive
    id: StreamId,
}

/// Application events about streams
#[derive(Debug, PartialEq, Eq)]
pub enum StreamEvent {
    /// One or more new streams has been opened and can be accepted
    ///
    /// A separate [`StreamEvent::Readable`] is emitted once data arrives.
    Opened {
        /// Directionality for which streams have been opened
        dir: Dir,
    },
    /// A currently open stream likely has data or errors waiting to be read
    Readable {
        /// Which stream is now readable
        id: StreamId,
    },
    /// A formerly write-blocked stream might be ready for a write or have been stopped
    ///
    /// Only generated for streams that are currently open.
    Writable {
        /// Which stream is now writable
        id: StreamId,
    },
    /// A finished stream has been fully acknowledged or stopped
    Finished {
        /// Which stream has been finished
        id: StreamId,
    },
    /// The peer asked us to stop sending on an outgoing stream
    Stopped {
        /// Which stream has been stopped
        id: StreamId,
        /// Error code supplied by the peer
        error_code: VarInt,
    },
    /// At least one new stream of a certain directionality may be opened
    Available {
        /// Directionality for which streams are newly available
        dir: Dir,
    },
}

/// Indicates whether a frame needs to be transmitted
///
/// This type wraps around bool and uses the `#[must_use]` attribute in order
/// to prevent accidental loss of the frame transmission requirement.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[must_use = "A frame might need to be enqueued"]
pub struct ShouldTransmit(bool);

impl ShouldTransmit {
    /// Returns whether a frame should be transmitted
    pub fn should_transmit(self) -> bool {
        self.0
    }
}

/// Error indicating that a stream has not been opened or has already been finished or reset
#[derive(Debug, Default, Error, Clone, PartialEq, Eq)]
#[error("closed stream")]
pub struct ClosedStream {
    _private: (),
}

impl From<ClosedStream> for io::Error {
    fn from(x: ClosedStream) -> Self {
        Self::new(io::ErrorKind::NotConnected, x)
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum StreamHalf {
    Send,
    Recv,
}
