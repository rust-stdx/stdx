//! ACK generation, received-packet tracking, and sent-packet accounting.

use alloc::{vec, vec::Vec};
use core::{ops::RangeInclusive, time::Duration};

use small_collections::SmallVec;

use crate::protocol::{packet::SpaceId, time::Instant, varint::MAX};

/// Maximum number of ACK ranges retained or emitted.
pub const MAX_ACK_RANGES: usize = 32;

/// Tracks received packet numbers and builds ACK frames.
#[derive(Debug)]
pub struct AckState {
    ranges: SmallVec<RangeInclusive<u64>, 8>,
    largest_received: Option<u64>,
    largest_received_time: Instant,
    ack_eliciting_since_last_ack: bool,
    ack_eliciting_count: u32,
    ack_deadline: Option<Instant>,
    ecn: Option<EcnCounts>,
}

/// Local ECN counts for received packets.
#[derive(Debug, Clone, Copy, Default)]
pub struct EcnCounts {
    /// ECT(0) count.
    pub ect0: u64,
    /// ECT(1) count.
    pub ect1: u64,
    /// CE count.
    pub ce: u64,
}

impl Default for AckState {
    fn default() -> Self {
        Self::new()
    }
}

impl AckState {
    /// Creates an empty tracker.
    pub fn new() -> Self {
        Self {
            ranges: SmallVec::new(),
            largest_received: None,
            largest_received_time: Instant::ZERO,
            ack_eliciting_since_last_ack: false,
            ack_eliciting_count: 0,
            ack_deadline: None,
            ecn: None,
        }
    }

    /// Returns the largest received packet number.
    pub fn largest_received(&self) -> Option<u64> {
        self.largest_received
    }

    /// Records a received packet. Returns `false` for a duplicate.
    pub fn on_packet_received(&mut self, now: Instant, pn: u64, ack_eliciting: bool, max_ack_delay: Duration) -> bool {
        if pn > MAX {
            return false;
        }
        if self.contains(pn) {
            return false;
        }
        self.insert(pn);
        match self.largest_received {
            Some(largest) if pn > largest => {
                self.largest_received = Some(pn);
                self.largest_received_time = now;
            }
            None => {
                self.largest_received = Some(pn);
                self.largest_received_time = now;
            }
            _ => {}
        }
        if ack_eliciting {
            self.ack_eliciting_since_last_ack = true;
            self.ack_eliciting_count = self.ack_eliciting_count.saturating_add(1);
            if self.ack_deadline.is_none() {
                self.ack_deadline = Some(now + max_ack_delay);
            }
        }
        true
    }

    /// Returns `true` if an ACK should be sent now.
    pub fn should_ack(&self, now: Instant) -> bool {
        self.ack_eliciting_since_last_ack
            && (self.ack_eliciting_count >= 2 || self.ack_deadline.is_some_and(|deadline| now >= deadline))
    }

    /// Returns the ACK deadline, if one is scheduled.
    pub fn deadline(&self) -> Option<Instant> {
        self.ack_deadline
    }

    /// Builds the ACK ranges to send, from highest to lowest, and clears the
    /// pending ACK state.
    pub fn take_ack(&mut self, now: Instant, ack_delay_exponent: u8) -> Option<AckToSend> {
        let largest = self.largest_received?;
        if !self.ack_eliciting_since_last_ack {
            return None;
        }
        let delay = now
            .duration_since(self.largest_received_time)
            .as_micros()
            .checked_shr(ack_delay_exponent as u32)
            .unwrap_or(0)
            .min(MAX as u128) as u64;
        let ranges: Vec<RangeInclusive<u64>> = self.ranges.iter().rev().cloned().collect();
        self.ack_eliciting_since_last_ack = false;
        self.ack_eliciting_count = 0;
        self.ack_deadline = None;
        Some(AckToSend {
            largest,
            delay,
            ranges,
            ecn: self.ecn,
        })
    }

    /// Returns whether an ACK is pending.
    pub fn ack_pending(&self) -> bool {
        self.ack_eliciting_since_last_ack
    }

    /// Returns the number of stored ranges.
    pub fn range_count(&self) -> usize {
        self.ranges.len()
    }

    /// Returns whether a packet number has already been received.
    pub fn contains_pn(&self, pn: u64) -> bool {
        self.contains(pn)
    }

    fn contains(&self, pn: u64) -> bool {
        self.ranges.iter().any(|range| range.contains(&pn))
    }

    fn insert(&mut self, pn: u64) {
        // Insert into a sorted, non-overlapping ascending range list.
        let idx = self.ranges.partition_point(|range| *range.end() < pn);
        if idx > 0 {
            let previous_end = *self.ranges[idx - 1].end();
            if previous_end + 1 == pn {
                let start = *self.ranges[idx - 1].start();
                self.ranges[idx - 1] = start..=pn;
                if let Some(next) = self.ranges.get(idx).cloned()
                    && *next.start() == pn + 1
                {
                    let start = *self.ranges[idx - 1].start();
                    let end = *next.end();
                    self.ranges[idx - 1] = start..=end;
                    self.ranges.remove(idx);
                }
                self.prune();
                return;
            }
        }
        if let Some(next) = self.ranges.get(idx)
            && *next.start() == pn + 1
        {
            self.ranges[idx] = pn..=*next.end();
            self.prune();
            return;
        }
        self.ranges.insert(idx, pn..=pn);
        self.prune();
    }

    fn prune(&mut self) {
        while self.ranges.len() > MAX_ACK_RANGES {
            self.ranges.remove(0);
        }
    }
}

/// The contents of an ACK frame to encode.
#[derive(Debug, Clone)]
pub struct AckToSend {
    /// Largest acknowledged.
    pub largest: u64,
    /// Encoded delay.
    pub delay: u64,
    /// Ranges from highest to lowest.
    pub ranges: Vec<RangeInclusive<u64>>,
    /// ECN counts.
    pub ecn: Option<EcnCounts>,
}

/// A packet we sent and are waiting to acknowledge.
#[derive(Debug, Clone)]
pub struct SentPacket {
    /// Packet number.
    pub pn: u64,
    /// Time sent.
    pub time_sent: Instant,
    /// Wire size.
    pub size: usize,
    /// Whether the packet was ack-eliciting.
    pub ack_eliciting: bool,
    /// Whether the packet counts toward bytes in flight.
    pub in_flight: bool,
    /// Packet-number space.
    pub space: SpaceId,
    /// Stream ranges carried by the packet.
    pub stream_frames: SmallVec<StreamFrameMeta, 2>,
    /// Stream IDs whose RESET_STREAM frames were carried by the packet.
    pub reset_streams: SmallVec<u64, 2>,
    /// Stream IDs whose STOP_SENDING frames were carried by the packet.
    pub stop_sending: SmallVec<u64, 2>,
    /// CRYPTO offset and length carried by the packet, if any.
    pub crypto_offset: Option<(u64, u64)>,
    /// Whether the packet carried a PATH_RESPONSE.
    pub path_response: bool,
    /// Whether the packet carried a NEW_TOKEN or other control frame that can
    /// be regenerated.
    pub control: bool,
}

/// A stream range carried by a sent packet.
#[derive(Debug, Clone, Copy)]
pub struct StreamFrameMeta {
    /// Stream ID.
    pub stream_id: u64,
    /// Offset.
    pub offset: u64,
    /// Length.
    pub len: u64,
    /// Whether the frame carried FIN.
    pub fin: bool,
}

/// A sparse ring buffer of sent packets indexed by packet number.
#[derive(Debug)]
pub struct SentPackets {
    slots: Vec<Option<SentPacket>>,
    base: u64,
    capacity: usize,
    max_capacity: usize,
    len: usize,
}

impl SentPackets {
    /// Creates a ring with the given initial and maximum capacities.
    pub fn new(initial_capacity: usize, max_capacity: usize) -> Self {
        let capacity = initial_capacity.max(16).next_power_of_two();
        let max_capacity = max_capacity.max(capacity).next_power_of_two();
        Self {
            slots: vec![None; capacity],
            base: 0,
            capacity,
            max_capacity,
            len: 0,
        }
    }

    /// Returns whether a packet with `pn` can be tracked without dropping
    /// existing state.
    pub fn can_insert(&self, pn: u64) -> bool {
        if self.len == 0 {
            return true;
        }
        if pn < self.base {
            return false;
        }
        if pn - self.base < self.capacity as u64 {
            return true;
        }
        self.capacity < self.max_capacity
    }

    /// Inserts a sent packet, moving every live packet evicted to make room
    /// (and `packet` itself, when it is too old to be tracked) into
    /// `evicted`.
    ///
    /// The caller must account each evicted packet as discarded from the
    /// congestion controller's in-flight count. A packet that stops being
    /// tracked without accounting leaves its bytes in flight forever, which
    /// permanently blocks the congestion window.
    pub fn insert(&mut self, packet: SentPacket, evicted: &mut Vec<SentPacket>) {
        let pn = packet.pn;
        if self.len == 0 {
            self.base = pn;
        } else if pn < self.base {
            // Older than anything tracked: the packet counts as in flight
            // for the congestion controller but cannot be tracked here.
            evicted.push(packet);
            return;
        }
        if pn - self.base >= self.capacity as u64 && !self.grow() {
            // Drop the entire window; the packet is far ahead.
            for slot in self.slots.iter_mut() {
                if let Some(packet) = slot.take() {
                    evicted.push(packet);
                }
            }
            self.len = 0;
            self.base = pn;
        }
        while pn - self.base >= self.capacity as u64 {
            let old = self.base;
            let index = (old as usize) & (self.capacity - 1);
            if let Some(evicted_packet) = self.slots[index].take() {
                if evicted_packet.pn == old {
                    self.len = self.len.saturating_sub(1);
                    evicted.push(evicted_packet);
                } else {
                    self.slots[index] = Some(evicted_packet);
                }
            }
            self.base = self.base.saturating_add(1);
        }
        let index = ((pn - self.base) as usize) & (self.capacity - 1);
        if let Some(packet) = self.slots[index].take() {
            self.len = self.len.saturating_sub(1);
            evicted.push(packet);
        }
        self.slots[index] = Some(packet);
        self.len += 1;
    }

    /// Returns a sent packet by packet number.
    pub fn get(&self, pn: u64) -> Option<&SentPacket> {
        if pn < self.base {
            return None;
        }
        let index = ((pn - self.base) as usize) & (self.capacity - 1);
        self.slots[index].as_ref().filter(|packet| packet.pn == pn)
    }

    /// Removes a sent packet by packet number.
    pub fn remove(&mut self, pn: u64) -> Option<SentPacket> {
        if pn < self.base {
            return None;
        }
        let index = ((pn - self.base) as usize) & (self.capacity - 1);
        if self.slots[index].as_ref().is_some_and(|packet| packet.pn == pn) {
            self.len = self.len.saturating_sub(1);
            self.slots[index].take()
        } else {
            None
        }
    }

    /// Iterates over live packets in slot order (not necessarily by packet
    /// number).
    pub fn iter(&self) -> impl Iterator<Item = &SentPacket> + '_ {
        (0..self.capacity).filter_map(move |index| self.slots[index].as_ref())
    }

    /// Returns the number of live packets.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns whether the ring is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the lowest tracked packet number.
    pub fn base(&self) -> u64 {
        self.base
    }

    fn grow(&mut self) -> bool {
        if self.capacity >= self.max_capacity {
            return false;
        }
        let new_capacity = (self.capacity * 2).min(self.max_capacity);
        let mut slots = vec![None; new_capacity];
        for packet in self.slots.iter().flatten() {
            let index = ((packet.pn - self.base) as usize) & (new_capacity - 1);
            slots[index] = Some(packet.clone());
        }
        self.slots = slots;
        self.capacity = new_capacity;
        true
    }
}

/// A loss-detection result.
#[derive(Debug, Default)]
pub struct LossResult {
    /// Packets declared lost, oldest first.
    pub lost: Vec<SentPacket>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pn: u64, time: Instant) -> SentPacket {
        SentPacket {
            pn,
            time_sent: time,
            size: 1200,
            ack_eliciting: true,
            in_flight: true,
            space: SpaceId::Data,
            stream_frames: SmallVec::new(),
            reset_streams: SmallVec::new(),
            stop_sending: SmallVec::new(),
            crypto_offset: None,
            path_response: false,
            control: false,
        }
    }

    #[test]
    fn ack_ranges_coalesce() {
        let mut ack = AckState::new();
        let now = Instant::ZERO;
        for pn in [0, 1, 2, 5, 6, 10] {
            assert!(ack.on_packet_received(now, pn, true, Duration::from_millis(25)));
        }
        assert_eq!(ack.range_count(), 3);
        let ack = ack.take_ack(now, 3).unwrap();
        assert_eq!(ack.largest, 10);
        assert_eq!(ack.ranges.len(), 3);
    }

    #[test]
    fn duplicates_are_rejected() {
        let mut ack = AckState::new();
        let now = Instant::ZERO;
        assert!(ack.on_packet_received(now, 4, true, Duration::from_millis(25)));
        assert!(!ack.on_packet_received(now, 4, true, Duration::from_millis(25)));
    }

    #[test]
    fn received_ranges_are_bounded() {
        let mut ack = AckState::new();
        let now = Instant::ZERO;
        for pn in (0..1000).step_by(2) {
            ack.on_packet_received(now, pn, true, Duration::from_millis(25));
        }
        assert!(ack.range_count() <= MAX_ACK_RANGES);
    }

    #[test]
    fn sent_packets_ring_wraps() {
        let mut ring = SentPackets::new(16, 64);
        let now = Instant::ZERO;
        let mut evicted = Vec::new();
        for pn in 0..100 {
            ring.insert(packet(pn, now), &mut evicted);
        }
        assert!(ring.len() <= 64);
        assert!(ring.get(99).is_some());
        // Every packet is either still tracked or was reported as evicted.
        assert_eq!(ring.len() + evicted.len(), 100);
    }

    #[test]
    fn sent_packets_round_trip() {
        let mut ring = SentPackets::new(16, 64);
        let now = Instant::ZERO;
        let mut evicted = Vec::new();
        ring.insert(packet(42, now), &mut evicted);
        assert!(evicted.is_empty());
        assert!(ring.get(42).is_some());
        assert!(ring.remove(42).is_some());
        assert!(ring.get(42).is_none());
    }

    #[test]
    fn too_old_packets_are_reported_as_evicted() {
        let mut ring = SentPackets::new(16, 64);
        let now = Instant::ZERO;
        let mut evicted = Vec::new();
        ring.insert(packet(50, now), &mut evicted);
        assert!(evicted.is_empty());
        ring.insert(packet(10, now), &mut evicted);
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].pn, 10);
        assert!(ring.get(50).is_some());
    }
}
