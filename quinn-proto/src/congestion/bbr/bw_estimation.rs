use std::collections::VecDeque;
use std::fmt::{Debug, Display, Formatter};

use super::min_max::MinMax;
use crate::{Duration, Instant};

/// BBR's bandwidth estimate: the highest delivery rate of the last 10 round trips.
///
/// Each ACK batch gives one sample, as Linux (`tcp_rate.c`) takes it: the bytes acked since
/// the batch's newest packet was sent, over the longer of the time it took to send and the
/// time it took to ack them, both counted from the packet acked last before that one was
/// sent. Both spans are about a round trip, so neither an ACK of several packets nor ACKs
/// bunched together on the way back change the rate much.
#[derive(Clone, Debug, Default)]
pub(crate) struct BandwidthEstimation {
    /// Bytes acked so far.
    delivered: u64,
    /// When `delivered` last grew, or when a packet was sent with nothing in flight.
    delivered_time: Option<Instant>,
    /// When the newest packet acked so far was sent, or a packet with nothing in flight: a
    /// sample's send span starts here.
    first_sent_time: Option<Instant>,
    /// Nothing was in flight at the end of the last ACK batch: the next packet sent starts
    /// both spans afresh, so that the idle time does not count as time the path took.
    idle: bool,
    /// The state at send of packets not yet acked, oldest first: one entry for each change
    /// of state, which holds for every packet sent from its `sent` until the next entry's.
    /// A state changes only with an ACK, so this holds about a round trip of ACK batches.
    sent: VecDeque<SendState>,
    /// The newest packet of the ACK batch being processed: when it was sent, and its state.
    batch: Option<(Instant, SendState)>,
    max_filter: MinMax,
    acked_at_last_window: u64,
}

/// What a packet's delivery rate is measured from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SendState {
    /// When the first packet with this state was sent.
    sent: Instant,
    first_sent_time: Instant,
    delivered_time: Instant,
    delivered: u64,
    /// Sent in ProbeRtt, or after an ACK batch that found the connection app-limited: what
    /// it delivers says nothing about the path's bandwidth.
    app_limited: bool,
}

impl BandwidthEstimation {
    pub(crate) fn on_sent(&mut self, now: Instant, app_limited: bool) {
        if std::mem::take(&mut self.idle) || self.delivered_time.is_none() {
            self.delivered_time = Some(now);
            self.first_sent_time = Some(now);
        }
        let (Some(delivered_time), Some(first_sent_time)) =
            (self.delivered_time, self.first_sent_time)
        else {
            return;
        };
        let state = SendState {
            sent: now,
            first_sent_time,
            delivered_time,
            delivered: self.delivered,
            app_limited,
        };
        match self.sent.back() {
            Some(last) if SendState { sent: now, ..*last } == state || last.sent > now => {}
            _ => self.sent.push_back(state),
        }
    }

    pub(crate) fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64) {
        self.delivered += bytes;
        self.delivered_time = Some(now);
        // The states of packets sent before this one are no longer needed: they have been
        // acked, or they are lost or reordered and give no sample.
        while self.sent.get(1).is_some_and(|next| next.sent <= sent) {
            self.sent.pop_front();
        }
        let Some(state) = self.sent.front().filter(|state| state.sent <= sent) else {
            return;
        };
        if self.batch.is_none_or(|(newest, _)| newest <= sent) {
            self.batch = Some((sent, *state));
        }
        if self.first_sent_time.is_none_or(|first| first < sent) {
            self.first_sent_time = Some(sent);
        }
    }

    pub(crate) fn bytes_acked_this_window(&self) -> u64 {
        self.delivered - self.acked_at_last_window
    }

    /// The end of an ACK batch: its sample goes into the max filter, unless it is
    /// app-limited and lower than the estimate (quiche and Linux alike).
    ///
    /// Linux also drops a sample over less than the minimum RTT, for ACKs whose packet it
    /// cannot tell from a retransmission. QUIC can, and the ack span is at least the RTT of
    /// the batch's newest packet, so that check is left out.
    pub(crate) fn end_acks(
        &mut self,
        now: Instant,
        current_round: u64,
        app_limited: bool,
        in_flight: u64,
    ) {
        self.acked_at_last_window = self.delivered;
        self.idle = in_flight == 0;
        let Some((sent, state)) = self.batch.take() else {
            return;
        };
        let send_span = sent.saturating_duration_since(state.first_sent_time);
        let ack_span = now.saturating_duration_since(state.delivered_time);
        let Some(bandwidth) =
            Self::bw_from_delta(self.delivered - state.delivered, send_span.max(ack_span))
        else {
            return;
        };
        if !(app_limited || state.app_limited) || bandwidth >= self.max_filter.get() {
            self.max_filter.update_max(current_round, bandwidth);
        }
    }

    pub(crate) fn get_estimate(&self) -> u64 {
        self.max_filter.get()
    }

    pub(crate) const fn bw_from_delta(bytes: u64, delta: Duration) -> Option<u64> {
        let window_duration_ns = delta.as_nanos();
        if window_duration_ns == 0 {
            return None;
        }
        let b_ns = bytes * 1_000_000_000;
        let bytes_per_second = b_ns / (window_duration_ns as u64);
        Some(bytes_per_second)
    }
}

impl Display for BandwidthEstimation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:.3} MB/s",
            self.get_estimate() as f32 / (1024 * 1024) as f32
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RTT: u64 = 100_000;

    /// Packets of 1000 bytes on a 100 ms round trip, whose receiver acks every second packet
    /// it gets, or one packet after 25 ms. Times are in µs.
    struct Path {
        start: Instant,
        bw: BandwidthEstimation,
        /// When each packet was sent, and whether it was lost.
        sent: Vec<(u64, bool)>,
        /// The packets before this one have been acked or lost.
        acked: usize,
        t: u64,
        next: u64,
    }

    impl Path {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                bw: BandwidthEstimation::default(),
                sent: Vec::new(),
                acked: 0,
                t: 0,
                next: 0,
            }
        }

        /// Until `until`, sends a packet every `gap` (none if `None`), the `n`th lost if
        /// `lost(n)`, marked app-limited if `app_limited`; delivers and acks what arrives.
        fn run(
            &mut self,
            until: u64,
            gap: Option<u64>,
            app_limited: bool,
            lost: impl Fn(usize) -> bool,
        ) {
            let start = self.start;
            let at = move |us: u64| start + Duration::from_micros(us);
            for t in (self.t..=until).step_by(100) {
                while let Some(now) = self.ack(t) {
                    let last = self.sent.partition_point(|&(sent, _)| sent + RTT <= now);
                    for &(sent, lost) in &self.sent[self.acked..last] {
                        if !lost {
                            self.bw.on_ack(at(now), at(sent), 1000);
                        }
                    }
                    self.acked = last;
                    let in_flight = (self.sent.len() - last) as u64 * 1000;
                    self.bw.end_acks(at(now), now / RTT, false, in_flight);
                }
                if let Some(gap) = gap.filter(|_| t >= self.next) {
                    self.bw.on_sent(at(t), app_limited);
                    self.sent.push((t, lost(self.sent.len())));
                    self.next = t + gap;
                }
            }
            self.t = until;
        }

        /// When the receiver acks next, if by `t`.
        fn ack(&self, t: u64) -> Option<u64> {
            let mut arrived = self.sent[self.acked..]
                .iter()
                .filter(|&&(_, lost)| !lost)
                .map(|&(sent, _)| sent + RTT);
            let first = arrived.next()?;
            let now = match arrived.next() {
                Some(second) if second <= t => second,
                _ => first + 25_000,
            };
            (now <= t).then_some(now)
        }
    }

    #[test]
    fn an_ack_of_two_packets_gives_the_whole_rate() {
        // 1 MB/s. One packet's bytes over the time between ACKs gave half of it.
        let mut path = Path::new();
        path.run(1_000_000, Some(1000), false, |_| false);
        let bw = path.bw.get_estimate();
        assert!((950_000..1_050_000).contains(&bw), "{bw} B/s");
    }

    #[test]
    fn the_estimate_forgets_a_rate_after_ten_round_trips() {
        // 1 MB/s for 2 s, then 0.5 MB/s: 20 round trips later, the estimate is the new rate.
        let mut path = Path::new();
        path.run(2_000_000, Some(1000), false, |_| false);
        path.run(4_000_000, Some(2000), false, |_| false);
        let bw = path.bw.get_estimate();
        assert!((475_000..525_000).contains(&bw), "{bw} B/s");
    }

    #[test]
    fn app_limited_packets_do_not_lower_the_estimate() {
        // 1 MB/s for 2 s, then a packet every 20 ms: 50 kB/s, unless the sender had nothing
        // more to send.
        for (app_limited, range) in [(true, 950_000..1_050_000), (false, 45_000..55_000)] {
            let mut path = Path::new();
            path.run(2_000_000, Some(1000), false, |_| false);
            path.run(4_000_000, Some(20_000), app_limited, |_| false);
            let bw = path.bw.get_estimate();
            assert!(range.contains(&bw), "app-limited {app_limited}: {bw} B/s");
        }
    }

    #[test]
    fn a_pause_with_nothing_in_flight_is_not_counted() {
        // One packet, a second with nothing in flight, then 100 packets at 1 MB/s. Their
        // first round trip gives at most half the rate: (k + 1) kB over (100 + k) ms. Counting
        // the pause, it gave a tenth of that.
        let mut path = Path::new();
        path.run(1_000_000, Some(10_000_000), false, |_| false);
        path.next = 1_100_000;
        path.run(1_199_900, Some(1000), false, |_| false);
        path.run(1_400_000, None, false, |_| false);
        let bw = path.bw.get_estimate();
        assert!((450_000..550_000).contains(&bw), "{bw} B/s");
    }

    #[test]
    fn lost_packets_leave_no_state_behind() {
        // 1 MB/s with every tenth packet lost: 0.9 MB/s delivered, and the send states of
        // the packets in flight, not of every packet sent.
        let mut path = Path::new();
        path.run(2_000_000, Some(1000), false, |n| n % 10 == 9);
        let bw = path.bw.get_estimate();
        assert!((850_000..950_000).contains(&bw), "{bw} B/s");
        assert!(
            path.bw.sent.len() <= 100,
            "{} send states",
            path.bw.sent.len()
        );
    }
}
