// SPDX-License-Identifier: EUPL-1.2
//! Packet loss over time: what a connection's cumulative counters say, cut into
//! buckets, so a long call shows whether packets went missing now or an hour
//! ago.
use std::collections::VecDeque;

/// One bucket counts this long.
pub const SLOT_MS: u64 = 20_000;
/// The buckets one ring keeps: ten minutes of them.
pub const SLOTS: usize = 30;

/// What the last minute says about a direction's health.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    /// No packet went missing.
    Good,
    /// Some did.
    Lossy,
    /// A tenth or more did.
    Poor,
}

impl Health {
    /// What a loss in percent says: a tenth or more is poor, anything else
    /// above nothing is lossy.
    pub fn of(percent: u8) -> Self {
        match percent {
            0 => Self::Good,
            1..=9 => Self::Lossy,
            _ => Self::Poor,
        }
    }
}

/// Cumulative packet counters of one direction, as the connection and the
/// server report them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub good: u32,
    pub late: u32,
    pub lost: u32,
}

impl Counts {
    pub fn new(good: u32, late: u32, lost: u32) -> Self {
        Self { good, late, lost }
    }

    // A late packet is already included in good.
    fn packets(self) -> u64 {
        u64::from(self.good) + u64::from(self.lost)
    }
}

/// Both directions of one server's voice, over time: what arrived, and what
/// the server counted of ours.
#[derive(Default)]
pub struct Loss {
    /// The connection these rings count; a new one starts them over.
    generation: Option<u64>,
    requested: Option<u64>,
    pub received: Ring,
    pub sent: Ring,
}

impl Loss {
    /// Take both directions' cumulative counters at `now_ms`. A different
    /// connection than the rings last saw starts them over.
    pub fn sample(&mut self, generation: u64, received: Counts, sent: Option<Counts>, now_ms: u64) {
        if self.generation != Some(generation) {
            *self = Self {
                generation: Some(generation),
                ..Self::default()
            };
        }
        self.received.sample(received, now_ms);
        if let Some(sent) = sent {
            self.sent.sample(sent, now_ms);
        }
    }

    /// The server supplies outgoing counters on request, once per slot.
    pub fn request_due(&mut self, now: u64) -> bool {
        if self
            .requested
            .is_some_and(|last| now.saturating_sub(last) < SLOT_MS)
        {
            return false;
        }
        self.requested = Some(now);
        true
    }

    /// The signal the voice card shows: the worse of the two directions.
    pub fn health(&self) -> Health {
        self.received.health().max(self.sent.health())
    }

    /// What both directions say, for screen readers and a tooltip.
    pub fn label(&self) -> String {
        format!(
            "{} {}",
            self.received.label("Received"),
            self.sent.label("Sent")
        )
    }
}

/// A direction's loss over time.
#[derive(Default)]
pub struct Ring {
    slots: VecDeque<Bucket>,
    start: u64,
    last: Option<Counts>,
}

#[derive(Default, Clone, Copy)]
struct Bucket {
    packets: u64,
    lost: u64,
}

impl Bucket {
    fn percent(self) -> u8 {
        (self.lost * 100).div_ceil(self.packets.max(1)) as u8
    }
}

impl Ring {
    fn sample(&mut self, counters: Counts, now: u64) {
        let Some(last) = self.last.replace(counters) else {
            self.start = now;
            self.slots.push_back(Bucket::default());
            return;
        };
        let elapsed = now.saturating_sub(self.start) / SLOT_MS;
        self.start += elapsed * SLOT_MS;
        for _ in 0..elapsed.min(SLOTS as u64) {
            if self.slots.len() == SLOTS {
                self.slots.pop_front();
            }
            self.slots.push_back(Bucket::default());
        }
        // A key change resets the counters. Each late arrival repairs a
        // previously missing packet, keeping its original slot's total.
        let repaired = last.lost.saturating_sub(counters.lost);
        if counters.good < last.good
            || counters.late < last.late
            || repaired > counters.late - last.late
            || repaired > counters.good - last.good
        {
            return;
        }
        let mut remaining = u64::from(repaired);
        for slot in self.slots.iter_mut().rev() {
            if remaining == 0 {
                break;
            }
            let corrected = remaining.min(slot.lost);
            slot.lost -= corrected;
            remaining -= corrected;
        }
        if let Some(slot) = self.slots.back_mut() {
            slot.packets += counters.packets() - last.packets();
            slot.lost += u64::from(counters.lost.saturating_sub(last.lost));
        }
    }

    pub fn bars(&self) -> impl ExactSizeIterator<Item = Option<u8>> + '_ {
        self.slots
            .iter()
            .map(|slot| (slot.packets > 0).then(|| slot.percent()))
    }

    fn minutes(&self) -> u64 {
        (self.slots.len() as u64 * SLOT_MS).div_ceil(60_000)
    }

    pub fn recent(&self) -> Option<u8> {
        let mut total = Bucket::default();
        for slot in self.slots.iter().rev().take((60_000 / SLOT_MS) as usize) {
            total.packets += slot.packets;
            total.lost += slot.lost;
        }
        (total.packets > 0).then(|| total.percent())
    }

    fn worst(&self) -> Option<u8> {
        self.bars().flatten().max()
    }

    /// What the last minute's loss says about this direction.
    pub fn health(&self) -> Health {
        self.recent().map_or(Health::Good, Health::of)
    }

    /// The ring as a sentence, for screen readers and a tooltip.
    pub fn label(&self, direction: &str) -> String {
        let Some(recent) = self.recent() else {
            return format!("{direction}: no packets counted yet.");
        };
        let minutes = match self.minutes() {
            1 => "minute".to_string(),
            minutes => format!("{minutes} minutes"),
        };
        match self.worst().unwrap_or(0) {
            0 => format!("{direction}: no loss in the last {minutes}."),
            worst => format!(
                "{direction}: {recent}% in the last minute, {worst}% at worst in the last {minutes}."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Counts, Health, Loss, Ring, SLOT_MS, SLOTS};

    /// One cumulative sample per slot.
    fn ring_of(slots: &[(u32, u32, u32)]) -> Ring {
        let mut ring = Ring::default();
        for (index, counters) in slots.iter().enumerate() {
            ring.sample(
                Counts::new(counters.0, counters.1, counters.2),
                index as u64 * SLOT_MS,
            );
        }
        ring
    }

    #[test]
    fn each_slot_becomes_a_bucket_when_the_next_sample_closes_it() {
        let mut ring = Ring::default();
        // The first sample only sets the counters that the next ones compare to.
        ring.sample(Counts::new(0, 0, 0), 0);
        ring.sample(Counts::new(100, 0, 0), SLOT_MS);
        assert_eq!(ring.bars().collect::<Vec<_>>(), [None, Some(0)]);
        // A hundred good packets, then a hundred with a tenth lost.
        ring.sample(Counts::new(190, 0, 10), 2 * SLOT_MS);

        assert_eq!(ring.bars().collect::<Vec<_>>(), [None, Some(0), Some(10)]);
        // The minute holds a hundred quiet packets too, so its loss is five
        // percent even though the bucket behind it lost a tenth.
        assert_eq!(ring.recent(), Some(5));
        assert_eq!(ring.worst(), Some(10));
        assert_eq!(ring.health(), Health::Lossy);
        assert_eq!(
            ring.label("Received"),
            "Received: 5% in the last minute, 10% at worst in the last minute."
        );
        // One lost packet of a thousand rounds up to one percent.
        let ring = ring_of(&[(0, 0, 0), (999, 0, 1)]);
        assert_eq!(ring.bars().last(), Some(Some(1)));
        assert_eq!(ring.health(), Health::Lossy);
        // Nothing lost reads as good health.
        let ring = ring_of(&[(0, 0, 0), (500, 0, 0), (900, 0, 0)]);
        assert_eq!(ring.health(), Health::Good);
    }

    #[test]
    fn a_long_gap_leaves_empty_buckets_and_a_reset_keeps_them() {
        let mut ring = Ring::default();
        ring.sample(Counts::new(0, 0, 0), 0);
        ring.sample(Counts::new(10, 0, 5), SLOT_MS);
        // Five minutes without a sample: the buckets in between stay empty.
        ring.sample(Counts::new(10, 0, 5), 6 * SLOT_MS);
        assert_eq!(
            ring.bars().collect::<Vec<_>>(),
            [None, Some(34), None, None, None, None, None]
        );
        // Counters that fell back are a fresh key: the buckets stay.
        ring.sample(Counts::new(1, 0, 0), 7 * SLOT_MS);
        assert_eq!(ring.bars().count(), 8);
    }

    #[test]
    fn the_ring_keeps_ten_minutes() {
        let mut ring = Ring::default();
        for slot in 0..=SLOTS as u64 + 5 {
            ring.sample(Counts::new(slot as u32 * 10, 0, 0), slot * SLOT_MS);
        }
        assert_eq!(ring.bars().count(), SLOTS);
        assert_eq!(ring.minutes(), 10);
        assert_eq!(
            ring.label("Received"),
            "Received: no loss in the last 10 minutes."
        );
    }

    #[test]
    fn the_bucket_still_counting_closes_the_strip() {
        let mut ring = Ring::default();
        ring.sample(Counts::new(0, 0, 0), 0);
        ring.sample(Counts::new(995, 0, 5), SLOT_MS / 2);
        assert_eq!(ring.bars().collect::<Vec<_>>(), [Some(1)]);
        assert_eq!(ring.recent(), Some(1));
        assert_eq!(ring.health(), Health::Lossy);
    }

    #[test]
    fn a_late_packet_repairs_the_original_slot_and_counts_once() {
        let mut ring = Ring::default();
        ring.sample(Counts::default(), 0);
        ring.sample(Counts::new(9, 0, 1), 1);
        assert_eq!(ring.recent(), Some(10));
        ring.sample(Counts::new(10, 1, 0), SLOT_MS);
        assert_eq!(ring.recent(), Some(0));
        assert_eq!(ring.worst(), Some(0));
        ring.sample(Counts::new(10, 1, 1), SLOT_MS + 1);
        assert_eq!(ring.recent(), Some(10));
        assert_eq!(ring.bars().collect::<Vec<_>>(), [Some(0), Some(100)]);
        ring.sample(Counts::new(11, 2, 0), SLOT_MS + 2);
        assert_eq!(ring.recent(), Some(0));
    }

    #[test]
    fn the_recent_window_expires_old_loss() {
        let mut ring = Ring::default();
        ring.sample(Counts::default(), 0);
        ring.sample(Counts::new(9, 0, 1), 1);
        ring.sample(Counts::new(10, 0, 1), 60_000);
        assert_eq!(ring.recent(), Some(0));
        assert_eq!(ring.worst(), Some(10));
    }

    #[test]
    fn the_recent_percentage_weights_packets_across_slots() {
        let mut ring = Ring::default();
        ring.sample(Counts::new(0, 0, 0), 0);
        ring.sample(Counts::new(2, 0, 0), SLOT_MS);
        // Two lost packets of nearly two thousand in the minute: a percent, not
        // the tenth a single quiet bucket would claim.
        ring.sample(Counts::new(1875, 0, 2), 2 * SLOT_MS);
        assert_eq!(ring.recent(), Some(1));
        assert_eq!(ring.health(), Health::Lossy);
    }

    #[test]
    fn the_worse_direction_decides_the_signal() {
        let mut loss = Loss::default();
        loss.sample(1, Counts::default(), Some(Counts::default()), 0);
        loss.sample(
            1,
            Counts::new(900, 0, 100),
            Some(Counts::new(500, 0, 0)),
            2 * SLOT_MS,
        );
        assert_eq!(loss.received.health(), Health::Poor);
        assert_eq!(loss.sent.health(), Health::Good);
        assert_eq!(loss.health(), Health::Poor);
        // A new connection starts over.
        loss.sample(2, Counts::new(10, 0, 0), None, 3 * SLOT_MS);
        assert_eq!(loss.received.bars().count(), 1);
        assert_eq!(loss.health(), Health::Good);
    }

    #[test]
    fn stats_requests_follow_the_connection_and_outgoing_samples_start_at_the_first_reply() {
        let mut loss = Loss::default();
        loss.sample(1, Counts::default(), None, 0);
        assert!(loss.request_due(0));
        loss.sample(1, Counts::default(), Some(Counts::new(8, 0, 2)), 1);
        assert_eq!(loss.sent.recent(), None);
        assert!(!loss.request_due(SLOT_MS - 1));
        assert!(loss.request_due(SLOT_MS));
        loss.sample(2, Counts::default(), None, SLOT_MS + 1);
        assert!(loss.request_due(SLOT_MS + 1));
    }

    #[test]
    fn the_label_names_the_recent_and_the_worst_loss() {
        // A tenth lost a few slots back, nothing since.
        let ring = ring_of(&[(0, 0, 0), (90, 0, 10), (190, 0, 10), (290, 0, 10)]);
        assert_eq!(ring.worst(), Some(10));
        assert_eq!(
            ring.label("Sent"),
            "Sent: 4% in the last minute, 10% at worst in the last 2 minutes."
        );
        assert_eq!(
            Ring::default().label("Sent"),
            "Sent: no packets counted yet."
        );
    }
}
