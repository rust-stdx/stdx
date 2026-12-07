//! Fast and secure random number generation.
//!
//! This crate provides four pieces:
//!
//! - [`ChaChaRng`]: a deterministic, seedable generator based on the 12-round
//!   ChaCha stream cipher.
//! - [`SystemRng`]: to get random data directly from operating system's entropy source.
//! - [`thread_rng`]: a fast thread-local ChaCha12 generator that is periodically re-seeded
//!   from the operating system.
//! - [`RngExt`]: convenience methods such as [`random`](RngExt::random),
//!   [`random_range`](RngExt::random_range) and [`fill`](RngExt::fill).
//!
//! # Quick start
//!
//! ```
//! # #[cfg(feature = "std")]
//! # {
//! use random::RngExt;
//!
//! let mut rng = random::thread_rng();
//! let value: u64 = rng.random();
//! # let _ = value;
//! # }
//! ```
//!
//! For a deterministic generator, use [`ChaChaRng`]:
//!
//! ```
//! use random::{ChaChaRng, Rng, RngExt, SeedableRng};
//!
//! let mut rng = ChaChaRng::seed_from_u64(42);
//!
//! let value: u64 = rng.random();
//! let percentage: u8 = rng.random_range(0u8..100u8);
//! let mut key = [0u8; 32];
//! rng.fill_bytes(&mut key);
//!
//! assert!(percentage < 100);
//! ```
//!
//! # Seeds
//!
//! [`ChaChaRng`] accepts a 40-byte seed: the first 32 bytes are the ChaCha key
//! and the last 8 bytes are the nonce. Seeds created from a
//! `u64` are expanded to 40 bytes with SplitMix64. Deterministic seeds use
//! whatever nonce is supplied; the thread-local generator draws a fresh key and
//! nonce from the operating system on every re-seed.
//!
//! # Security
//!
//! [`ChaChaRng`] and [`thread_rng`] use the ChaCha stream cipher with 12 rounds.
//! [`thread_rng`] periodically re-seeds from the operating system, so its
//! output provides forward secrecy and is suitable for generating nonces and
//! other cryptographic material. [`ChaChaRng`] is deterministic and
//! never re-seeds; use it for tests, simulations and reproducible workloads,
//! not as a long-running cryptographic generator.
//!
//! [`SystemRng`] is a direct, fallible view of the operating system entropy
//! source. Prefer [`thread_rng`] when generating more than a few dozen bytes,
//! because it amortizes the cost of system calls.
//!
//! # Fork and snapshot safety
//!
//! [`thread_rng`] keeps its state in thread-local storage and is **not**
//! reseeded automatically. After `fork()`, the parent and child inherit the
//! same state and produce the same bytes until they reseed. Call
//! [`ThreadRng::reseed`] in both the parent and the child before generating
//! more output. The same applies to raw `fork`/`clone` syscalls that bypass
//! the C library.
//!
//! Virtual-machine snapshots, VM clones, checkpoint/restore (for example
//! CRIU), and hibernation resume copy process memory without running any
//! application code, so they cannot be detected from userspace. After any of
//! these events, call [`ThreadRng::reseed`] or use [`SystemRng`]. `reseed`
//! only affects the current thread; when restoring a multithreaded process,
//! either reseed every thread or use [`SystemRng`] for secrets and
//! uniqueness-critical values.
//!
//! On Linux, the kernel reseeds its CRNG when the hypervisor reports a VM
//! generation change (VMGenID, Linux 5.18 and later), and Linux 6.8 and later
//! emit a uevent. Neither reaches userspace generator state: applications
//! should reseed on their own restore notification. [`SystemRng`] benefits
//! from the kernel reseed and is the recommended source for secrets and
//! identifiers in snapshot-capable environments.
//!
//! # `no_std`
//!
//! With `default-features = false`, only [`ChaChaRng`] and the traits are
//! available. `ChaChaRng` can be seeded from a hardware generator provided by a HAL or SDK:
//!
//! ```
//! use random::{ChaChaRng, SeedableRng, TryRng};
//!
//! struct HardwareRng;
//!
//! impl TryRng for HardwareRng {
//!     type Error = core::convert::Infallible;
//!
//!     fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
//!         // Read from the hardware peripheral.
//!         Ok(0)
//!     }
//! }
//!
//! let mut hardware = HardwareRng;
//! let rng = ChaChaRng::try_from_rng(&mut hardware).unwrap();
//! ```
//!
//! Alternatively, pass a 40-byte seed directly with
//! [`SeedableRng::from_seed`].
//!
//! # Features
//!
//! | Feature | Enables |
//! | --- | --- |
//! | `std` | Thread-local storage and [`thread_rng`] (implies `system`) |
//! | `system` | [`SystemRng`], backed by `getrandom` |
//!
//! On `wasm32-unknown-unknown`, the `getrandom` JavaScript backend is selected
//! automatically by target configuration.
//!
//! # Panics
//!
//! [`RngExt::random_range`] panics when given an empty range. [`thread_rng`]
//! panics on first use if the operating system cannot provide entropy.

#![no_std]

#[cfg(any(feature = "std", test))]
extern crate std;

mod rng;
pub mod rngs;

pub use rng::{Random, Rng, RngExt, SampleRange, SeedableRng, TryRng};
pub use rngs::ChaChaRng;
#[cfg(feature = "system")]
pub use rngs::SystemRng;

#[cfg(feature = "std")]
mod thread;

#[cfg(feature = "std")]
pub use thread::{ThreadRng, thread_rng};
