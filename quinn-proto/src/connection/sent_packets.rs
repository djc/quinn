use std::collections::VecDeque;
use std::ops::{Bound, RangeBounds};

use super::spaces::SentPacket;

/// Maximum number of entries in a single chunk.
///
/// Must be a power of two so `VecDeque` capacity growth never exceeds `CHUNK_CAP`.
/// 64 entries (~6.5 KiB) keeps typical in-flight windows inside a single chunk with
/// O(1) push/pop while bounding out-of-order middle removals to at most 32 moves.
const CHUNK_CAP: usize = 64;

/// Minimum outer `chunks` capacity retained when shrinking after a burst drains.
const MIN_OUTER_CAP: usize = 16;

/// A sparse map from packet number to [`SentPacket`], backed by a deque of
/// bounded, sorted [`VecDeque`] chunks.
///
/// Packet numbers are inserted monotonically at the back and usually removed from
/// the front as acknowledgements arrive. Keeping one recycled chunk avoids steady-state
/// heap allocations without allowing unbounded growth under sparse acknowledgement
/// patterns: adjacent chunks merge whenever their combined length fits within the
/// merge threshold, so storage remains O(live packets).
#[derive(Default)]
pub(super) struct SentPackets {
    /// Non-empty chunks of `(pn, SentPacket)` sorted by strictly increasing `pn`,
    /// both within each chunk and across chunks (`1 <= chunk.len() <= CHUNK_CAP`).
    chunks: VecDeque<VecDeque<(u64, SentPacket)>>,
    /// One recycled empty chunk allocation so steady-state sliding windows allocate
    /// zero heap memory once warmed up.
    spare: Option<VecDeque<(u64, SentPacket)>>,
    /// Count of present entries with `size != 0`, for O(1) `has_in_flight`.
    in_flight: usize,
}

impl SentPackets {
    /// Insert `value` at `pn`, which must exceed every previously inserted packet number.
    pub(super) fn insert(&mut self, pn: u64, value: SentPacket) {
        debug_assert!(
            self.chunks
                .back()
                .and_then(|chunk| chunk.back())
                .is_none_or(|&(last, _)| pn > last),
            "packet numbers must be inserted in strictly increasing order"
        );
        if value.size != 0 {
            self.in_flight += 1;
        }
        match self.chunks.back_mut() {
            Some(back) if back.len() < CHUNK_CAP => {
                back.push_back((pn, value));
            }
            _ => {
                // Keep the first chunk lazily sized so Initial/Handshake and low-traffic
                // spaces stay tiny; once a chunk has already filled, pre-size subsequent
                // chunks to `CHUNK_CAP` to avoid incremental growth reallocations.
                let mut chunk = self.spare.take().unwrap_or_else(|| {
                    if self.chunks.is_empty() {
                        VecDeque::new()
                    } else {
                        VecDeque::with_capacity(CHUNK_CAP)
                    }
                });
                chunk.push_back((pn, value));
                self.chunks.push_back(chunk);
            }
        }
    }

    /// Remove and return the entry for `pn`.
    pub(super) fn remove(&mut self, pn: u64) -> Option<SentPacket> {
        let ci = self.find_chunk(pn)?;
        let chunk = self.chunks.get_mut(ci)?;
        let (_, value) = if chunk.front().is_some_and(|&(k, _)| k == pn) {
            chunk.pop_front()?
        } else if chunk.back().is_some_and(|&(k, _)| k == pn) {
            chunk.pop_back()?
        } else {
            let idx = chunk.binary_search_by_key(&pn, |&(k, _)| k).ok()?;
            chunk.remove(idx)?
        };

        if value.size != 0 {
            self.in_flight -= 1;
        }

        if chunk.is_empty() {
            if let Some(empty) = self.chunks.remove(ci) {
                self.recycle(empty);
            }
            if self.chunks.is_empty() && self.chunks.capacity() > MIN_OUTER_CAP {
                self.chunks.shrink_to(MIN_OUTER_CAP);
            }
        } else {
            self.maybe_merge(ci);
        }

        Some(value)
    }

    /// Return the entry for `pn`.
    pub(super) fn get(&self, pn: u64) -> Option<&SentPacket> {
        let ci = self.find_chunk(pn)?;
        let chunk = self.chunks.get(ci)?;
        if chunk.back().is_some_and(|&(k, _)| k == pn) {
            return chunk.back().map(|(_, v)| v);
        }
        if chunk.front().is_some_and(|&(k, _)| k == pn) {
            return chunk.front().map(|(_, v)| v);
        }
        let idx = chunk.binary_search_by_key(&pn, |&(k, _)| k).ok()?;
        chunk.get(idx).map(|(_, v)| v)
    }

    /// Whether any present entry has `size != 0`.
    pub(super) fn has_in_flight(&self) -> bool {
        self.in_flight != 0
    }

    /// Iterate present entries in `range`, in increasing packet-number order.
    pub(super) fn range(
        &self,
        range: impl RangeBounds<u64>,
    ) -> impl Iterator<Item = (u64, &SentPacket)> + '_ {
        let bounds = normalize_bounds(range).and_then(|(lo, hi)| {
            let start_chunk = self.find_chunk(lo)?;
            let chunk = self.chunks.get(start_chunk)?;
            if chunk.front().is_none_or(|&(min, _)| min > hi) {
                return None;
            }
            let start_idx = if chunk.front().is_some_and(|&(min, _)| min >= lo) {
                0
            } else {
                chunk.partition_point(|&(k, _)| k < lo)
            };
            Some((start_chunk, start_idx, hi))
        });

        let (chunk_iter, first_idx, hi) = match bounds {
            Some((start_chunk, start_idx, hi)) => (self.chunks.range(start_chunk..), start_idx, hi),
            None => (self.chunks.range(0..0), 0, 0),
        };

        chunk_iter
            .enumerate()
            .flat_map(move |(offset, chunk)| {
                let skip = if offset == 0 { first_idx } else { 0 };
                chunk.range(skip..)
            })
            .map_while(move |&(pn, ref packet)| (pn <= hi).then_some((pn, packet)))
    }

    /// Mutably iterate present entries in increasing packet-number order.
    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut SentPacket> + '_ {
        self.chunks
            .iter_mut()
            .flat_map(|chunk| chunk.iter_mut().map(|(_, packet)| packet))
    }

    /// Consume the map, yielding present entries in increasing packet-number order.
    pub(super) fn into_values(self) -> impl Iterator<Item = SentPacket> {
        self.chunks
            .into_iter()
            .flat_map(|chunk| chunk.into_iter().map(|(_, packet)| packet))
    }

    /// Return the index of the first chunk whose maximum packet number is `>= pn`.
    #[inline]
    fn find_chunk(&self, pn: u64) -> Option<usize> {
        let n = self.chunks.len();
        if n == 0 {
            return None;
        }
        if self.chunks.back()?.back()?.0 < pn {
            return None;
        }
        // Fast path: single chunk, or `pn` falls in the oldest chunk (most removals & loss scans).
        if n == 1 || self.chunks.front()?.back()?.0 >= pn {
            return Some(0);
        }
        // Fast path: `pn` falls in the newest chunk (e.g. `get(ack.largest)`).
        if self.chunks.back()?.front()?.0 <= pn {
            return Some(n - 1);
        }
        let idx = self
            .chunks
            .partition_point(|chunk| chunk.back().is_some_and(|&(max, _)| max < pn));
        (idx < n).then_some(idx)
    }

    /// Retain `chunk` as the single spare allocation if it has larger capacity than the current one.
    fn recycle(&mut self, mut chunk: VecDeque<(u64, SentPacket)>) {
        chunk.clear();
        if self
            .spare
            .as_ref()
            .is_none_or(|spare| chunk.capacity() > spare.capacity())
        {
            self.spare = Some(chunk);
        }
    }

    /// Merge `chunks[ci]` with an adjacent chunk when their combined length fits within the
    /// merge limit, keeping occupancy > 50% across all interior chunks while using hysteresis
    /// against the active back chunk to avoid churning on sliding windows.
    fn maybe_merge(&mut self, ci: usize) {
        let n = self.chunks.len();
        if ci + 1 < n {
            let limit = if ci + 2 == n {
                CHUNK_CAP / 2
            } else {
                CHUNK_CAP
            };
            if self.chunks[ci].len() + self.chunks[ci + 1].len() <= limit {
                self.merge_pair(ci);
                return;
            }
        }
        if ci > 0 {
            let limit = if ci + 1 == n {
                CHUNK_CAP / 2
            } else {
                CHUNK_CAP
            };
            if self.chunks[ci - 1].len() + self.chunks[ci].len() <= limit {
                self.merge_pair(ci - 1);
            }
        }
    }

    /// Merge `chunks[left_idx]` and `chunks[left_idx + 1]` by moving the shorter chunk into
    /// the longer one, then recycling the emptied chunk.
    fn merge_pair(&mut self, left_idx: usize) {
        let move_right_into_left = self.chunks[left_idx].len() >= self.chunks[left_idx + 1].len();
        if move_right_into_left {
            let Some(mut right) = self.chunks.remove(left_idx + 1) else {
                return;
            };
            if let Some(left) = self.chunks.get_mut(left_idx) {
                left.extend(right.drain(..));
            }
            self.recycle(right);
        } else {
            let Some(mut left) = self.chunks.remove(left_idx) else {
                return;
            };
            if let Some(right) = self.chunks.get_mut(left_idx) {
                right.reserve(left.len());
                while let Some(entry) = left.pop_back() {
                    right.push_front(entry);
                }
            }
            self.recycle(left);
        }
    }
}

/// Normalize arbitrary `RangeBounds<u64>` into an inclusive `(lo, hi)` pair, returning
/// `None` for empty, inverted, or out-of-domain bounds without integer overflow.
#[inline]
fn normalize_bounds(range: impl RangeBounds<u64>) -> Option<(u64, u64)> {
    let lo = match range.start_bound() {
        Bound::Included(&n) => n,
        Bound::Excluded(&n) => n.checked_add(1)?,
        Bound::Unbounded => 0,
    };
    let hi = match range.end_bound() {
        Bound::Included(&n) => n,
        Bound::Excluded(&n) => n.checked_sub(1)?,
        Bound::Unbounded => u64::MAX,
    };
    (lo <= hi).then_some((lo, hi))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ops::Bound;

    use super::*;
    use crate::Instant;

    fn assert_invariants(m: &SentPackets) {
        let mut prev_pn: Option<u64> = None;
        let mut counted_in_flight = 0usize;
        let n = m.chunks.len();

        for (ci, chunk) in m.chunks.iter().enumerate() {
            assert!(!chunk.is_empty(), "chunk {ci} must not be empty");
            assert!(
                chunk.len() <= CHUNK_CAP,
                "chunk {ci} len {} exceeds CHUNK_CAP {CHUNK_CAP}",
                chunk.len()
            );
            assert!(
                chunk.capacity() <= CHUNK_CAP,
                "chunk {ci} capacity {} exceeds CHUNK_CAP {CHUNK_CAP}",
                chunk.capacity()
            );
            for &(pn, ref pkt) in chunk {
                if let Some(prev) = prev_pn {
                    assert!(
                        pn > prev,
                        "packet numbers must strictly increase: {pn} <= {prev}"
                    );
                }
                prev_pn = Some(pn);
                if pkt.size != 0 {
                    counted_in_flight += 1;
                }
            }
            if ci + 1 < n {
                let limit = if ci + 2 == n {
                    CHUNK_CAP / 2
                } else {
                    CHUNK_CAP
                };
                assert!(
                    chunk.len() + m.chunks[ci + 1].len() > limit,
                    "adjacent chunks ({ci}, {}) have combined len {} <= limit {limit} (n={n})",
                    ci + 1,
                    chunk.len() + m.chunks[ci + 1].len()
                );
            }
        }
        assert_eq!(m.in_flight, counted_in_flight);
        assert_eq!(m.has_in_flight(), counted_in_flight != 0);
        if let Some(spare) = &m.spare {
            assert!(spare.is_empty());
            assert!(spare.capacity() <= CHUNK_CAP);
        }
    }

    fn total_chunk_capacity(m: &SentPackets) -> usize {
        let live: usize = m.chunks.iter().map(VecDeque::capacity).sum();
        let spare = m.spare.as_ref().map_or(0, VecDeque::capacity);
        live + spare
    }

    #[test]
    fn storage_is_bounded_by_live_packets() {
        let mut packets = SentPackets::default();
        packets.insert(0, packet(1200));
        for pn in 1..4096 {
            packets.insert(pn, packet(0));
            packets.remove(pn);
        }
        assert_invariants(&packets);
        assert_eq!(packets.range(..).count(), 1);
        assert_eq!(packets.chunks.len(), 1);
        assert_eq!(packets.chunks[0].len(), 1);
        assert!(total_chunk_capacity(&packets) <= CHUNK_CAP);
        assert!(packets.has_in_flight());
        assert_eq!(packets.get(0).unwrap().size, 1200);
    }

    #[test]
    fn storage_is_bounded_under_sparse_fragmented_survivors() {
        // Adversarial sparse ACK pattern: keep 1 of every 64 packets alive across 65,536 inserts.
        let mut packets = SentPackets::default();
        let mut expected = Vec::new();
        for pn in 0..65_536u64 {
            packets.insert(pn, packet((pn % 1500) as u16));
        }
        // Remove in forward order.
        for pn in 0..65_536u64 {
            if pn % 64 == 0 {
                expected.push((pn, (pn % 1500) as u16));
            } else {
                assert!(packets.remove(pn).is_some());
            }
        }
        assert_invariants(&packets);
        assert_eq!(range_of(&packets, ..), expected);
        // 1,024 survivors must occupy at most 2 * live + 2 * CHUNK_CAP slots.
        assert!(
            total_chunk_capacity(&packets) <= 2 * expected.len() + 2 * CHUNK_CAP,
            "capacity {} exceeded bound for {} survivors",
            total_chunk_capacity(&packets),
            expected.len()
        );

        // Repeat with reverse-order removals to stress left-neighbor merging.
        let mut rev = SentPackets::default();
        for pn in 0..16_384u64 {
            rev.insert(pn, packet((pn % 1000) as u16));
        }
        for pn in (0..16_384u64).rev() {
            if pn % 32 != 0 {
                assert!(rev.remove(pn).is_some());
            }
        }
        assert_invariants(&rev);
        assert_eq!(rev.range(..).count(), 512);
        assert!(total_chunk_capacity(&rev) <= 2 * 512 + 2 * CHUNK_CAP);
    }

    #[test]
    fn steady_state_sliding_window_recycles_chunks() {
        for window in [1u64, 16, 32, 46, 128, 300] {
            let mut m = SentPackets::default();
            for pn in 0..window {
                m.insert(pn, packet(1200));
            }
            for pn in window..(window + 2_000) {
                let old = pn - window;
                assert_eq!(m.remove(old).map(|p| p.size), Some(1200));
                m.insert(pn, packet(1200));
            }
            assert_invariants(&m);
            assert_eq!(m.range(..).count(), window as usize);
            assert!(total_chunk_capacity(&m) <= 2 * window as usize + 2 * CHUNK_CAP);
        }
    }

    #[test]
    fn insert_get_and_order() {
        let mut m = SentPackets::default();
        for pn in 3..=6 {
            m.insert(pn, packet(pn as u16 * 10));
        }
        assert_eq!(m.get(3).map(|p| p.size), Some(30));
        assert_eq!(m.get(6).map(|p| p.size), Some(60));
        assert!(m.get(2).is_none());
        assert!(m.get(7).is_none());
        assert_eq!(m.get(5).map(|p| p.size), Some(50));
        assert_eq!(
            m.range(..).map(|(_, p)| p.size).collect::<Vec<_>>(),
            vec![30, 40, 50, 60]
        );
        assert_invariants(&m);
    }

    #[test]
    fn skipped_numbers_leave_gaps() {
        let mut m = SentPackets::default();
        m.insert(0, packet(0));
        m.insert(1, packet(1));
        m.insert(4, packet(4)); // 2 and 3 skipped
        assert!(m.get(2).is_none());
        assert!(m.get(3).is_none());
        assert_eq!(m.get(4).map(|p| p.size), Some(4));
        assert_eq!(range_of(&m, ..), vec![(0, 0), (1, 1), (4, 4)]);
        assert_invariants(&m);
    }

    #[test]
    fn remove_middle_leaves_hole_front_unchanged() {
        let mut m = SentPackets::default();
        for pn in 0..5 {
            m.insert(pn, packet(pn as u16));
        }
        assert_eq!(m.remove(2).map(|p| p.size), Some(2));
        assert!(m.remove(2).is_none());
        assert!(m.get(2).is_none());
        assert_eq!(range_of(&m, ..), vec![(0, 0), (1, 1), (3, 3), (4, 4)]);
        assert_invariants(&m);
    }

    #[test]
    fn remove_front_reclaims_leading_holes() {
        let mut m = SentPackets::default();
        for pn in 0..5 {
            m.insert(pn, packet(pn as u16));
        }
        assert_eq!(m.remove(1).map(|p| p.size), Some(1));
        assert_eq!(m.remove(2).map(|p| p.size), Some(2));
        assert_eq!(m.remove(0).map(|p| p.size), Some(0));
        assert_eq!(range_of(&m, ..), vec![(3, 3), (4, 4)]);
        m.insert(9, packet(9));
        assert_eq!(m.get(9).map(|p| p.size), Some(9));
        assert_eq!(range_of(&m, ..), vec![(3, 3), (4, 4), (9, 9)]);
        assert_invariants(&m);
    }

    #[test]
    fn range_bounds() {
        let mut m = SentPackets::default();
        for pn in 10..20 {
            m.insert(pn, packet(pn as u16));
        }
        assert_eq!(range_of(&m, 12..15), vec![(12, 12), (13, 13), (14, 14)]);
        assert_eq!(range_of(&m, 12..=14), vec![(12, 12), (13, 13), (14, 14)]);
        assert_eq!(
            range_of(&m, (Bound::Excluded(17), Bound::Unbounded)),
            vec![(18, 18), (19, 19)]
        );
        // "First entry after x", as used by `sent()`.
        assert_eq!(
            m.range((Bound::Excluded(15), Bound::Unbounded))
                .next()
                .map(|(pn, p)| (pn, p.size)),
            Some((16, 16))
        );
        // Out-of-window ranges are empty, not a panic.
        assert_eq!(range_of(&m, 0..5), vec![]);
        assert_eq!(range_of(&m, 100..200), vec![]);
    }

    #[test]
    fn range_bounds_across_chunks_and_extremes() {
        let mut m = SentPackets::default();
        // Multi-chunk with deliberate inter-chunk gap.
        for pn in 0..(CHUNK_CAP as u64) {
            m.insert(pn, packet(pn as u16));
        }
        let gap_start = 10_000u64;
        for i in 0..(CHUNK_CAP as u64 * 2 + 5) {
            let pn = gap_start + i * 2;
            m.insert(pn, packet(i as u16));
        }
        m.insert(u64::MAX - 1, packet(998));
        m.insert(u64::MAX, packet(999));
        assert_invariants(&m);

        // Gap between chunks returns empty.
        assert_eq!(range_of(&m, (CHUNK_CAP as u64)..gap_start), vec![]);
        // Boundary extremes never overflow/underflow.
        assert_eq!(
            range_of(&m, (Bound::Excluded(u64::MAX), Bound::Unbounded)),
            vec![]
        );
        assert_eq!(range_of(&m, (Bound::Unbounded, Bound::Excluded(0))), vec![]);
        assert_eq!(range_of(&m, u64::MAX..=u64::MAX), vec![(u64::MAX, 999)]);
        assert_eq!(
            range_of(
                &m,
                (Bound::Excluded(u64::MAX - 1), Bound::Included(u64::MAX))
            ),
            vec![(u64::MAX, 999)]
        );
        // Inverted / empty ranges return empty without panicking.
        assert_eq!(
            range_of(&m, (Bound::Included(50), Bound::Excluded(10))),
            vec![]
        );
        assert_eq!(
            range_of(&m, (Bound::Included(50), Bound::Included(10))),
            vec![]
        );
        assert_eq!(range_of(&m, 0..0), vec![]);
        assert_eq!(
            range_of(&m, (Bound::Excluded(10), Bound::Excluded(11))),
            vec![]
        );
        // Cross-chunk range.
        let cross = range_of(&m, (CHUNK_CAP as u64 - 2)..=(gap_start + 4));
        assert_eq!(
            cross,
            vec![
                (CHUNK_CAP as u64 - 2, (CHUNK_CAP - 2) as u16),
                (CHUNK_CAP as u64 - 1, (CHUNK_CAP - 1) as u16),
                (gap_start, 0),
                (gap_start + 2, 1),
                (gap_start + 4, 2),
            ]
        );
        // Successor query across large gap.
        assert_eq!(
            m.range((Bound::Excluded(CHUNK_CAP as u64 - 1), Bound::Unbounded))
                .next()
                .map(|(pn, p)| (pn, p.size)),
            Some((gap_start, 0))
        );
    }

    #[test]
    fn values_mut_and_into_values() {
        let mut m = SentPackets::default();
        for pn in 0..4 {
            m.insert(pn, packet(pn as u16));
        }
        m.remove(1);
        for v in m.values_mut() {
            v.size += 100;
        }
        assert_eq!(m.get(0).map(|p| p.size), Some(100));
        assert_eq!(m.get(2).map(|p| p.size), Some(102));
        assert_eq!(
            m.into_values().map(|p| p.size).collect::<Vec<_>>(),
            vec![100, 102, 103]
        );
    }

    #[test]
    fn take_resets() {
        let mut m = SentPackets::default();
        for pn in 5..8 {
            m.insert(pn, packet(pn as u16));
        }
        let taken = std::mem::take(&mut m);
        assert_eq!(
            taken.into_values().map(|p| p.size).collect::<Vec<_>>(),
            vec![5, 6, 7]
        );
        assert_eq!(range_of(&m, ..), vec![]);
        m.insert(100, packet(100));
        assert_eq!(m.get(100).map(|p| p.size), Some(100));
        assert_invariants(&m);
    }

    #[test]
    fn tracks_in_flight() {
        let mut m = SentPackets::default();
        assert!(!m.has_in_flight());
        m.insert(0, packet(0)); // size 0: not in flight
        assert!(!m.has_in_flight());
        m.insert(1, packet(1200));
        m.insert(2, packet(1200));
        assert!(m.has_in_flight());
        m.remove(1);
        assert!(m.has_in_flight()); // 2 still in flight
        m.remove(2);
        assert!(!m.has_in_flight()); // only size-0 remains
        m.remove(0);
        assert!(!m.has_in_flight());
        assert_invariants(&m);
    }

    #[test]
    fn differential_oracle_against_btreemap() {
        let mut state = 0x5EED_CAFE_BABE_1234u64;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let mut sut = SentPackets::default();
        let mut oracle: BTreeMap<u64, u16> = BTreeMap::new();
        let mut next_pn: u64 = 0;

        for step in 0..20_000usize {
            let op = next_u64() % 100;
            if op < 48 || oracle.is_empty() {
                // Insert with occasional gaps (skipped packet numbers).
                let gap = if next_u64() % 8 == 0 {
                    1 + (next_u64() % 100)
                } else {
                    1
                };
                next_pn = next_pn.saturating_add(gap);
                if next_pn == u64::MAX {
                    break;
                }
                let size = if next_u64() % 4 == 0 {
                    0
                } else {
                    1 + (next_u64() % 1400) as u16
                };
                sut.insert(next_pn, packet(size));
                oracle.insert(next_pn, size);
            } else if op < 88 {
                // Remove front, back, middle, or missing key.
                let target = match next_u64() % 4 {
                    0 => *oracle.first_key_value().unwrap().0,
                    1 => *oracle.last_key_value().unwrap().0,
                    2 => {
                        let nth = (next_u64() as usize) % oracle.len();
                        *oracle.keys().nth(nth).unwrap()
                    }
                    _ => next_u64() % (next_pn + 5),
                };
                assert_eq!(sut.remove(target).map(|p| p.size), oracle.remove(&target));
            } else if op < 95 {
                // Random get & range query.
                let lo = next_u64() % (next_pn + 5);
                let hi = lo.saturating_add(next_u64() % 200);
                assert_eq!(sut.get(lo).map(|p| p.size), oracle.get(&lo).copied());
                let expected: Vec<(u64, u16)> =
                    oracle.range(lo..=hi).map(|(&k, &v)| (k, v)).collect();
                assert_eq!(range_of(&sut, lo..=hi), expected);
                // Successor query.
                let exp_next = oracle
                    .range((Bound::Excluded(lo), Bound::Unbounded))
                    .next()
                    .map(|(&k, &v)| (k, v));
                let got_next = sut
                    .range((Bound::Excluded(lo), Bound::Unbounded))
                    .next()
                    .map(|(k, p)| (k, p.size));
                assert_eq!(got_next, exp_next);
            } else if op < 98 {
                // Mutate values in place.
                for p in sut.values_mut() {
                    if p.size != 0 {
                        p.size = p.size.wrapping_add(1).max(1);
                    }
                }
                for v in oracle.values_mut() {
                    if *v != 0 {
                        *v = v.wrapping_add(1).max(1);
                    }
                }
            } else {
                // Occasional full drain via `mem::take` + `into_values`.
                let got: Vec<u16> = std::mem::take(&mut sut)
                    .into_values()
                    .map(|p| p.size)
                    .collect();
                let exp: Vec<u16> = std::mem::take(&mut oracle).into_values().collect();
                assert_eq!(got, exp);
            }

            if step % 32 == 0 {
                assert_invariants(&sut);
            }
        }

        assert_invariants(&sut);
        let final_exp: Vec<(u64, u16)> = oracle.iter().map(|(&k, &v)| (k, v)).collect();
        assert_eq!(range_of(&sut, ..), final_exp);
    }

    /// A `SentPacket` identified by its `size`.
    fn packet(size: u16) -> SentPacket {
        SentPacket {
            path_generation: 0,
            time_sent: Instant::now(),
            size,
            ack_eliciting: false,
            largest_acked: None,
            retransmits: Default::default(),
            stream_frames: Default::default(),
        }
    }

    /// `(pn, size)` pairs from `range`.
    fn range_of<R: RangeBounds<u64>>(m: &SentPackets, r: R) -> Vec<(u64, u16)> {
        m.range(r).map(|(pn, v)| (pn, v.size)).collect()
    }
}
