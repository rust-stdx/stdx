//! A sans-IO QUIC transport for the stdx workspace.
//!
//! The crate has two layers:
//!
//! * [`protocol`] is the deterministic, runtime-agnostic state machine. It never
//!   performs I/O, never reads a clock, and never allocates a thread or a
//!   timer. The caller supplies datagrams, timestamps, and randomness.
//! * The optional `tokio` feature adds a quinn-shaped async facade
//!   ([`Endpoint`], [`Connection`], [`SendStream`], [`RecvStream`]) driven by
//!   a Tokio task.
//!
//! # Feature flags
//!
//! * `std` (default) — enables the standard library and the Tokio-independent
//!   helpers such as the system RNG.
//! * `rustls` (default) — enables the rustls QUIC handshake adapter.
//! * `tokio` — enables the Tokio async facade.
//!
//! Disable default features for `no_std + alloc` use. In that configuration
//! the caller must implement [`protocol::crypto::ClientConfig`] or
//! [`protocol::crypto::ServerConfig`] and drive [`protocol::endpoint::Endpoint`] directly.
//!
//! # Design
//!
//! Untrusted input is parsed with checked arithmetic and bounded memory. Every
//! attacker-influenced queue has an explicit cap. The core never panics on
//! malformed peer input; it returns a transport error and closes the
//! connection with the corresponding RFC 9000 error code.
//!
//! The Tokio facade receives datagrams into an owned `BytesMut`, decrypts
//! packets in place, and retains zero-copy slices of the plaintext. Stream
//! send assembly appends borrowed chunks to the packet buffer instead of
//! concatenating them first.

#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

extern crate alloc;

pub mod protocol;

#[cfg(feature = "std")]
mod rand;
#[cfg(feature = "rustls")]
pub mod rustls;

#[cfg(feature = "tokio")]
mod connection;
#[cfg(feature = "tokio")]
mod endpoint;
#[cfg(feature = "tokio")]
mod stream;

#[cfg(feature = "tokio")]
pub use connection::{
    Chunk, ClosedStream, Connection, ConnectionError, HandshakeData, ReadError, ReadExactError, WriteError,
};
#[cfg(feature = "tokio")]
pub use endpoint::{
    ClientConfig, Connecting, Endpoint, EndpointConfig, Incoming, RetryError, Runtime, ServerConfig, default_runtime,
};
pub use protocol::{
    ConnectionId, EcnCodepoint, Side, StreamId, TransportError, TransportErrorCode, VarInt, VarIntBoundsExceeded,
    config::{IdleTimeout, TransportConfig},
    token::ResetKey,
};
#[cfg(feature = "std")]
pub use rand::{SystemRandom, TryRandom};
#[cfg(feature = "tokio")]
pub use stream::{RecvStream, SendStream};

/// The default QUIC versions supported by this crate.
pub const DEFAULT_SUPPORTED_VERSIONS: &[u32] = &[protocol::version::VERSION_1, protocol::version::VERSION_2];
