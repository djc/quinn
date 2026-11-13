use std::{collections::VecDeque, ops::Range};

use bytes::{Buf, Bytes};

use crate::{VarInt, range_set::RangeSet};

/// Buffer of outgoing retransmittable stream data
#[derive(Default, Debug)]
pub(super) struct SendBuffer {
    /// Data queued by the application but not yet acknowledged. May or may not have been sent.
    unacked_segments: VecDeque<Bytes>,
    /// Total size of `unacked_segments`
    unacked_len: usize,
    /// Acknowledged bytes removed from the first segment's view but still held by its allocation
    front_trimmed: usize,
    /// Abandoned bytes removed from the last segment's view by `truncate` but still held by its
    /// allocation
    back_trimmed: usize,
    /// The first offset that hasn't been written by the application, i.e. the offset past the end of `unacked`
    offset: u64,
    /// The first offset that hasn't been sent
    ///
    /// Always lies in (offset - unacked.len())..offset
    unsent: u64,
    /// Acknowledged ranges which couldn't be discarded yet as they don't include the earliest
    /// offset in `unacked`
    // TODO: Recover storage from these by compacting (#700)
    acks: RangeSet,
    /// Previously transmitted ranges deemed lost
    retransmits: RangeSet,
    /// Segment `get` found last
    ///
    /// Data is mostly sent in order, so lookups start there rather than walk the whole buffer.
    /// `ack` keeps its offset at or above the first unacknowledged offset.
    cursor: Cursor,
}

impl SendBuffer {
    /// Construct an empty buffer at the initial offset
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Append application data to the end of the stream
    pub(super) fn write(&mut self, data: Bytes) {
        self.unacked_len += data.len();
        self.offset += data.len() as u64;
        self.unacked_segments.push_back(data);
    }

    /// Discard a range of acknowledged stream data
    pub(super) fn ack(&mut self, mut range: Range<u64>) {
        // Clamp the range to data which is still tracked
        let base_offset = self.offset - self.unacked_len as u64;
        range.start = base_offset.max(range.start).min(self.offset);
        range.end = base_offset.max(range.end).min(self.offset);

        if range.start == base_offset && self.acks.is_empty() {
            // Acknowledgements mostly arrive in order: skip the range set
            self.advance((range.end - range.start) as usize);
            return;
        }

        self.acks.insert(range);

        while self.acks.min() == Some(self.offset - self.unacked_len as u64) {
            let prefix = self.acks.pop_min().unwrap();
            self.advance((prefix.end - prefix.start) as usize);
        }
    }

    /// Compute the next range to transmit on this stream and update state to account for that
    /// transmission.
    ///
    /// `max_len` here includes the space which is available to transmit the
    /// offset and length of the data to send. The caller has to guarantee that
    /// there is at least enough space available to write maximum-sized metadata
    /// (8 byte offset + 8 byte length).
    ///
    /// The method returns a tuple:
    /// - The first return value indicates the range of data to send
    /// - The second return value indicates whether the length needs to be encoded
    ///   in the STREAM frames metadata (`true`), or whether it can be omitted
    ///   since the selected range will fill the whole packet.
    pub(super) fn poll_transmit(&mut self, mut max_len: usize) -> (Range<u64>, bool) {
        debug_assert!(max_len >= 8 + 8);
        let mut encode_length = false;

        if let Some(range) = self.retransmits.pop_min() {
            // Retransmit sent data

            // When the offset is known, we know how many bytes are required to encode it.
            // Offset 0 requires no space
            if range.start != 0 {
                max_len -= VarInt::size(unsafe { VarInt::from_u64_unchecked(range.start) });
            }
            if range.end - range.start < max_len as u64 {
                encode_length = true;
                max_len -= 8;
            }

            let end = range.end.min((max_len as u64).saturating_add(range.start));
            if end != range.end {
                self.retransmits.insert(end..range.end);
            }
            return (range.start..end, encode_length);
        }

        // Transmit new data

        // When the offset is known, we know how many bytes are required to encode it.
        // Offset 0 requires no space
        if self.unsent != 0 {
            max_len -= VarInt::size(unsafe { VarInt::from_u64_unchecked(self.unsent) });
        }
        if self.offset - self.unsent < max_len as u64 {
            encode_length = true;
            max_len -= 8;
        }

        let end = self
            .offset
            .min((max_len as u64).saturating_add(self.unsent));
        let result = self.unsent..end;
        self.unsent = end;
        (result, encode_length)
    }

    /// Returns data which is associated with a range
    ///
    /// This function can return a subset of the range, if the data is stored
    /// in noncontiguous fashion in the send buffer. In this case callers
    /// should call the function again with an incremented start offset to
    /// retrieve more data.
    pub(super) fn get(&mut self, offsets: Range<u64>) -> &[u8] {
        let base_offset = self.offset - self.unacked_len as u64;
        debug_assert!(
            offsets.start >= base_offset,
            "acknowledged data requested: {offsets:?}, base {base_offset}"
        );
        if offsets.start < base_offset {
            return &[];
        }

        // New data follows the segment found last; retransmits of earlier data walk from the front
        let mut cursor = match self.cursor {
            cursor if cursor.offset <= offsets.start => cursor,
            _ => Cursor {
                index: 0,
                offset: base_offset,
            },
        };
        while let Some(segment) = self.unacked_segments.get(cursor.index) {
            if offsets.start < cursor.offset + segment.len() as u64 {
                self.cursor = cursor;
                let segment = &self.unacked_segments[cursor.index];
                let start = (offsets.start - cursor.offset) as usize;
                let end = (offsets.end - cursor.offset) as usize;

                return &segment[start..end.min(segment.len())];
            }
            cursor.offset += segment.len() as u64;
            cursor.index += 1;
        }

        &[]
    }

    /// Drop `to_advance` bytes from the front of the unacknowledged data
    fn advance(&mut self, mut to_advance: usize) {
        self.unacked_len -= to_advance;
        while to_advance > 0 {
            let front = self
                .unacked_segments
                .front_mut()
                .expect("Expected buffered data");

            if front.len() <= to_advance {
                to_advance -= front.len();
                self.unacked_segments.pop_front();
                self.front_trimmed = 0;
                if self.unacked_segments.is_empty() {
                    self.back_trimmed = 0;
                }
                self.cursor.index = self.cursor.index.saturating_sub(1);

                if self.unacked_segments.len() * 4 < self.unacked_segments.capacity() {
                    self.unacked_segments.shrink_to_fit();
                }
            } else {
                front.advance(to_advance);
                self.front_trimmed += to_advance;
                to_advance = 0;
            }
        }
        if self.cursor.index == 0 {
            self.cursor.offset = self.offset - self.unacked_len as u64;
        }
    }

    /// Release abandoned data while preserving the final offset for RESET_STREAM
    pub(super) fn discard(&mut self) {
        *self = Self {
            offset: self.offset,
            unsent: self.offset,
            ..Self::default()
        };
    }

    /// Release data at or past `end`, preserving the data before it for RESET_STREAM_AT
    ///
    /// The caller tracks the final size of the stream, which may exceed `end`.
    ///
    /// Segments are released whole, as they are when their data is acknowledged: a segment that
    /// `end` falls into is kept until the data before `end` is acknowledged, and is never copied.
    /// An application can therefore still tell from the release of a buffer it wrote that none
    /// of its data is going to be sent anymore.
    pub(super) fn truncate(&mut self, end: u64) {
        debug_assert!(end <= self.offset);
        let base_offset = self.offset - self.unacked_len as u64;
        if end <= base_offset {
            // Everything we must still deliver has been acknowledged
            *self = Self {
                offset: end,
                unsent: end,
                ..Self::default()
            };
            return;
        }

        let last = self.unacked_segments.len() - 1;
        let mut keep = (end - base_offset) as usize;
        let mut segments = 0;
        for (i, segment) in self.unacked_segments.iter_mut().enumerate() {
            segments = i + 1;
            if segment.len() >= keep {
                // The abandoned suffix stays allocated along with the data before it
                let trimmed = segment.len() - keep;
                segment.truncate(keep);
                self.back_trimmed = match i == last {
                    // A previous call may have trimmed this segment already
                    true => self.back_trimmed + trimmed,
                    false => trimmed,
                };
                break;
            }
            keep -= segment.len();
        }
        self.unacked_segments.truncate(segments);
        self.unacked_len = (end - base_offset) as usize;
        self.offset = end;
        self.unsent = self.unsent.min(end);
        self.acks.remove(end..u64::MAX);
        self.retransmits.remove(end..u64::MAX);
    }

    /// Queue a range of sent but unacknowledged data to be retransmitted
    pub(super) fn retransmit(&mut self, mut range: Range<u64>) {
        // Data truncated by RESET_STREAM_AT is never retransmitted
        range.end = range.end.min(self.offset);
        debug_assert!(range.end <= self.unsent, "unsent data can't be lost");
        self.retransmits.insert(range);
    }

    pub(super) fn retransmit_all_for_0rtt(&mut self) {
        debug_assert_eq!(self.offset, self.unacked_len as u64);
        self.unsent = 0;
    }

    /// First stream offset unwritten by the application, i.e. the offset that the next write will
    /// begin at
    pub(super) fn offset(&self) -> u64 {
        self.offset
    }

    /// Whether all sent data has been acknowledged
    pub(super) fn is_fully_acked(&self) -> bool {
        self.unacked_len == 0
    }

    /// Whether there's data to send
    ///
    /// There may be sent unacknowledged data even when this is false.
    pub(super) fn has_unsent_data(&self) -> bool {
        self.unsent != self.offset || !self.retransmits.is_empty()
    }

    /// Bytes still retained from application writes, including acknowledged and abandoned data
    pub(super) fn buffered(&self) -> u64 {
        (self.unacked_len + self.front_trimmed + self.back_trimmed) as u64
    }
}

/// Position of a segment in `SendBuffer::unacked_segments`
#[derive(Default, Debug, Clone, Copy)]
struct Cursor {
    /// Index in `unacked_segments`
    index: usize,
    /// Stream offset of the segment's first byte
    offset: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_with_length() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world!";
        buf.write(MSG.into());
        // 0 byte offset => 19 bytes left => 13 byte data isn't enough
        // with 8 bytes reserved for length 11 payload bytes will fit
        assert_eq!(buf.poll_transmit(19), (0..11, true));
        assert_eq!(
            buf.poll_transmit(MSG.len() + 16 - 11),
            (11..MSG.len() as u64, true)
        );
        assert_eq!(
            buf.poll_transmit(58),
            (MSG.len() as u64..MSG.len() as u64, true)
        );
    }

    #[test]
    fn fragment_without_length() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world with some extra data!";
        buf.write(MSG.into());
        // 0 byte offset => 19 bytes left => can be filled by 34 bytes payload
        assert_eq!(buf.poll_transmit(19), (0..19, false));
        assert_eq!(
            buf.poll_transmit(MSG.len() - 19 + 1),
            (19..MSG.len() as u64, false)
        );
        assert_eq!(
            buf.poll_transmit(58),
            (MSG.len() as u64..MSG.len() as u64, true)
        );
    }

    #[test]
    fn reserves_encoded_offset() {
        let mut buf = SendBuffer::new();

        // Pretend we have more than 1 GB of data in the buffer
        let chunk: Bytes = Bytes::from_static(&[0; 1024 * 1024]);
        for _ in 0..1025 {
            buf.write(chunk.clone());
        }

        const SIZE1: u64 = 64;
        const SIZE2: u64 = 16 * 1024;
        const SIZE3: u64 = 1024 * 1024 * 1024;

        // Offset 0 requires no space
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        buf.retransmit(0..16);
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        let mut transmitted = 16u64;

        // Offset 16 requires 1 byte
        assert_eq!(
            buf.poll_transmit((SIZE1 - transmitted + 1) as usize),
            (transmitted..SIZE1, false)
        );
        buf.retransmit(transmitted..SIZE1);
        assert_eq!(
            buf.poll_transmit((SIZE1 - transmitted + 1) as usize),
            (transmitted..SIZE1, false)
        );
        transmitted = SIZE1;

        // Offset 64 requires 2 bytes
        assert_eq!(
            buf.poll_transmit((SIZE2 - transmitted + 2) as usize),
            (transmitted..SIZE2, false)
        );
        buf.retransmit(transmitted..SIZE2);
        assert_eq!(
            buf.poll_transmit((SIZE2 - transmitted + 2) as usize),
            (transmitted..SIZE2, false)
        );
        transmitted = SIZE2;

        // Offset 16384 requires requires 4 bytes
        assert_eq!(
            buf.poll_transmit((SIZE3 - transmitted + 4) as usize),
            (transmitted..SIZE3, false)
        );
        buf.retransmit(transmitted..SIZE3);
        assert_eq!(
            buf.poll_transmit((SIZE3 - transmitted + 4) as usize),
            (transmitted..SIZE3, false)
        );
        transmitted = SIZE3;

        // Offset 1GB requires 8 bytes
        assert_eq!(
            buf.poll_transmit(chunk.len() + 8),
            (transmitted..transmitted + chunk.len() as u64, false)
        );
        buf.retransmit(transmitted..transmitted + chunk.len() as u64);
        assert_eq!(
            buf.poll_transmit(chunk.len() + 8),
            (transmitted..transmitted + chunk.len() as u64, false)
        );
    }

    #[test]
    fn multiple_segments() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world!";
        const MSG_LEN: u64 = MSG.len() as u64;

        const SEG1: &[u8] = b"He";
        buf.write(SEG1.into());
        const SEG2: &[u8] = b"llo,";
        buf.write(SEG2.into());
        const SEG3: &[u8] = b" w";
        buf.write(SEG3.into());
        const SEG4: &[u8] = b"o";
        buf.write(SEG4.into());
        const SEG5: &[u8] = b"rld!";
        buf.write(SEG5.into());

        assert_eq!(aggregate_unacked(&buf), MSG);

        assert_eq!(buf.poll_transmit(16), (0..8, true));
        assert_eq!(buf.get(0..5), SEG1);
        assert_eq!(buf.get(2..8), SEG2);
        assert_eq!(buf.get(6..8), SEG3);

        assert_eq!(buf.poll_transmit(16), (8..MSG_LEN, true));
        assert_eq!(buf.get(8..MSG_LEN), SEG4);
        assert_eq!(buf.get(9..MSG_LEN), SEG5);

        assert_eq!(buf.poll_transmit(42), (MSG_LEN..MSG_LEN, true));

        // Now drain the segments
        buf.ack(0..1);
        assert_eq!(aggregate_unacked(&buf), &MSG[1..]);
        buf.ack(0..3);
        assert_eq!(aggregate_unacked(&buf), &MSG[3..]);
        buf.ack(3..5);
        assert_eq!(aggregate_unacked(&buf), &MSG[5..]);
        buf.ack(7..9);
        assert_eq!(aggregate_unacked(&buf), &MSG[5..]);
        buf.ack(4..7);
        assert_eq!(aggregate_unacked(&buf), &MSG[9..]);
        buf.ack(0..MSG_LEN);
        assert_eq!(aggregate_unacked(&buf), &[] as &[u8]);
    }

    #[test]
    fn get_across_acks_and_retransmits() {
        let mut buf = SendBuffer::new();
        for segment in [&b"abc"[..], b"def", b"ghi", b"jkl"] {
            buf.write(segment.into());
        }
        assert_eq!(buf.poll_transmit(64), (0..12, true));

        assert_eq!(buf.get(7..12), b"hi");
        assert_eq!(buf.get(1..12), b"bc");
        assert_eq!(buf.get(10..12), b"kl");

        buf.ack(0..4);
        assert_eq!(buf.get(10..12), b"kl");
        assert_eq!(buf.get(4..12), b"ef");

        buf.ack(4..10);
        assert_eq!(buf.get(10..12), b"kl");
        buf.ack(10..11);
        assert_eq!(buf.get(11..12), b"l");
    }

    #[test]
    fn retransmit() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world with extra data!";
        buf.write(MSG.into());
        // Transmit two frames
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert_eq!(buf.poll_transmit(16), (16..23, true));
        // Lose the first, but not the second
        buf.retransmit(0..16);
        // Ensure we only retransmit the lost frame, then continue sending fresh data
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert_eq!(buf.poll_transmit(16), (23..MSG.len() as u64, true));
        // Lose the second frame
        buf.retransmit(16..23);
        assert_eq!(buf.poll_transmit(16), (16..23, true));
    }

    #[test]
    fn ack() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world!";
        buf.write(MSG.into());
        assert_eq!(buf.poll_transmit(16), (0..8, true));
        buf.ack(0..8);
        assert_eq!(aggregate_unacked(&buf), &MSG[8..]);
    }

    #[test]
    fn reordered_ack() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world with extra data!";
        buf.write(MSG.into());
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert_eq!(buf.poll_transmit(16), (16..23, true));
        buf.ack(16..23);
        assert_eq!(aggregate_unacked(&buf), MSG);
        buf.ack(0..16);
        assert_eq!(aggregate_unacked(&buf), &MSG[23..]);
        assert!(buf.acks.is_empty());
    }

    #[test]
    fn ack_in_and_out_of_order() {
        let mut buf = SendBuffer::new();
        let data: Vec<u8> = (0..20_000u32).map(|n| (n * 7 % 251) as u8).collect();
        let mut written = 0;
        let mut acked = 0;
        for round in 0..400usize {
            let len = 1 + round * 13 % 97;
            if written + len <= data.len() {
                buf.write(Bytes::copy_from_slice(&data[written..written + len]));
                written += len;
            }
            let read = |buf: &mut SendBuffer, range: Range<u64>| {
                let mut start = range.start;
                let mut out = Vec::new();
                while start < range.end {
                    let piece = buf.get(start..range.end).to_vec();
                    assert!(!piece.is_empty(), "round {round}: nothing at {start}");
                    start += piece.len() as u64;
                    out.extend_from_slice(&piece);
                }
                out
            };
            let ahead = (acked + round * 31 % 150).min(written);
            assert_eq!(
                read(&mut buf, acked as u64..ahead as u64),
                &data[acked..ahead],
                "round {round}: from the front"
            );
            let back = acked + (ahead - acked) / 3;
            assert_eq!(
                read(&mut buf, back as u64..ahead as u64),
                &data[back..ahead],
                "round {round}: behind the last lookup"
            );
            if round % 3 == 0 {
                let skip = (acked + 5).min(written);
                let end = (skip + 40).min(written);
                buf.ack(skip as u64..end as u64);
                buf.ack(acked as u64..skip as u64);
                acked = end;
            } else {
                let end = (acked + round % 50).min(written);
                buf.ack(acked as u64..end as u64);
                acked = end;
            }
            assert_eq!(
                aggregate_unacked(&buf),
                &data[acked..written],
                "round {round}"
            );
        }
    }

    #[test]
    fn truncate() {
        let mut buf = SendBuffer::new();
        buf.write(Bytes::from_static(b"Hello, "));
        let tail = Bytes::from_static(b"world with extra data!");
        let (tail_ptr, tail_len) = (tail.as_ptr(), tail.len() as u64);
        buf.write(tail);
        assert_eq!(buf.poll_transmit(16), (0..16, false));
        assert_eq!(buf.poll_transmit(16), (16..23, true));
        buf.ack(16..23);

        // Keep "Hello, wor"
        buf.truncate(10);
        assert_eq!(buf.offset(), 10);
        assert_eq!(aggregate_unacked(&buf), b"Hello, wor");
        assert_eq!(buf.unacked_segments.len(), 2);
        // The segment that the truncation point falls into is kept whole, and not copied
        assert_eq!(buf.unacked_segments[1].as_ptr(), tail_ptr);
        assert_eq!(buf.buffered(), 7 + tail_len);
        assert!(buf.acks.is_empty());
        assert!(!buf.has_unsent_data());

        // Data past the truncation point is neither retransmitted nor acknowledged
        buf.retransmit(0..16);
        assert_eq!(buf.poll_transmit(32), (0..10, true));
        assert!(!buf.has_unsent_data());
        buf.ack(4..16);
        assert!(!buf.is_fully_acked());
        buf.ack(0..4);
        assert!(buf.is_fully_acked());
        assert_eq!(buf.buffered(), 0);
    }

    #[test]
    fn truncate_releases_whole_segments() {
        let mut buf = SendBuffer::new();
        for segment in [b"0123", b"4567", b"89ab"] {
            buf.write(Bytes::from_static(segment));
        }
        assert_eq!(buf.poll_transmit(32), (0..12, true));
        assert_eq!(buf.buffered(), 12);

        // The last segment is released, the one being cut into is kept whole
        buf.truncate(6);
        assert_eq!(aggregate_unacked(&buf), b"012345");
        assert_eq!(buf.buffered(), 8);
        // Cutting further into the same segment changes nothing
        buf.truncate(5);
        assert_eq!(aggregate_unacked(&buf), b"01234");
        assert_eq!(buf.buffered(), 8);

        // A partly acknowledged segment stays, too
        buf.ack(0..2);
        assert_eq!(buf.buffered(), 8);
        buf.ack(2..4);
        assert_eq!(buf.buffered(), 4);
        buf.ack(4..5);
        assert!(buf.is_fully_acked());
        assert_eq!(buf.buffered(), 0);
    }

    #[test]
    fn truncate_into_earlier_segment() {
        let mut buf = SendBuffer::new();
        for segment in [b"0123", b"4567", b"89ab"] {
            buf.write(Bytes::from_static(segment));
        }
        assert_eq!(buf.poll_transmit(32), (0..12, true));
        buf.truncate(10);
        assert_eq!(buf.buffered(), 12);

        // The segments past the new truncation point are released with their abandoned data
        buf.truncate(3);
        assert_eq!(aggregate_unacked(&buf), b"012");
        assert_eq!(buf.buffered(), 4);
        buf.ack(0..3);
        assert_eq!(buf.buffered(), 0);
    }

    #[test]
    fn truncate_acknowledged() {
        let mut buf = SendBuffer::new();
        const MSG: &[u8] = b"Hello, world!";
        buf.write(MSG.into());
        assert_eq!(buf.poll_transmit(16), (0..8, true));
        buf.ack(0..8);
        buf.truncate(5);
        assert!(buf.is_fully_acked());
        assert!(!buf.has_unsent_data());
        assert_eq!(buf.buffered(), 0);
    }

    #[test]
    fn truncate_keeps_reliable_segment_until_acked() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        /// Segment data that records when it is dropped, as an application that ties resources
        /// to the buffers it writes would
        struct Tracked(Arc<AtomicBool>, &'static [u8]);

        impl AsRef<[u8]> for Tracked {
            fn as_ref(&self) -> &[u8] {
                self.1
            }
        }

        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let first = Arc::new(AtomicBool::new(false));
        let second = Arc::new(AtomicBool::new(false));
        let mut buf = SendBuffer::new();
        buf.write(Bytes::from_owner(Tracked(first.clone(), b"Hello, ")));
        buf.write(Bytes::from_owner(Tracked(second.clone(), b"world!")));
        assert_eq!(buf.poll_transmit(32), (0..13, true));

        buf.truncate(3);
        assert!(
            second.load(Ordering::Relaxed),
            "abandoned segment is dropped"
        );
        assert!(
            !first.load(Ordering::Relaxed),
            "segment with reliable data is kept until acknowledged"
        );
        assert_eq!(aggregate_unacked(&buf), b"Hel");
        assert_eq!(buf.buffered(), 7, "the whole segment counts");

        // A smaller reliable size trims the same segment further
        buf.truncate(2);
        assert_eq!(buf.buffered(), 7);
        buf.ack(1..2);
        assert!(!first.load(Ordering::Relaxed));
        buf.ack(0..1);
        assert!(first.load(Ordering::Relaxed));
        assert!(buf.is_fully_acked());
        assert_eq!(buf.buffered(), 0);
    }

    fn aggregate_unacked(buf: &SendBuffer) -> Vec<u8> {
        let mut result = Vec::new();
        for segment in buf.unacked_segments.iter() {
            result.extend_from_slice(&segment[..]);
        }
        result
    }
}
