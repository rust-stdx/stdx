//! Interoperability tests for the stdx `quic` transport.
//!
//! This package is intentionally outside the main workspace. It exercises our
//! client and server against quinn and quiche over loopback UDP, and is not
//! shipped to users. Run it with:
//!
//! ```text
//! cargo test --manifest-path interoperability/Cargo.toml
//! cargo test --manifest-path interoperability/Cargo.toml --features quiche
//! ```
//!
//! The quiche suite is optional because it builds BoringSSL from source.

#[cfg(feature = "quiche")]
use quiche as _;
