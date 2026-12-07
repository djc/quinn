use std::{
    cmp::{Ordering, max},
    collections::VecDeque,
    mem,
};

use bytes::{Buf, Bytes};

use crate::{detach_if_oversized, range_set::RangeSet, split_prefix_detached};

/// Helper to assemble unordered stream frames into an ordered stream
#[derive(Debug, Default)]
pub(super) struct Assembler {
    state: State,
    /// Buffered chunks, in `Buffer::cmp` order
    data: VecDeque<Buffer>,
    /// Total number of buffered bytes, including duplicates in ordered mode.
    buffered: usize,
    /// Estimated number of allocated bytes, will never be less than `buffered`.
    allocated: usize,
    /// Number of bytes read by the application. When only ordered reads have been used, this is the
    /// length of the contiguous prefix of the stream which has been consumed by the application,
    /// aka the stream offset.
    bytes_read: u64,
    end: u64,
}

impl Assembler {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Reset to the initial state
    pub(super) fn reinit(&mut self) {
        let old_data = mem::take(&mut self.data);
        *self = Self::default();
        self.data = old_data;
        self.data.clear();
    }

    pub(super) fn ensure_ordering(&mut self, ordered: bool) -> Result<(), IllegalOrderedRead> {
        if ordered && !self.state.is_ordered() {
            return Err(IllegalOrderedRead);
        } else if !ordered && self.state.is_ordered() {
            // Enter unordered mode
            if !self.data.is_empty() {
                self.defragment(self.bytes_read);
            }
            let mut recvd = RangeSet::new();
            recvd.insert(0..self.bytes_read);
            for chunk in &self.data {
                recvd.insert(chunk.offset..chunk.end());
            }
            self.state = State::Unordered { recvd };
        }
        Ok(())
    }

    /// Get the next chunk
    pub(super) fn read(&mut self, max_length: usize, ordered: bool) -> Option<Chunk> {
        let skip = self.ready_front_skip(ordered)?;
        let mut front = self.data.pop_front().unwrap();
        let remaining = front.bytes.len() - skip;
        let offset = front.offset + skip as u64;

        let chunk = if max_length < remaining {
            if skip > 0 {
                front.bytes.advance(skip);
                front.offset = offset;
                self.buffered -= skip;
            }
            let (prefix, alloc_freed) = front.split_prefix(max_length);
            self.allocated -= alloc_freed;
            self.reinsert_front(front);
            Chunk::new(offset, prefix)
        } else {
            if skip > 0 {
                self.buffered -= skip;
                self.allocated -= front.advance(skip);
            }
            self.allocated -= front.allocation_size;
            Chunk::new(front.offset, front.bytes)
        };

        self.bytes_read += chunk.bytes.len() as u64;
        self.buffered -= chunk.bytes.len();
        Some(chunk)
    }

    /// Pass the stream offset and up to `max_length` bytes of the next chunk to `f` without
    /// cloning or detaching the prefix slice
    pub(super) fn read_with(
        &mut self,
        max_length: usize,
        ordered: bool,
        f: impl FnOnce(u64, &[u8]),
    ) -> Option<usize> {
        let skip = self.ready_front_skip(ordered)?;
        let front = self.data.front().unwrap();
        let offset = front.offset + skip as u64;
        let len = max_length.min(front.bytes.len() - skip);
        f(offset, &front.bytes[skip..skip + len]);
        if len == 0 {
            return Some(0);
        }

        let mut front = self.data.pop_front().unwrap();
        let consume = skip + len;
        if consume < front.bytes.len() {
            self.allocated -= front.advance(consume);
            self.reinsert_front(front);
        } else {
            self.allocated -= front.allocation_size;
        }

        self.bytes_read += len as u64;
        self.buffered -= consume;
        Some(len)
    }

    /// Discard consumed front chunks and return the leading overlap to skip on the next ready
    /// chunk without mutating it in place
    fn ready_front_skip(&mut self, ordered: bool) -> Option<usize> {
        while ordered && self.data.front()?.end() <= self.bytes_read {
            // Next buffer ends before the current read index
            let front = self.data.pop_front().unwrap();
            self.buffered -= front.bytes.len();
            self.allocated -= front.allocation_size;
        }

        let front = self.data.front()?;
        if ordered && front.offset > self.bytes_read {
            // Next buffer starts after the current read index
            return None;
        }

        let skip = if ordered {
            self.bytes_read.saturating_sub(front.offset) as usize
        } else {
            0
        };
        Some(skip)
    }

    fn reinsert_front(&mut self, front: Buffer) {
        let idx = self.data.iter().take_while(|other| **other < front).count();
        self.data.insert(idx, front);
    }

    /// Copy fragmented chunk data into contiguous buffers, one allocation per span
    ///
    /// This makes sure we're not unnecessarily holding on to many larger allocations,
    /// and that reading a leading span releases its memory even if a later span remains
    /// blocked behind a gap. Bytes before `start` are treated as already delivered and discarded.
    fn defragment(&mut self, start: u64) {
        // Chunks smaller than min_chunk_size are merged regardless of fragmentation
        let min_chunk_size = max(self.buffered.div_ceil(MAX_CHUNKS), MIN_RETAINED_CHUNK_SIZE);
        let mut buffers = mem::take(&mut self.data);
        self.buffered = 0;
        self.allocated = 0;
        let mut offset = start;
        for chunk in &mut buffers {
            chunk.try_mark_defragment(offset);
            let size = chunk.bytes.len();
            offset = chunk.offset + size as u64;
            self.buffered += size;
        }
        self.data.reserve(buffers.len());

        while let Some(front) = buffers.pop_front() {
            // bytes might be empty after try_mark_defragment
            if front.bytes.is_empty() {
                continue;
            }
            if front.defragmented && front.bytes.len() >= min_chunk_size {
                self.allocated += front.allocation_size;
                self.data.push_back(front);
                continue;
            }

            let span_start = front.offset;
            let mut span_len = front.bytes.len();
            let mut span_count = 0;
            for next in &buffers {
                if next.bytes.is_empty() {
                    span_count += 1;
                    continue;
                }
                if (next.defragmented && next.bytes.len() >= min_chunk_size)
                    || next.offset != span_start + span_len as u64
                {
                    break;
                }
                span_len += next.bytes.len();
                span_count += 1;
            }

            // Reuse an already-defragmented chunk when it has no contiguous neighbor to merge.
            if front.defragmented && span_len == front.bytes.len() {
                self.allocated += front.allocation_size;
                self.data.push_back(front);
                continue;
            }

            let mut span = Vec::with_capacity(span_len);
            span.extend_from_slice(&front.bytes);
            for _ in 0..span_count {
                let next = buffers.pop_front().unwrap();
                span.extend_from_slice(&next.bytes);
            }
            let buf = Buffer::new_defragmented(span_start, Bytes::from(span));
            self.allocated += buf.allocation_size;
            self.data.push_back(buf);
        }
    }

    // Note: If a packet contains many frames from the same stream, the estimated over-allocation
    // will be much higher because we are counting the same allocation multiple times.
    pub(super) fn insert(
        &mut self,
        mut offset: u64,
        mut bytes: Bytes,
        allocation_size: usize,
    ) -> Result<(), TooManyChunks> {
        debug_assert!(
            bytes.len() <= allocation_size,
            "allocation_size less than bytes.len(): {:?} < {:?}",
            allocation_size,
            bytes.len()
        );
        self.end = self.end.max(offset + bytes.len() as u64);
        if let State::Unordered { recvd } = &mut self.state {
            // Discard duplicate data
            for duplicate in recvd.replace(offset..offset + bytes.len() as u64) {
                if duplicate.start > offset {
                    let (slice, allocation_size) = split_prefix_detached(
                        &mut bytes,
                        (duplicate.start - offset) as usize,
                        allocation_size,
                    );
                    let buffer = Buffer::from_detached(offset, slice, allocation_size);
                    self.buffered += buffer.bytes.len();
                    self.allocated += buffer.allocation_size;
                    insert_ordered(&mut self.data, buffer);
                    offset = duplicate.start;
                }
                bytes.advance((duplicate.end - offset) as usize);
                offset = duplicate.end;
            }
        } else if offset < self.bytes_read {
            if (offset + bytes.len() as u64) <= self.bytes_read {
                return Ok(());
            } else {
                let diff = self.bytes_read - offset;
                offset += diff;
                bytes.advance(diff as usize);
            }
        }

        // No early return when empty: the dedup loop above may already have pushed chunks.
        if !bytes.is_empty() {
            let buffer = Buffer::new(offset, bytes, allocation_size);
            self.buffered += buffer.bytes.len();
            self.allocated += buffer.allocation_size;
            insert_ordered(&mut self.data, buffer);
        }
        // `self.buffered` also counts duplicate bytes, therefore we use
        // `self.end - self.bytes_read` as an upper bound of buffered unique
        // bytes. This will cause a defragmentation if the amount of duplicate
        // bytes exceedes a proportion of the receive window size.
        let buffered = self.buffered.min((self.end - self.bytes_read) as usize);
        let over_allocation = self.allocated - buffered;
        // Rationale: on the one hand, we want to defragment rarely, ideally never
        // in non-pathological scenarios. However, a pathological or malicious
        // peer could send us one-byte frames, and since we use reference-counted
        // buffers in order to prevent copying, this could result in keeping a lot
        // of memory allocated. This limits over-allocation in proportion to the
        // buffered data. The constants are chosen somewhat arbitrarily and try to
        // balance between defragmentation overhead and over-allocation.
        let threshold = 32768.max(buffered * 3 / 2);
        // Small gapped frames hold over-allocation below the threshold, so bound the count too.
        if over_allocation > threshold || self.data.len() > COMPACT_THRESHOLD {
            self.defragment(0);
            // ngtcp2 uses a threshold of 4000 -- try to be a little more conservative?
            if self.data.len() > MAX_CHUNKS {
                return Err(TooManyChunks);
            }
        }

        Ok(())
    }

    /// Number of bytes consumed by the application
    pub(super) fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// Discard all buffered data
    pub(super) fn clear(&mut self) {
        self.data.clear();
        self.buffered = 0;
        self.allocated = 0;
    }
}

/// A chunk of data from the receive stream
#[derive(Debug, PartialEq, Eq)]
pub struct Chunk {
    /// The offset in the stream
    pub offset: u64,
    /// The contents of the chunk
    pub bytes: Bytes,
}

impl Chunk {
    fn new(offset: u64, bytes: Bytes) -> Self {
        Self { offset, bytes }
    }
}

#[derive(Debug, Eq)]
struct Buffer {
    offset: u64,
    bytes: Bytes,
    /// Backing allocation size of `bytes`, bounded by `is_oversized_backing` outside `defragment`
    ///
    /// Never reduced without detaching `bytes`.
    allocation_size: usize,
    defragmented: bool,
}

impl Buffer {
    /// Constructs a new Buffer, detaching if oversized
    fn new(offset: u64, bytes: Bytes, allocation_size: usize) -> Self {
        let (bytes, allocation_size) = detach_if_oversized(bytes, allocation_size);
        Self::from_detached(offset, bytes, allocation_size)
    }

    /// Constructs a new Buffer from a slice that has already passed `detach_if_oversized` or
    /// `split_prefix_detached`
    fn from_detached(offset: u64, bytes: Bytes, allocation_size: usize) -> Self {
        Self {
            offset,
            bytes,
            allocation_size,
            defragmented: false,
        }
    }

    /// Constructs a new defragmented Buffer
    fn new_defragmented(offset: u64, bytes: Bytes) -> Self {
        let allocation_size = bytes.len();
        Self {
            offset,
            bytes,
            allocation_size,
            defragmented: true,
        }
    }

    /// Advances past the first `n` bytes, returning any reduction in `allocation_size`
    fn advance(&mut self, n: usize) -> usize {
        self.bytes.advance(n);
        self.offset += n as u64;
        self.defragmented = false;
        self.detach_if_oversized()
    }

    /// Splits off the first `n` bytes, returning the prefix and any reduction in
    /// `self.allocation_size`
    fn split_prefix(&mut self, n: usize) -> (Bytes, usize) {
        let (prefix, _) = split_prefix_detached(&mut self.bytes, n, self.allocation_size);
        self.offset += n as u64;
        self.defragmented = false;
        let alloc_freed = self.detach_if_oversized();
        (prefix, alloc_freed)
    }

    fn detach_if_oversized(&mut self) -> usize {
        let orig_alloc = self.allocation_size;
        let bytes = mem::take(&mut self.bytes);
        (self.bytes, self.allocation_size) = detach_if_oversized(bytes, orig_alloc);
        orig_alloc - self.allocation_size
    }

    /// Exclusive upper bound of the covered index range
    fn end(&self) -> u64 {
        self.offset + self.bytes.len() as u64
    }

    /// Discards data before `offset` and flags `self` as defragmented if it has good utilization
    fn try_mark_defragment(&mut self, offset: u64) {
        let duplicate = offset.saturating_sub(self.offset) as usize;
        self.offset = self.offset.max(offset);
        if duplicate >= self.bytes.len() {
            // All bytes are duplicate
            self.bytes = Bytes::new();
            self.defragmented = true;
            self.allocation_size = 0;
            return;
        }
        self.bytes.advance(duplicate);
        // Re-evaluate utilization against the original `allocation_size` (never shrinking it
        // without copying) so repeated small trims eventually force defragmentation.
        self.defragmented = self.bytes.len().saturating_mul(6) / 5 >= self.allocation_size;
    }
}

impl Ord for Buffer {
    // Ascending offset, longer chunks first at equal offsets
    fn cmp(&self, other: &Self) -> Ordering {
        self.offset
            .cmp(&other.offset)
            .then(other.bytes.len().cmp(&self.bytes.len()))
    }
}

impl PartialOrd for Buffer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Buffer {
    fn eq(&self, other: &Self) -> bool {
        (self.offset, self.bytes.len()) == (other.offset, other.bytes.len())
    }
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Ordered,
    Unordered {
        /// The set of offsets that have been received from the peer, including portions not yet
        /// read by the application.
        recvd: RangeSet,
    },
}

impl State {
    fn is_ordered(&self) -> bool {
        matches!(self, Self::Ordered)
    }
}

/// Error indicating that an ordered read was performed on a stream after an unordered read
#[derive(Debug)]
pub(crate) struct IllegalOrderedRead;

/// Error indicating that too many chunks are buffered due to maliciously small/gapped frames
#[derive(Debug)]
pub(crate) struct TooManyChunks;

/// O(1) for a frame in order or below everything buffered, otherwise an insert that
/// shifts up to half of `data` (see `COMPACT_THRESHOLD`)
fn insert_ordered(data: &mut VecDeque<Buffer>, buffer: Buffer) {
    if data.back().is_none_or(|back| *back <= buffer) {
        data.push_back(buffer);
        return;
    }
    // Order among equal chunks is unspecified, as it was under the heap, so a duplicate
    // of the front takes this path rather than an insert
    if data.front().is_some_and(|front| buffer <= *front) {
        data.push_front(buffer);
        return;
    }
    let idx = data.partition_point(|chunk| *chunk <= buffer);
    data.insert(idx, buffer);
}

/// Bound on the number of distinct spans kept for a stream
///
/// Independent of how much memory those spans over-allocate. A frame is rejected only
/// if compaction cannot get the count back down to this.
const MAX_CHUNKS: usize = 1024;

/// Minimum size of a defragmented chunk that is retained without coalescing.
///
/// Chunks below this size will be copied on every compaction. 128 bytes balances
/// being cheap to copy while reducing the overhead of many small buffer nodes.
const MIN_RETAINED_CHUNK_SIZE: usize = 128;

/// Chunk count past which `insert` compacts before deciding whether to reject
///
/// Above `MAX_CHUNKS` so a flood of mergeable frames cannot force a defragmentation
/// per frame.
const COMPACT_THRESHOLD: usize = 2 * MAX_CHUNKS;

#[cfg(test)]
mod test {
    use rand::prelude::*;
    use rand_pcg::Pcg32;

    use super::*;
    use assert_matches::assert_matches;

    #[test]
    fn assemble_ordered() {
        let mut x = Assembler::new();
        assert_matches!(next(&mut x, 32), None);
        x.insert(0, Bytes::from_static(b"123"), 3).unwrap();
        assert_matches!(next(&mut x, 1), Some(y) if &y[..] == b"1");
        assert_matches!(next(&mut x, 3), Some(y) if &y[..] == b"23");
        x.insert(3, Bytes::from_static(b"456"), 3).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"456");
        x.insert(6, Bytes::from_static(b"789"), 3).unwrap();
        x.insert(9, Bytes::from_static(b"10"), 2).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"789");
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"10");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_unordered() {
        let mut x = Assembler::new();
        x.ensure_ordering(false).unwrap();
        x.insert(3, Bytes::from_static(b"456"), 3).unwrap();
        assert_matches!(next(&mut x, 32), None);
        x.insert(0, Bytes::from_static(b"123"), 3).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"123");
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"456");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn unordered_after_ordered_read_drops_a_stale_duplicate() {
        let mut x = Assembler::new();
        // The same range arrives twice (a spurious retransmission) before
        // the application reads it.
        x.insert(0, Bytes::from_static(b"abc"), 3).unwrap();
        x.insert(0, Bytes::from_static(b"abc"), 3).unwrap();
        // An ordered read consumes one copy.
        assert_matches!(next(&mut x, 3), Some(y) if &y[..] == b"abc");
        assert_eq!(x.bytes_read(), 3);
        // Switching to unordered must not hand the stale copy back.
        x.ensure_ordering(false).unwrap();
        assert_eq!(x.read(usize::MAX, false), None);
        assert_eq!(x.bytes_read(), 3);
    }

    #[test]
    fn assemble_duplicate() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"123"), 3).unwrap();
        x.insert(0, Bytes::from_static(b"123"), 3).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"123");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_duplicate_compact() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"123"), 3).unwrap();
        x.insert(0, Bytes::from_static(b"123"), 3).unwrap();
        x.defragment(0);
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"123");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_contained() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"12345"), 5).unwrap();
        x.insert(1, Bytes::from_static(b"234"), 3).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"12345");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_contained_compact() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"12345"), 5).unwrap();
        x.insert(1, Bytes::from_static(b"234"), 3).unwrap();
        x.defragment(0);
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"12345");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_contains() {
        let mut x = Assembler::new();
        x.insert(1, Bytes::from_static(b"234"), 3).unwrap();
        x.insert(0, Bytes::from_static(b"12345"), 5).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"12345");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_contains_compact() {
        let mut x = Assembler::new();
        x.insert(1, Bytes::from_static(b"234"), 3).unwrap();
        x.insert(0, Bytes::from_static(b"12345"), 5).unwrap();
        x.defragment(0);
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"12345");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_overlapping() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"123"), 3).unwrap();
        x.insert(1, Bytes::from_static(b"234"), 3).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"123");
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"4");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_overlapping_compact() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"123"), 4).unwrap();
        x.insert(1, Bytes::from_static(b"234"), 4).unwrap();
        x.defragment(0);
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"1234");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_complex() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"1"), 1).unwrap();
        x.insert(2, Bytes::from_static(b"3"), 1).unwrap();
        x.insert(4, Bytes::from_static(b"5"), 1).unwrap();
        x.insert(0, Bytes::from_static(b"123456"), 6).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"123456");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_complex_compact() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"1"), 1).unwrap();
        x.insert(2, Bytes::from_static(b"3"), 1).unwrap();
        x.insert(4, Bytes::from_static(b"5"), 1).unwrap();
        x.insert(0, Bytes::from_static(b"123456"), 6).unwrap();
        x.defragment(0);
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"123456");
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn assemble_old() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"1234"), 4).unwrap();
        assert_matches!(next(&mut x, 32), Some(y) if &y[..] == b"1234");
        x.insert(0, Bytes::from_static(b"1234"), 4).unwrap();
        assert_matches!(next(&mut x, 32), None);
    }

    #[test]
    fn compact() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"abc"), 4).unwrap();
        x.insert(3, Bytes::from_static(b"def"), 4).unwrap();
        x.insert(9, Bytes::from_static(b"jkl"), 4).unwrap();
        x.insert(12, Bytes::from_static(b"mno"), 4).unwrap();
        x.defragment(0);
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(0, Bytes::from_static(b"abcdef"))
        );
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(9, Bytes::from_static(b"jklmno"))
        );
    }

    #[test]
    fn defrag_with_missing_prefix() {
        let mut x = Assembler::new();
        x.insert(3, Bytes::from_static(b"def"), 3).unwrap();
        x.defragment(0);
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(3, Bytes::from_static(b"def"))
        );
    }

    #[test]
    fn defrag_read_chunk() {
        let mut x = Assembler::new();
        x.insert(3, Bytes::from_static(b"def"), 4).unwrap();
        x.insert(0, Bytes::from_static(b"abc"), 4).unwrap();
        x.insert(7, Bytes::from_static(b"hij"), 4).unwrap();
        x.insert(11, Bytes::from_static(b"lmn"), 4).unwrap();
        x.defragment(0);
        assert_matches!(x.read(usize::MAX, true), Some(y) if &y.bytes[..] == b"abcdef");
        x.insert(5, Bytes::from_static(b"fghijklmn"), 9).unwrap();
        assert_matches!(x.read(usize::MAX, true), Some(y) if &y.bytes[..] == b"ghijklmn");
        x.insert(13, Bytes::from_static(b"nopq"), 4).unwrap();
        assert_matches!(x.read(usize::MAX, true), Some(y) if &y.bytes[..] == b"opq");
        x.insert(15, Bytes::from_static(b"pqrs"), 4).unwrap();
        assert_matches!(x.read(usize::MAX, true), Some(y) if &y.bytes[..] == b"rs");
        assert_matches!(x.read(usize::MAX, true), None);
    }

    #[test]
    fn unordered_happy_path() {
        let mut x = Assembler::new();
        x.ensure_ordering(false).unwrap();
        x.insert(0, Bytes::from_static(b"abc"), 3).unwrap();
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(0, Bytes::from_static(b"abc"))
        );
        assert_eq!(x.read(usize::MAX, false), None);
        x.insert(3, Bytes::from_static(b"def"), 3).unwrap();
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(3, Bytes::from_static(b"def"))
        );
        assert_eq!(x.read(usize::MAX, false), None);
    }

    #[test]
    fn unordered_dedup() {
        let mut x = Assembler::new();
        x.ensure_ordering(false).unwrap();
        x.insert(3, Bytes::from_static(b"def"), 3).unwrap();
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(3, Bytes::from_static(b"def"))
        );
        assert_eq!(x.read(usize::MAX, false), None);
        x.insert(0, Bytes::from_static(b"a"), 1).unwrap();
        x.insert(0, Bytes::from_static(b"abcdefghi"), 9).unwrap();
        x.insert(0, Bytes::from_static(b"abcd"), 4).unwrap();
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(0, Bytes::from_static(b"a"))
        );
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(1, Bytes::from_static(b"bc"))
        );
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(6, Bytes::from_static(b"ghi"))
        );
        assert_eq!(x.read(usize::MAX, false), None);
        x.insert(8, Bytes::from_static(b"ijkl"), 4).unwrap();
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(9, Bytes::from_static(b"jkl"))
        );
        assert_eq!(x.read(usize::MAX, false), None);
        x.insert(12, Bytes::from_static(b"mno"), 3).unwrap();
        assert_eq!(
            next_unordered(&mut x),
            Chunk::new(12, Bytes::from_static(b"mno"))
        );
        assert_eq!(x.read(usize::MAX, false), None);
        x.insert(2, Bytes::from_static(b"cde"), 3).unwrap();
        assert_eq!(x.read(usize::MAX, false), None);
    }

    #[test]
    fn chunks_dedup() {
        let mut x = Assembler::new();
        x.insert(3, Bytes::from_static(b"def"), 3).unwrap();
        assert_eq!(x.read(usize::MAX, true), None);
        x.insert(0, Bytes::from_static(b"a"), 1).unwrap();
        x.insert(1, Bytes::from_static(b"bcdefghi"), 9).unwrap();
        x.insert(0, Bytes::from_static(b"abcd"), 4).unwrap();
        assert_eq!(
            x.read(usize::MAX, true),
            Some(Chunk::new(0, Bytes::from_static(b"abcd")))
        );
        assert_eq!(
            x.read(usize::MAX, true),
            Some(Chunk::new(4, Bytes::from_static(b"efghi")))
        );
        assert_eq!(x.read(usize::MAX, true), None);
        x.insert(8, Bytes::from_static(b"ijkl"), 4).unwrap();
        assert_eq!(
            x.read(usize::MAX, true),
            Some(Chunk::new(9, Bytes::from_static(b"jkl")))
        );
        assert_eq!(x.read(usize::MAX, true), None);
        x.insert(12, Bytes::from_static(b"mno"), 3).unwrap();
        assert_eq!(
            x.read(usize::MAX, true),
            Some(Chunk::new(12, Bytes::from_static(b"mno")))
        );
        assert_eq!(x.read(usize::MAX, true), None);
        x.insert(2, Bytes::from_static(b"cde"), 3).unwrap();
        assert_eq!(x.read(usize::MAX, true), None);
    }

    #[test]
    fn ordered_eager_discard() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"abc"), 3).unwrap();
        assert_eq!(x.data.len(), 1);
        assert_eq!(
            x.read(usize::MAX, true),
            Some(Chunk::new(0, Bytes::from_static(b"abc")))
        );
        x.insert(0, Bytes::from_static(b"ab"), 2).unwrap();
        assert_eq!(x.data.len(), 0);
        x.insert(2, Bytes::from_static(b"cd"), 2).unwrap();
        assert_eq!(
            x.data.front(),
            Some(&Buffer::new(3, Bytes::from_static(b"d"), 2))
        );
    }

    #[test]
    fn ordered_insert_unordered_read() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"abc"), 3).unwrap();
        x.insert(0, Bytes::from_static(b"abc"), 3).unwrap();
        x.ensure_ordering(false).unwrap();
        assert_eq!(
            x.read(3, false),
            Some(Chunk::new(0, Bytes::from_static(b"abc")))
        );
        assert_eq!(x.read(3, false), None);
    }

    #[test]
    fn ordered_lossless_stream_is_not_rejected() {
        const FRAME_LEN: usize = 32;

        let mut x = Assembler::new();
        let data = Bytes::from(vec![0; FRAME_LEN]);
        let mut offset = 0u64;
        while offset < (2 * COMPACT_THRESHOLD * FRAME_LEN) as u64 {
            x.insert(offset, data.clone(), FRAME_LEN)
                .expect("contiguous lossless data must not be rejected");
            offset += FRAME_LEN as u64;
        }
    }

    #[test]
    fn defrag_respects_max_chunks_at_rounding_boundary() {
        let mut x = Assembler::new();
        let data = Bytes::from(vec![0; MIN_RETAINED_CHUNK_SIZE]);
        let mut offset = 0;
        // Fill with minimium sized chunks.
        for _ in 0..MAX_CHUNKS {
            x.insert(offset, data.clone(), data.len()).unwrap();
            offset += data.len() as u64;
        }
        // Add 1 extra chunk, defragment must coalesce the previous
        // chunks to stay within MAX_CHUNKS
        x.insert(offset, Bytes::from_static(b"x"), 1).unwrap();
        x.defragment(0);
        assert!(x.data.len() <= MAX_CHUNKS);
    }

    #[test]
    fn bounded_chunks_under_low_over_allocation() {
        // Gapped frames whose `allocation_size` equals their length hold
        // `over_allocation` at zero, so that trigger never fires.
        let mut x = Assembler::new();
        // Withhold offset 0 so an ordered reader can never drain anything.
        let mut offset = 1u64;
        let mut result = Ok(());
        for _ in 0..(MAX_CHUNKS * 8) {
            result = x.insert(offset, Bytes::from_static(b"gap"), 3);
            if result.is_err() {
                break;
            }
            offset += 3 + 1; // 3 data bytes, 1 byte gap
        }
        assert_matches!(result, Err(TooManyChunks));
        assert!(
            x.data.len() <= COMPACT_THRESHOLD + 1,
            "chunk count {} exceeded the bound",
            x.data.len()
        );
    }

    #[test]
    fn bounded_chunks_unordered_overlap_flood() {
        // Overlapping frames whose tail is already received: the dedup loop pushes
        // the fresh head byte and leaves `bytes` empty, and `end` never rises, so
        // the flood costs the peer no flow control.
        let mut x = Assembler::new();
        x.ensure_ordering(false).unwrap();
        let top = 1_000_000u64;
        x.insert(top, Bytes::from_static(b"ab"), 2).unwrap();
        for k in 0..(4 * MAX_CHUNKS as u64) {
            x.insert(top - k - 1, Bytes::from_static(b"ab"), 2).unwrap();
            assert!(
                x.data.len() <= COMPACT_THRESHOLD + 1,
                "chunk count {} exceeded the bound at k={k}",
                x.data.len()
            );
        }
    }

    #[test]
    fn bounded_chunks_duplicate_flood() {
        // Duplicates against a stream already at the cap. Ordered mode does not dedup,
        // so each one pushes a chunk; they must not be rejected, or compact every frame.
        let mut x = Assembler::new();
        // Withhold offset 0 so nothing can be drained.
        for i in 0..MAX_CHUNKS as u64 {
            x.insert(1 + i * 4, Bytes::from_static(b"abc"), 3).unwrap();
        }
        let mut max_len = x.data.len();
        for _ in 0..(3 * MAX_CHUNKS) {
            x.insert(1, Bytes::from_static(b"abc"), 3)
                .expect("duplicate flood must not be rejected");
            max_len = max_len.max(x.data.len());
            assert!(
                x.data.len() <= COMPACT_THRESHOLD + 1,
                "chunk count {} exceeded the bound",
                x.data.len()
            );
        }
        // Compacting on every frame would pin the count at `MAX_CHUNKS`.
        assert!(
            max_len > MAX_CHUNKS,
            "buffer compacted on every frame (max observed len {max_len})"
        );
    }

    fn new_rng() -> impl Rng {
        Pcg32::from_seed(0xdeadbeefdeadbeefdeadbeefdeadbeef_u128.to_le_bytes())
    }

    /// Panics unless `data` is in `Buffer::cmp` order
    #[track_caller]
    fn assert_sorted(x: &Assembler) {
        for i in 1..x.data.len() {
            assert!(
                x.data[i - 1] <= x.data[i],
                "data out of order at {i}: (offset {}, len {}) then (offset {}, len {})",
                x.data[i - 1].offset,
                x.data[i - 1].bytes.len(),
                x.data[i].offset,
                x.data[i].bytes.len(),
            );
        }
    }

    #[test]
    fn assemble_random() {
        random_stream(true);
    }

    #[test]
    fn assemble_random_unordered() {
        random_stream(false);
    }

    /// Fragments arriving retransmitted and shuffled must still read back as the exact stream
    fn random_stream(ordered: bool) {
        const LEN: usize = 2048;
        let mut rng = new_rng();
        let stream: Vec<u8> = (0..LEN).map(|_| rng.random()).collect();
        for _ in 0..64 {
            let mut frags = Vec::new();
            let mut at = 0;
            while at < LEN {
                let size = rng.random_range(1..=32).min(LEN - at);
                frags.push((at as u64, size));
                at += size;
            }
            // Retransmits are refragmented from scratch, so they overlap the original frames at
            // arbitrary boundaries rather than repeating them
            for _ in 0..frags.len() / 4 {
                let start = rng.random_range(0..LEN);
                let end = (start + rng.random_range(1..=64)).min(LEN);
                let mut at = start;
                while at < end {
                    let size = rng.random_range(1..=32).min(end - at);
                    frags.push((at as u64, size));
                    at += size;
                }
            }
            frags.shuffle(&mut rng);

            let mut x = Assembler::new();
            if !ordered {
                x.ensure_ordering(false).unwrap();
            }
            let mut delivered = vec![false; LEN];
            for (offset, size) in frags {
                let bytes =
                    Bytes::copy_from_slice(&stream[offset as usize..offset as usize + size]);
                x.insert(offset, bytes, size).unwrap();
                assert_sorted(&x);
                if rng.random_ratio(1, 3) {
                    let max = rng.random_range(1..=64);
                    drain(&mut x, max, ordered, &stream, &mut delivered);
                }
            }
            drain(&mut x, usize::MAX, ordered, &stream, &mut delivered);
            assert!(
                delivered.iter().all(|d| *d),
                "stream did not fully assemble"
            );
        }
    }

    /// Read `x` dry, checking chunks against `stream` and that no byte arrives twice
    #[track_caller]
    fn drain(x: &mut Assembler, max: usize, ordered: bool, stream: &[u8], delivered: &mut [bool]) {
        while let Some(chunk) = x.read(max, ordered) {
            let start = chunk.offset as usize;
            let end = start + chunk.bytes.len();
            assert_eq!(&chunk.bytes[..], &stream[start..end]);
            for d in &mut delivered[start..end] {
                assert!(!*d, "offset {start} delivered twice");
                *d = true;
            }
            assert_sorted(x);
        }
    }

    #[test]
    fn ordered_partial_overlap() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"0123456789"), 10).unwrap();
        x.insert(2, Bytes::from_static(b"23456789abcdef"), 14)
            .unwrap();
        let chunk = x.read(5, true).unwrap();
        assert_eq!(&chunk.bytes[..], b"01234");
        assert_sorted(&x);
        let mut got = chunk.bytes.to_vec();
        while let Some(chunk) = x.read(usize::MAX, true) {
            got.extend_from_slice(&chunk.bytes);
        }
        assert_eq!(&got[..], b"0123456789abcdef");
    }

    #[test]
    fn defrag_mixed_order() {
        let mut x = Assembler::new();
        // Too badly utilized to be marked defragmented, unlike the chunk after it
        x.insert(0, Bytes::from_static(b"a"), 4096).unwrap();
        x.insert(1, Bytes::from_static(b"bcdefghij"), 9).unwrap();
        x.defragment(0);
        assert_sorted(&x);
        let mut got = Vec::new();
        while let Some(chunk) = x.read(usize::MAX, true) {
            got.extend_from_slice(&chunk.bytes);
        }
        assert_eq!(&got[..], b"abcdefghij");
    }

    #[test]
    fn overlapping_trim_detaches_oversized_buffer() {
        let assert_detached = |chunk: &Chunk, orig: &Bytes| {
            let start = orig.as_ptr() as usize;
            let end = start + orig.len();
            assert!(!(start..end).contains(&(chunk.bytes.as_ptr() as usize)));
        };

        // 1. Ordered insert trimmed against `bytes_read`.
        let mut x = Assembler::new();
        x.insert(0, Bytes::from(vec![b'a'; 1399]), 1399).unwrap();
        assert_eq!(x.read(usize::MAX, true).unwrap().bytes.len(), 1399);
        let overlap = Bytes::from(vec![b'b'; 1400]);
        x.insert(0, overlap.clone(), 1400).unwrap();
        assert_eq!(x.allocated, 1);
        let chunk = x.read(usize::MAX, true).unwrap();
        assert_eq!(&chunk.bytes[..], b"b");
        assert_detached(&chunk, &overlap);

        // 2. Ordered read trimmed when two overlapping frames are buffered before reading.
        let mut y = Assembler::new();
        y.insert(0, Bytes::from(vec![b'a'; 1399]), 1399).unwrap();
        let second = Bytes::from(vec![b'c'; 1400]);
        y.insert(1, second.clone(), 1400).unwrap();
        assert_eq!(y.read(usize::MAX, true).unwrap().bytes.len(), 1399);
        let chunk = y.read(usize::MAX, true).unwrap();
        assert_eq!(&chunk.bytes[..], b"cc");
        assert_detached(&chunk, &second);
        assert_eq!(y.allocated, 0);

        // 3. Unordered insert trimmed against `recvd` (trailing and leading slices).
        let mut z = Assembler::new();
        z.ensure_ordering(false).unwrap();
        z.insert(0, Bytes::from(vec![b'a'; 1399]), 1399).unwrap();
        assert_eq!(z.read(usize::MAX, false).unwrap().bytes.len(), 1399);
        let third = Bytes::from(vec![b'd'; 1400]);
        z.insert(0, third.clone(), 1400).unwrap();
        assert_eq!(z.allocated, 1);
        let chunk = z.read(usize::MAX, false).unwrap();
        assert_eq!(&chunk.bytes[..], b"d");
        assert_detached(&chunk, &third);

        let mut w = Assembler::new();
        w.ensure_ordering(false).unwrap();
        w.insert(1, Bytes::from(vec![b'a'; 1399]), 1399).unwrap();
        assert_eq!(w.read(usize::MAX, false).unwrap().bytes.len(), 1399);
        let fourth = Bytes::from(vec![b'e'; 1400]);
        w.insert(0, fourth.clone(), 1400).unwrap();
        assert_eq!(w.allocated, 1);
        let chunk = w.read(usize::MAX, false).unwrap();
        assert_eq!(chunk.offset, 0);
        assert_eq!(&chunk.bytes[..], b"e");
        assert_detached(&chunk, &fourth);
    }

    #[test]
    fn defragment_isolates_gapped_spans() {
        let mut x = Assembler::new();
        for i in 0..2047u64 {
            x.insert(i * 500, Bytes::from(vec![b'a'; 500]), 500)
                .unwrap();
        }
        // Leave a 1-byte gap at 1_023_500 and insert two contiguous 1-byte chunks behind it so
        // chunk 2,049 triggers compaction of both spans into fresh heap allocations.
        x.insert(2047 * 500 + 1, Bytes::from_static(b"y"), 1)
            .unwrap();
        x.insert(2047 * 500 + 2, Bytes::from_static(b"z"), 1)
            .unwrap();
        assert_eq!(x.data.len(), 2);

        // A second defragment must reuse the isolated heap-backed trailing span without copying.
        let tail_ptr_before = x.data[1].bytes.as_ptr();
        x.defragment(0);
        assert_eq!(x.data[1].bytes.as_ptr(), tail_ptr_before);

        let lead = x.read(usize::MAX, true).unwrap();
        assert_eq!(lead.bytes.len(), 2047 * 500);
        let lead_start = lead.bytes.as_ptr() as usize;
        let lead_end = lead_start + lead.bytes.len();

        // Fill the 1-byte gap and read the trailing 2-byte chunk; under a single shared
        // defragment buffer `tail_ptr` lands directly at `lead_end` (inclusive).
        x.insert(2047 * 500, Bytes::from_static(b"g"), 1).unwrap();
        assert_eq!(&x.read(usize::MAX, true).unwrap().bytes[..], b"g");
        let tail = x.read(usize::MAX, true).unwrap();
        assert_eq!(&tail.bytes[..], b"yz");
        let tail_ptr = tail.bytes.as_ptr() as usize;
        assert!(
            !(lead_start..=lead_end).contains(&tail_ptr),
            "trailing gapped span must not share backing allocation with leading span"
        );
    }

    #[test]
    fn defragment_rechecks_utilization_after_overlap_trim() {
        let mut x = Assembler::new();
        let big = Bytes::from(vec![b'a'; 128 * 1024]);
        let _pin = big.clone();
        let orig_start = big.as_ptr() as usize;
        let orig_end = orig_start + big.len();
        x.insert(1, big, 128 * 1024).unwrap();
        x.defragment(0);
        assert_eq!(x.data.len(), 1);
        assert!(x.data[0].defragmented);

        // Overlap almost the entire defragmented buffer, leaving a 129-byte tail (>= 128).
        let overlap_len = 128 * 1024 - 128;
        x.insert(0, Bytes::from(vec![b'b'; overlap_len]), overlap_len)
            .unwrap();
        x.defragment(0);

        let mut total = 0;
        while let Some(chunk) = x.read(usize::MAX, true) {
            total += chunk.bytes.len();
            assert!(
                !(orig_start..orig_end).contains(&(chunk.bytes.as_ptr() as usize)),
                "trimmed defragmented buffer must not retain its 128 KiB allocation"
            );
        }
        assert_eq!(total, 128 * 1024 + 1);
    }

    #[test]
    fn defragment_honest_allocation_size_stops_iterative_shaving() {
        let mut x = Assembler::new();
        let big_len = 128 * 1024;
        let big = Bytes::from(vec![b'a'; big_len]);
        let _pin = big.clone();
        let orig_start = big.as_ptr() as usize;
        let orig_end = orig_start + big.len();
        x.insert(0, big, big_len).unwrap();
        x.defragment(0);

        // Repeatedly shave 10% off the front across separate defragment passes. Because
        // `allocation_size` stays honest instead of shrinking to `bytes.len()`, the buffer
        // must be copied once its cumulative utilization drops below 5/6.
        let mut trimmed = 0u64;
        while (big_len as u64 - trimmed) > 512 {
            let step = ((big_len as u64 - trimmed) / 10).max(1);
            x.defragment(trimmed + step);
            trimmed += step;
        }
        assert_eq!(x.data.len(), 1);
        let tail_ptr = x.data[0].bytes.as_ptr() as usize;
        assert!(
            !(orig_start..orig_end).contains(&tail_ptr),
            "iteratively shaved buffer must not retain its original 128 KiB allocation"
        );
    }

    #[test]
    fn partial_read_detaches_small_prefix_and_remainder() {
        // 1. Small prefix read detaches the prefix while leaving the large remainder zero-copy.
        let mut x = Assembler::new();
        let buf = Bytes::from(vec![b'a'; 1400]);
        let _pin1 = buf.clone();
        let start = buf.as_ptr() as usize;
        let end = start + buf.len();
        x.insert(0, buf, 1400).unwrap();
        let prefix = x.read(16, true).unwrap();
        assert_eq!(prefix.bytes.len(), 16);
        assert!(!(start..end).contains(&(prefix.bytes.as_ptr() as usize)));
        let rem = x.read(usize::MAX, true).unwrap();
        assert_eq!(rem.bytes.len(), 1384);
        assert!((start..end).contains(&(rem.bytes.as_ptr() as usize)));
        assert_eq!(x.allocated, 0);

        // 2. Large prefix read keeps the prefix zero-copy and detaches the 1-byte remainder.
        let mut y = Assembler::new();
        let buf = Bytes::from(vec![b'b'; 1400]);
        let _pin2 = buf.clone();
        let start = buf.as_ptr() as usize;
        let end = start + buf.len();
        y.insert(0, buf, 1400).unwrap();
        let prefix = y.read(1399, true).unwrap();
        assert_eq!(prefix.bytes.len(), 1399);
        assert!((start..end).contains(&(prefix.bytes.as_ptr() as usize)));
        assert_eq!(y.allocated, 1);
        let rem = y.read(usize::MAX, true).unwrap();
        assert_eq!(&rem.bytes[..], b"b");
        assert!(!(start..end).contains(&(rem.bytes.as_ptr() as usize)));
        assert_eq!(y.allocated, 0);
    }

    #[test]
    fn read_with_reads_prefix_in_place_and_detaches_small_remainder() {
        let mut x = Assembler::new();
        let buf = Bytes::from(vec![b'a'; 1400]);
        let start = buf.as_ptr() as usize;
        let end = start + buf.len();
        x.insert(0, buf.clone(), 1400).unwrap();

        // Reading a 16-byte prefix leaves the backing buffer untouched (pointer inside `buf`).
        let mut out = [0u8; 16];
        let n = x.read_with(out.len(), true, |off, s| {
            assert_eq!(off, 0);
            out.copy_from_slice(s);
        });
        assert_eq!(n, Some(16));
        assert_eq!(&out, &[b'a'; 16]);
        assert!((start..end).contains(&(x.data[0].bytes.as_ptr() as usize)));
        assert_eq!(x.allocated, 1400);

        // Reading another 1383 bytes shrinks the remainder to 1 byte, which must detach.
        let mut bulk = Vec::new();
        let n = x.read_with(1383, true, |off, s| {
            assert_eq!(off, 16);
            bulk.extend_from_slice(s);
        });
        assert_eq!(n, Some(1383));
        assert_eq!(bulk.len(), 1383);
        assert_eq!(x.allocated, 1);
        assert!(!(start..end).contains(&(x.data[0].bytes.as_ptr() as usize)));

        let mut last = Vec::new();
        assert_eq!(
            x.read_with(16, true, |off, s| {
                assert_eq!(off, 1399);
                last.extend_from_slice(s);
            }),
            Some(1)
        );
        assert_eq!(last, b"a");
        assert_eq!(x.allocated, 0);
    }

    #[test]
    fn read_with_zero_on_overlapping_frames_preserves_sorted_order() {
        let mut x = Assembler::new();
        x.insert(0, Bytes::from_static(b"01234"), 5).unwrap();
        assert_eq!(&x.read(usize::MAX, true).unwrap().bytes[..], b"01234");

        // Two overlapping frames both straddling `bytes_read = 5`.
        x.insert(0, Bytes::from_static(b"0123456789"), 10).unwrap();
        x.insert(3, Bytes::from_static(b"3456789abcdefghijklm"), 20)
            .unwrap();
        assert_sorted(&x);

        let mut seen = None;
        assert_eq!(
            x.read_with(0, true, |off, s| seen = Some((off, s.len()))),
            Some(0)
        );
        assert_eq!(seen, Some((5, 0)));
        assert_sorted(&x);

        // A later insert and full read must still work on the sorted deque.
        x.insert(2, Bytes::from_static(b"234567"), 6).unwrap();
        assert_sorted(&x);
        let mut got = Vec::new();
        while x
            .read_with(usize::MAX, true, |_, s| got.extend_from_slice(s))
            .is_some()
        {}
        assert_eq!(&got[..], b"56789abcdefghijklm");
        assert_eq!(x.allocated, 0);
        assert_eq!(x.buffered, 0);
    }

    #[test]
    fn read_with_unordered_reports_chunk_offsets() {
        let mut x = Assembler::new();
        x.ensure_ordering(false).unwrap();
        x.insert(10, Bytes::from_static(b"world"), 5).unwrap();
        x.insert(0, Bytes::from_static(b"hello"), 5).unwrap();

        let mut got = Vec::new();
        while x
            .read_with(3, false, |off, s| got.push((off, s.to_vec())))
            .is_some()
        {}
        assert_eq!(
            got,
            vec![
                (0, b"hel".to_vec()),
                (3, b"lo".to_vec()),
                (10, b"wor".to_vec()),
                (13, b"ld".to_vec()),
            ]
        );
        assert_eq!(x.allocated, 0);
        assert_eq!(x.buffered, 0);
    }

    fn next_unordered(x: &mut Assembler) -> Chunk {
        x.read(usize::MAX, false).unwrap()
    }

    fn next(x: &mut Assembler, size: usize) -> Option<Bytes> {
        x.read(size, true).map(|chunk| chunk.bytes)
    }
}
