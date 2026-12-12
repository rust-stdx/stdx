//! Connection and stream flow control (RFC 9000 §4).

use crate::proto::varint::MAX;

/// Outgoing flow-control credit.
#[derive(Debug, Clone, Copy)]
pub struct SendControl {
    limit: u64,
    sent: u64,
}

impl SendControl {
    /// Creates a sender with an initial limit.
    pub fn new(limit: u64) -> Self {
        Self {
            limit: limit.min(MAX),
            sent: 0,
        }
    }

    /// Returns the number of bytes that may still be sent.
    pub fn available(&self) -> u64 {
        self.limit.saturating_sub(self.sent)
    }

    /// Returns the current limit.
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// Returns the number of bytes sent.
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// Records bytes sent.
    pub fn on_sent(&mut self, bytes: u64) {
        self.sent = self.sent.saturating_add(bytes);
    }

    /// Applies a MAX_DATA or MAX_STREAM_DATA increase. Limits never decrease.
    pub fn increase(&mut self, limit: u64) {
        if limit > self.limit {
            self.limit = limit.min(MAX);
        }
    }

    /// Returns whether the sender is blocked.
    pub fn blocked(&self) -> bool {
        self.sent >= self.limit
    }
}

/// Incoming flow-control accounting.
#[derive(Debug, Clone, Copy)]
pub struct RecvControl {
    limit: u64,
    window: u64,
    received: u64,
    consumed: u64,
    update_pending: bool,
}

impl RecvControl {
    /// Creates a receiver with an initial limit and window.
    pub fn new(limit: u64, window: u64) -> Self {
        Self {
            limit: limit.min(MAX),
            window: window.max(1),
            received: 0,
            consumed: 0,
            update_pending: false,
        }
    }

    /// Returns the current advertised limit.
    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// Returns the highest offset received.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// Returns the number of bytes consumed by the application.
    pub fn consumed(&self) -> u64 {
        self.consumed
    }

    /// Checks whether receiving through `end` would violate flow control.
    pub fn can_receive(&self, end: u64) -> bool {
        end <= self.limit
    }

    /// Records received bytes.
    pub fn on_received(&mut self, end: u64) {
        self.received = self.received.max(end);
    }

    /// Records consumed bytes.
    pub fn on_consumed(&mut self, bytes: u64) {
        self.consumed = self.consumed.saturating_add(bytes);
        if self.consumed.saturating_add(self.window / 2) >= self.limit {
            self.update_pending = true;
        }
    }

    /// Returns whether a MAX_DATA/MAX_STREAM_DATA update should be sent.
    pub fn update_pending(&self) -> bool {
        self.update_pending
    }

    /// Builds the next advertised limit and clears the pending flag.
    pub fn take_update(&mut self) -> Option<u64> {
        if !self.update_pending {
            return None;
        }
        self.update_pending = false;
        let next = self.consumed.saturating_add(self.window).min(MAX);
        if next > self.limit {
            self.limit = next;
            Some(next)
        } else {
            None
        }
    }

    /// Forces a pending update (used after discarding buffered data).
    pub fn force_update(&mut self) {
        self.update_pending = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_control_never_decreases() {
        let mut send = SendControl::new(100);
        send.increase(50);
        assert_eq!(send.limit(), 100);
        send.increase(200);
        assert_eq!(send.limit(), 200);
        send.on_sent(150);
        assert_eq!(send.available(), 50);
    }

    #[test]
    fn receive_control_updates_on_consumption() {
        let mut recv = RecvControl::new(1000, 1000);
        assert!(recv.can_receive(1000));
        assert!(!recv.can_receive(1001));
        recv.on_received(1000);
        recv.on_consumed(600);
        assert!(recv.update_pending());
        let next = recv.take_update().unwrap();
        assert_eq!(next, 1600);
        assert!(!recv.update_pending());
    }
}
