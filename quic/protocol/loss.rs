//! RTT estimation and loss detection (RFC 9002).

use core::time::Duration;

use crate::protocol::{ack::SentPackets, packet::SpaceId, time::Instant};

/// Timer granularity (RFC 9002 §6.1.1).
pub const TIMER_GRANULARITY: Duration = Duration::from_millis(1);
/// Packet reordering threshold (RFC 9002 §6.1.2).
pub const PACKET_THRESHOLD: u64 = 3;
/// Maximum PTO backoff exponent.
pub const MAX_PTO_EXPONENT: u32 = 16;

/// RTT estimator (RFC 9002 §5).
#[derive(Debug, Clone)]
pub struct RttEstimator {
    latest: Duration,
    minimum: Duration,
    smoothed: Option<Duration>,
    variance: Duration,
    max_ack_delay: Duration,
    first_sample: bool,
}

impl RttEstimator {
    /// Creates an estimator with the peer's maximum ACK delay.
    pub fn new(max_ack_delay: Duration) -> Self {
        Self {
            latest: Duration::ZERO,
            minimum: Duration::MAX,
            smoothed: None,
            variance: Duration::ZERO,
            max_ack_delay,
            first_sample: true,
        }
    }

    /// Updates the estimator with a new RTT sample.
    pub fn on_sample(&mut self, latest: Duration, ack_delay: Duration, max_ack_delay: Duration) {
        self.latest = latest;
        self.minimum = self.minimum.min(latest);
        let adjusted = if self.first_sample {
            latest
        } else {
            let capped = ack_delay.min(max_ack_delay).min(self.max_ack_delay);
            latest.saturating_sub(capped).max(self.minimum)
        };
        match self.smoothed {
            None => {
                self.smoothed = Some(adjusted);
                self.variance = adjusted / 2;
                self.first_sample = false;
            }
            Some(smoothed) => {
                let diff = smoothed.abs_diff(adjusted);
                self.variance = (self.variance * 3 + diff) / 4;
                self.smoothed = Some((smoothed * 7 + adjusted) / 8);
            }
        }
    }

    /// Returns the latest RTT sample.
    pub fn latest(&self) -> Duration {
        self.latest
    }

    /// Returns the minimum RTT sample.
    pub fn minimum(&self) -> Duration {
        self.minimum
    }

    /// Returns the smoothed RTT.
    pub fn smoothed(&self) -> Duration {
        self.smoothed.unwrap_or(Duration::ZERO)
    }

    /// Returns the RTT variance.
    pub fn variance(&self) -> Duration {
        self.variance
    }

    /// Returns whether at least one sample has been received.
    pub fn has_sample(&self) -> bool {
        self.smoothed.is_some()
    }

    /// Returns the PTO duration for a packet-number space.
    pub fn pto(&self, space: SpaceId, pto_count: u32) -> Duration {
        let base = if let Some(smoothed) = self.smoothed {
            smoothed + (self.variance * 4).max(TIMER_GRANULARITY)
        } else {
            Duration::from_secs(1)
        };
        let ack_delay = if space == SpaceId::Data {
            self.max_ack_delay
        } else {
            Duration::ZERO
        };
        let base = base + ack_delay;
        let exponent = pto_count.min(MAX_PTO_EXPONENT);
        base.saturating_mul(1u32 << exponent)
    }

    /// Returns the loss delay (9/8 of the largest RTT, at least 1 ms).
    pub fn loss_delay(&self) -> Duration {
        let rtt = self.smoothed.unwrap_or(Duration::ZERO).max(self.latest);
        (rtt * 9 / 8).max(TIMER_GRANULARITY)
    }
}

/// Per-space loss detection state.
#[derive(Debug, Clone)]
pub struct LossState {
    /// Consecutive PTO count.
    pub pto_count: u32,
    /// Time the last ack-eliciting packet was sent.
    pub last_ack_eliciting: Option<Instant>,
    /// Time of the earliest packet that may be lost by time threshold.
    pub loss_time: Option<Instant>,
    /// Largest packet number acknowledged.
    pub largest_acked: Option<u64>,
    /// Whether a probe packet is required.
    pub probe_required: bool,
}

impl Default for LossState {
    fn default() -> Self {
        Self::new()
    }
}

impl LossState {
    /// Creates a new loss state.
    pub fn new() -> Self {
        Self {
            pto_count: 0,
            last_ack_eliciting: None,
            loss_time: None,
            largest_acked: None,
            probe_required: false,
        }
    }

    /// Records an ack-eliciting packet sent at `now`.
    pub fn on_packet_sent(&mut self, now: Instant, ack_eliciting: bool) {
        if ack_eliciting {
            self.last_ack_eliciting = Some(now);
        }
    }

    /// Resets the PTO counter after an ACK.
    pub fn on_ack(&mut self) {
        self.pto_count = 0;
        self.probe_required = false;
    }

    /// Records that a PTO fired.
    pub fn on_pto(&mut self) {
        self.pto_count = self.pto_count.saturating_add(1);
        self.probe_required = true;
    }
}

/// Finds packets in `space` that are lost at `now`.
pub fn detect_lost(
    now: Instant,
    sent: &SentPackets,
    space: SpaceId,
    largest_acked: u64,
    loss_delay: Duration,
) -> Vec<u64> {
    let mut lost = Vec::new();
    for packet in sent.iter() {
        if packet.space != space || packet.pn >= largest_acked {
            continue;
        }
        let packet_threshold = largest_acked.saturating_sub(packet.pn) >= PACKET_THRESHOLD;
        let time_threshold = now.saturating_sub(packet.time_sent) >= loss_delay;
        if packet_threshold || time_threshold {
            lost.push(packet.pn);
        }
    }
    lost.sort_unstable();
    lost
}

/// Returns the time at which the earliest in-flight packet becomes lost by
/// the time threshold.
pub fn loss_time(sent: &SentPackets, space: SpaceId, loss_delay: Duration) -> Option<Instant> {
    sent.iter()
        .filter(|packet| packet.space == space && packet.in_flight)
        .map(|packet| packet.time_sent + loss_delay)
        .min()
}

/// Returns whether a packet counts toward persistent congestion.
pub fn persistent_congestion_start(sent: &SentPackets, space: SpaceId, lost: &[u64]) -> Option<Instant> {
    let mut first = None;
    let mut last = None;
    for pn in lost {
        if let Some(packet) = sent.get(*pn)
            && packet.space == space
            && packet.in_flight
        {
            first = Some(first.map_or(packet.time_sent, |value: Instant| value.min(packet.time_sent)));
            last = Some(last.map_or(packet.time_sent, |value: Instant| value.max(packet.time_sent)));
        }
    }
    match (first, last) {
        (Some(first), Some(last)) if last.saturating_sub(first) > Duration::from_secs(3) => Some(first),
        _ => None,
    }
}

use alloc::vec::Vec;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtt_smoothing() {
        let mut rtt = RttEstimator::new(Duration::from_millis(25));
        rtt.on_sample(Duration::from_millis(100), Duration::ZERO, Duration::from_millis(25));
        assert_eq!(rtt.smoothed(), Duration::from_millis(100));
        rtt.on_sample(Duration::from_millis(200), Duration::ZERO, Duration::from_millis(25));
        assert!(rtt.smoothed() > Duration::from_millis(100));
        assert!(rtt.smoothed() < Duration::from_millis(200));
    }

    #[test]
    fn pto_grows_with_exponent() {
        let rtt = RttEstimator::new(Duration::from_millis(25));
        let first = rtt.pto(SpaceId::Data, 0);
        let second = rtt.pto(SpaceId::Data, 1);
        assert_eq!(second, first * 2);
    }
}
