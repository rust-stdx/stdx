//! Anti-amplification and bounded path validation (RFC 9000 §8, §9).

use core::net::SocketAddr;

use small_collections::SmallVec;

use crate::protocol::time::Instant;

/// Server-side anti-amplification accounting.
#[derive(Debug, Clone)]
pub struct AntiAmplification {
    received: u64,
    sent: u64,
    validated: bool,
}

impl AntiAmplification {
    /// Creates accounting for an unvalidated path.
    pub fn new() -> Self {
        Self {
            received: 0,
            sent: 0,
            validated: false,
        }
    }

    /// Records received UDP payload bytes.
    pub fn on_received(&mut self, bytes: usize) {
        self.received = self.received.saturating_add(bytes as u64);
    }

    /// Records sent UDP payload bytes.
    pub fn on_sent(&mut self, bytes: usize) {
        self.sent = self.sent.saturating_add(bytes as u64);
    }

    /// Marks the peer address validated.
    pub fn validate(&mut self) {
        self.validated = true;
    }

    /// Returns whether the address is validated.
    pub fn is_validated(&self) -> bool {
        self.validated
    }

    /// Returns whether `bytes` may be sent without exceeding the 3× limit.
    pub fn can_send(&self, bytes: usize) -> bool {
        if self.validated {
            return true;
        }
        self.sent.saturating_add(bytes as u64) <= self.received.saturating_mul(3)
    }

    /// Returns the number of bytes that may still be sent.
    pub fn allowance(&self) -> u64 {
        if self.validated {
            u64::MAX
        } else {
            self.received.saturating_mul(3).saturating_sub(self.sent)
        }
    }

    /// Resets accounting for a new path.
    pub fn reset(&mut self) {
        self.received = 0;
        self.sent = 0;
        self.validated = false;
    }
}

impl Default for AntiAmplification {
    fn default() -> Self {
        Self::new()
    }
}

/// A bounded path-validation state for one remote address.
#[derive(Debug)]
pub struct PathState {
    /// The remote address.
    pub remote: SocketAddr,
    /// Outstanding challenge data and send time.
    pub challenge: Option<([u8; 8], Instant)>,
    /// Whether this path has been validated.
    pub validated: bool,
    /// PATH_RESPONSE data queued for sending, bounded.
    pub responses: SmallVec<[u8; 8], 4>,
    /// Whether this path is the active path.
    pub active: bool,
}

impl PathState {
    /// Creates an active, unvalidated path.
    pub fn new(remote: SocketAddr, active: bool) -> Self {
        Self {
            remote,
            challenge: None,
            validated: false,
            responses: SmallVec::new(),
            active,
        }
    }

    /// Records a PATH_CHALLENGE. Returns `false` if the response queue is full.
    pub fn on_challenge(&mut self, data: [u8; 8]) -> bool {
        if self.responses.len() >= 4 {
            return false;
        }
        if !self.responses.contains(&data) {
            self.responses.push(data);
        }
        true
    }

    /// Takes the next queued PATH_RESPONSE.
    pub fn take_response(&mut self) -> Option<[u8; 8]> {
        if self.responses.is_empty() {
            None
        } else {
            Some(self.responses.remove(0))
        }
    }

    /// Starts validation with a new challenge.
    pub fn start_validation(&mut self, now: Instant, data: [u8; 8]) {
        self.challenge = Some((data, now));
        self.validated = false;
    }

    /// Handles a PATH_RESPONSE. Returns `true` if it validated this path.
    pub fn on_response(&mut self, data: [u8; 8]) -> bool {
        if self.challenge.is_some_and(|(challenge, _)| challenge == data) {
            self.challenge = None;
            self.validated = true;
            true
        } else {
            false
        }
    }

    /// Returns whether validation has timed out.
    pub fn validation_timed_out(&self, now: Instant, timeout: core::time::Duration) -> bool {
        self.challenge
            .is_some_and(|(_, sent)| now.saturating_sub(sent) >= timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anti_amplification_is_three_times_received() {
        let mut aa = AntiAmplification::new();
        aa.on_received(1200);
        assert!(aa.can_send(3600));
        assert!(!aa.can_send(3601));
        aa.validate();
        assert!(aa.can_send(1_000_000));
    }

    #[test]
    fn challenge_responses_are_bounded() {
        let mut path = PathState::new("127.0.0.1:4433".parse().unwrap(), true);
        for index in 0..8 {
            path.on_challenge([index as u8; 8]);
        }
        assert!(path.responses.len() <= 4);
    }
}
