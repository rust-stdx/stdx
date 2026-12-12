//! Deterministic randomness injection for the sans-IO core.

use core::fmt;

/// A source of cryptographically secure random bytes.
///
/// The core never reads the operating system RNG directly. A runtime adapter
/// supplies an implementation; tests can supply a deterministic one.
pub trait RandomSource: Send {
    /// Fills `out` with random bytes.
    fn fill(&mut self, out: &mut [u8]) -> Result<(), RandomError>;
}

/// A randomness failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RandomError;

impl fmt::Display for RandomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("failed to obtain random bytes")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RandomError {}

/// A deterministic random source for tests and fuzzing.
///
/// This is a small SplitMix64-based generator. It is not suitable for
/// production key material.
pub struct TestRandom {
    state: u64,
}

impl TestRandom {
    /// Creates a deterministic generator with the given seed.
    pub fn new(seed: u64) -> Self {
        Self {
            state: seed,
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }
}

impl RandomSource for TestRandom {
    fn fill(&mut self, out: &mut [u8]) -> Result<(), RandomError> {
        for chunk in out.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        Ok(())
    }
}
