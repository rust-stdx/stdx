//! TLS and token helpers for HTTP/3.
//!
//! The QUIC transport implements the packet protection and TLS session traits.
//! HTTP/3 only needs the rustls adapter types, a stateless-reset key, and an
//! address-validation token key.

use std::sync::Arc;

use quic::SystemRandom;
pub(crate) use quic::{
    HandshakeData,
    rustls::{ClientConfigImpl as QuicClientConfig, ServerConfigImpl as QuicServerConfig},
};

/// Creates a stateless-reset key.
pub(crate) fn reset_key() -> Result<Arc<quic::ResetKey>, String> {
    let mut rng = SystemRandom::new();
    quic::ResetKey::new(&mut rng)
        .map(Arc::new)
        .map_err(|error| format!("QUIC reset key: {error}"))
}

/// Creates an address-validation token key.
pub(crate) fn token_key() -> Result<Arc<quic::protocol::token::TokenKey>, String> {
    let mut rng = SystemRandom::new();
    quic::protocol::token::TokenKey::new(&mut rng)
        .map(Arc::new)
        .map_err(|error| format!("QUIC token key: {error}"))
}
