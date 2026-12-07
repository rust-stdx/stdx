//! Operating-system entropy for key generation.
//!
//! This module intentionally uses `getrandom` directly instead of
//! `random::SystemRng`: the `random` crate depends on `crypto` for ChaCha12, so
//! `crypto` cannot depend on `random` without creating a package cycle.

use crate::RandomError;

/// Returns an array filled with cryptographically-random data.
///
/// Returns [`RandomError`] when the operating system's random number
/// generator is unavailable or fails.
#[inline]
pub(crate) fn bytes<const N: usize>() -> Result<[u8; N], RandomError> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf)?;
    Ok(buf)
}
