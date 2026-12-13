//! Operating-system randomness for the default configurations.

use crate::protocol::random::{RandomError, RandomSource};

/// A randomness source backed by the operating system.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemRandom;

impl SystemRandom {
    /// Creates a system random source.
    pub const fn new() -> Self {
        Self
    }
}

impl RandomSource for SystemRandom {
    fn fill(&mut self, out: &mut [u8]) -> Result<(), RandomError> {
        use random::TryRng;
        random::SystemRng.try_fill_bytes(out).map_err(|_| RandomError)
    }
}

/// A fallible randomness source.
pub trait TryRandom {
    /// Fills `out` with random bytes.
    fn try_fill_bytes(&mut self, out: &mut [u8]) -> Result<(), RandomError>;
}

impl TryRandom for SystemRandom {
    fn try_fill_bytes(&mut self, out: &mut [u8]) -> Result<(), RandomError> {
        self.fill(out)
    }
}
