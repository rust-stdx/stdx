//! Congestion control (RFC 9002 §7, RFC 9438).

use core::time::Duration;

/// A congestion controller.
pub trait Controller: Send {
    /// Called when a packet is sent.
    fn on_packet_sent(&mut self, bytes: u64);
    /// Called when a packet is acknowledged.
    fn on_packet_acked(&mut self, bytes: u64, rtt: Duration, largest_sent: u64);
    /// Called when a packet is declared lost.
    fn on_packet_lost(&mut self, bytes: u64, largest_sent: u64);
    /// Called when a packet leaves flight without being declared lost, for
    /// example when a PTO probe supersedes it.
    ///
    /// This only removes the bytes from the in-flight count. It must not
    /// change the congestion window: a PTO is not a congestion signal
    /// (RFC 9002 §7.6). The default is a no-op for custom controllers that do
    /// not track flights themselves.
    fn on_packet_discarded(&mut self, _bytes: u64) {}
    /// Called when persistent congestion is detected.
    fn on_persistent_congestion(&mut self, max_datagram_size: u64);
    /// Returns the congestion window.
    fn cwnd(&self) -> u64;
    /// Returns bytes in flight.
    fn bytes_in_flight(&self) -> u64;
    /// Returns whether more data may be sent.
    fn can_send(&self, bytes: u64) -> bool {
        self.bytes_in_flight().saturating_add(bytes) <= self.cwnd()
    }
    /// Returns whether the controller is in recovery.
    fn in_recovery(&self) -> bool;
}

/// NewReno congestion control.
#[derive(Debug, Clone)]
pub struct NewReno {
    cwnd: u64,
    ssthresh: u64,
    bytes_in_flight: u64,
    max_datagram_size: u64,
    recovery_start: Option<u64>,
    slow_start: bool,
}

impl NewReno {
    /// Creates a NewReno controller.
    pub fn new(max_datagram_size: u64) -> Self {
        let max_datagram_size = max_datagram_size.max(1200);
        let cwnd = (10 * max_datagram_size).max(14_720);
        Self {
            cwnd,
            ssthresh: u64::MAX,
            bytes_in_flight: 0,
            max_datagram_size,
            recovery_start: None,
            slow_start: true,
        }
    }

    /// Sets the maximum datagram size.
    pub fn set_max_datagram_size(&mut self, size: u64) {
        self.max_datagram_size = size.max(1200);
    }

    /// Returns the slow-start threshold.
    pub fn ssthresh(&self) -> u64 {
        self.ssthresh
    }
}

impl Controller for NewReno {
    fn on_packet_sent(&mut self, bytes: u64) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_add(bytes);
    }

    fn on_packet_acked(&mut self, bytes: u64, _rtt: Duration, largest_sent: u64) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
        if let Some(recovery_start) = self.recovery_start {
            if largest_sent <= recovery_start {
                return;
            }
            self.recovery_start = None;
        }
        if self.slow_start {
            self.cwnd = self.cwnd.saturating_add(bytes.min(self.max_datagram_size));
            if self.cwnd >= self.ssthresh {
                self.slow_start = false;
            }
        } else {
            let increase = self
                .max_datagram_size
                .saturating_mul(bytes)
                .checked_div(self.cwnd)
                .unwrap_or(0)
                .max(1);
            self.cwnd = self.cwnd.saturating_add(increase);
        }
    }

    fn on_packet_lost(&mut self, bytes: u64, largest_sent: u64) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
        if self.recovery_start.is_some_and(|start| largest_sent <= start) {
            return;
        }
        self.recovery_start = Some(largest_sent);
        self.ssthresh = (self.cwnd / 2).max(2 * self.max_datagram_size);
        self.cwnd = self.ssthresh;
        self.slow_start = false;
    }

    fn on_packet_discarded(&mut self, bytes: u64) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
    }

    fn on_persistent_congestion(&mut self, max_datagram_size: u64) {
        self.cwnd = (2 * max_datagram_size).max(2 * self.max_datagram_size);
        self.ssthresh = self.cwnd;
        self.bytes_in_flight = 0;
        self.slow_start = true;
        self.recovery_start = None;
    }

    fn cwnd(&self) -> u64 {
        self.cwnd
    }

    fn bytes_in_flight(&self) -> u64 {
        self.bytes_in_flight
    }

    fn in_recovery(&self) -> bool {
        self.recovery_start.is_some()
    }
}

/// CUBIC congestion control (RFC 9438).
#[derive(Debug, Clone)]
pub struct Cubic {
    cwnd: u64,
    ssthresh: u64,
    bytes_in_flight: u64,
    max_datagram_size: u64,
    recovery_start: Option<u64>,
    slow_start: bool,
    w_max: u64,
    epoch: Option<CubicEpoch>,
}

#[derive(Debug, Clone)]
struct CubicEpoch {
    start_cwnd: u64,
    w_max: u64,
    k: f64,
    elapsed: Duration,
}

/// CUBIC's scaling constant.
const CUBIC_C: f64 = 0.4;
/// CUBIC's multiplicative decrease factor.
const CUBIC_BETA: f64 = 0.7;

/// Cube root without `std` (Newton iteration).
fn cbrt(value: f64) -> f64 {
    if value <= 0.0 || value.is_nan() {
        return 0.0;
    }
    let mut guess = value.max(1.0);
    for _ in 0..40 {
        guess = (2.0 * guess + value / (guess * guess)) / 3.0;
    }
    guess
}

impl Cubic {
    /// Creates a CUBIC controller.
    pub fn new(max_datagram_size: u64) -> Self {
        let max_datagram_size = max_datagram_size.max(1200);
        let cwnd = (10 * max_datagram_size).max(14_720);
        Self {
            cwnd,
            ssthresh: u64::MAX,
            bytes_in_flight: 0,
            max_datagram_size,
            recovery_start: None,
            slow_start: true,
            w_max: cwnd,
            epoch: None,
        }
    }

    /// Sets the maximum datagram size.
    pub fn set_max_datagram_size(&mut self, size: u64) {
        self.max_datagram_size = size.max(1200);
    }

    fn enter_congestion_avoidance(&mut self) {
        if self.epoch.is_none() {
            let start_cwnd = self.cwnd;
            let w_max = self.w_max.max(start_cwnd);
            let k = if w_max > start_cwnd {
                cbrt(((w_max - start_cwnd) as f64) / CUBIC_C)
            } else {
                0.0
            };
            self.epoch = Some(CubicEpoch {
                start_cwnd,
                w_max,
                k,
                elapsed: Duration::ZERO,
            });
        }
    }
}

impl Controller for Cubic {
    fn on_packet_sent(&mut self, bytes: u64) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_add(bytes);
    }

    fn on_packet_acked(&mut self, bytes: u64, rtt: Duration, largest_sent: u64) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
        if let Some(recovery_start) = self.recovery_start {
            if largest_sent <= recovery_start {
                return;
            }
            self.recovery_start = None;
        }
        if self.slow_start {
            self.cwnd = self.cwnd.saturating_add(bytes.min(self.max_datagram_size));
            if self.cwnd >= self.ssthresh {
                self.slow_start = false;
                self.enter_congestion_avoidance();
            }
            return;
        }
        self.enter_congestion_avoidance();
        let Some(epoch) = self.epoch.as_mut() else {
            return;
        };
        epoch.elapsed = epoch.elapsed.saturating_add(rtt);
        let t = epoch.elapsed.as_secs_f64();
        let offset = t - epoch.k;
        let w_cubic = epoch.w_max as f64 + CUBIC_C * offset * offset * offset;
        let rtt = rtt.as_secs_f64().max(0.001);
        // Reno-friendly estimate, in bytes, over the same period.
        let w_est = epoch.w_max as f64 * CUBIC_BETA
            + 3.0 * (1.0 - CUBIC_BETA) / (1.0 + CUBIC_BETA) * (t / rtt) * self.max_datagram_size as f64;
        let target = w_cubic.max(w_est).max(self.cwnd as f64);
        let increment = ((target - self.cwnd as f64) / self.cwnd as f64 * self.max_datagram_size as f64).max(1.0);
        self.cwnd = self.cwnd.saturating_add(increment as u64);
        let _ = epoch.start_cwnd;
    }

    fn on_packet_lost(&mut self, bytes: u64, largest_sent: u64) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
        if self.recovery_start.is_some_and(|start| largest_sent <= start) {
            return;
        }
        self.recovery_start = Some(largest_sent);
        self.w_max = self.cwnd;
        self.cwnd = ((self.cwnd as f64 * CUBIC_BETA) as u64).max(2 * self.max_datagram_size);
        self.ssthresh = self.cwnd;
        self.slow_start = false;
        self.epoch = None;
    }

    fn on_packet_discarded(&mut self, bytes: u64) {
        self.bytes_in_flight = self.bytes_in_flight.saturating_sub(bytes);
    }

    fn on_persistent_congestion(&mut self, max_datagram_size: u64) {
        self.cwnd = (2 * max_datagram_size).max(2 * self.max_datagram_size);
        self.ssthresh = self.cwnd;
        self.bytes_in_flight = 0;
        self.slow_start = true;
        self.recovery_start = None;
        self.w_max = self.cwnd;
        self.epoch = None;
    }

    fn cwnd(&self) -> u64 {
        self.cwnd
    }

    fn bytes_in_flight(&self) -> u64 {
        self.bytes_in_flight
    }

    fn in_recovery(&self) -> bool {
        self.recovery_start.is_some()
    }
}

/// A fixed-window controller that never reduces its window.
#[derive(Debug, Clone)]
pub struct FixedWindow {
    cwnd: u64,
}

impl FixedWindow {
    /// Creates a fixed-window controller.
    pub fn new(max_datagram_size: u64) -> Self {
        Self {
            cwnd: (10 * max_datagram_size).max(14_720),
        }
    }
}

impl Controller for FixedWindow {
    fn on_packet_sent(&mut self, _bytes: u64) {}
    fn on_packet_acked(&mut self, _bytes: u64, _rtt: Duration, _largest_sent: u64) {}
    fn on_packet_lost(&mut self, _bytes: u64, _largest_sent: u64) {}
    fn on_persistent_congestion(&mut self, _max_datagram_size: u64) {}
    fn cwnd(&self) -> u64 {
        self.cwnd
    }
    fn bytes_in_flight(&self) -> u64 {
        0
    }
    fn can_send(&self, _bytes: u64) -> bool {
        true
    }
    fn in_recovery(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_window_is_rfc_value() {
        let cc = NewReno::new(1200);
        assert_eq!(cc.cwnd(), 14_720);
    }

    #[test]
    fn cubic_loss_reduces_window_by_beta() {
        let mut cc = Cubic::new(1200);
        cc.on_packet_sent(14_000);
        let before = cc.cwnd();
        cc.on_packet_lost(1200, 10);
        assert_eq!(cc.cwnd(), ((before as f64 * 0.7) as u64).max(2400));
        assert!(cc.in_recovery());
    }

    #[test]
    fn cubic_grows_after_acknowledgement() {
        let mut cc = Cubic::new(1200);
        cc.on_packet_sent(14_000);
        cc.on_packet_lost(1200, 10);
        let after_loss = cc.cwnd();
        for pn in 11..40 {
            cc.on_packet_acked(1200, Duration::from_millis(20), pn);
        }
        assert!(cc.cwnd() > after_loss);
    }

    #[test]
    fn discarding_a_probe_does_not_reduce_the_window() {
        for mut cc in [
            Box::new(NewReno::new(1200)) as Box<dyn Controller>,
            Box::new(Cubic::new(1200)),
        ] {
            cc.on_packet_sent(1200);
            let before = cc.cwnd();
            cc.on_packet_discarded(1200);
            assert_eq!(cc.bytes_in_flight(), 0);
            assert_eq!(cc.cwnd(), before);
        }
    }

    #[test]
    fn loss_reduces_window() {
        let mut cc = NewReno::new(1200);
        cc.on_packet_sent(14_000);
        let before = cc.cwnd();
        cc.on_packet_lost(1200, 10);
        assert!(cc.cwnd() < before);
        assert_eq!(cc.cwnd(), before / 2);
    }
}
