//! Deterministic, runtime-agnostic QUIC protocol state machine.
//!
//! Nothing in this module performs I/O or reads a clock. See the crate-level
//! documentation for the driver contract.

#[path = "../cid.rs"]
pub mod cid;
#[path = "../error.rs"]
pub mod error;
#[path = "../time.rs"]
pub mod time;
#[path = "../varint.rs"]
pub mod varint;

pub mod ack;
pub mod assembler;
pub mod config;
pub mod congestion;
pub mod connection;
pub mod crypto;
pub mod crypto_stream;
pub mod endpoint;
pub mod flow_control;
pub mod frame;
pub mod loss;
pub mod packet;
pub mod path;
pub mod random;
pub mod stream;
pub mod token;
pub mod transport_params;
pub mod version;

pub use cid::{ConnectionId, IssuedConnectionId, MAX_CID_LEN};
pub use error::{
    ConnectionError, ReadError, ReadExactError, SendDatagramError, StreamError, TransportError, TransportErrorCode,
    VarIntBoundsExceeded, WriteError,
};
pub use packet::EcnCodepoint;
pub use stream::{Dir, StreamId};
pub use time::Instant;
pub use varint::VarInt;

/// Converts an IPv4-mapped IPv6 address back to its IPv4 form.
///
/// Datagrams received on a dual-stack IPv6 socket report IPv4 peers as
/// IPv4-mapped IPv6 addresses. Connections store and compare peers in their
/// native family, so callers must normalize before routing or creating a
/// connection.
pub(crate) fn normalize_addr(addr: core::net::SocketAddr) -> core::net::SocketAddr {
    use core::net::{IpAddr, SocketAddr};

    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(ip) => SocketAddr::new(IpAddr::V4(ip), v6.port()),
            None => addr,
        },
        SocketAddr::V4(_) => addr,
    }
}

/// Which side of a connection an endpoint implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The client side.
    Client,
    /// The server side.
    Server,
}

impl Side {
    /// Returns the peer side.
    pub const fn peer(self) -> Self {
        match self {
            Self::Client => Self::Server,
            Self::Server => Self::Client,
        }
    }
}
