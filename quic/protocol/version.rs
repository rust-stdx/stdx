//! QUIC versions and long-header packet types (RFC 9000, RFC 9369).

use crate::protocol::packet::PacketType;

/// QUIC version 1 (`0x00000001`).
pub const VERSION_1: u32 = 0x0000_0001;
/// QUIC version 2 (`0x6b3343cf`, RFC 9369).
pub const VERSION_2: u32 = 0x6b33_43cf;

/// A supported QUIC version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Version {
    /// RFC 9000.
    #[default]
    V1,
    /// RFC 9369.
    V2,
}

impl Version {
    /// Returns the wire version.
    pub const fn to_u32(self) -> u32 {
        match self {
            Self::V1 => VERSION_1,
            Self::V2 => VERSION_2,
        }
    }

    /// Parses a wire version.
    pub const fn from_u32(value: u32) -> Option<Self> {
        match value {
            VERSION_1 => Some(Self::V1),
            VERSION_2 => Some(Self::V2),
            _ => None,
        }
    }

    /// Returns the long-header packet type for the given first-byte bits.
    ///
    /// The `type_bits` argument must be `(first_byte >> 4) & 0x03`.
    pub const fn packet_type(self, type_bits: u8) -> Option<PacketType> {
        match (self, type_bits) {
            (Self::V1, 0x0) | (Self::V2, 0x1) => Some(PacketType::Initial),
            (Self::V1, 0x1) | (Self::V2, 0x2) => Some(PacketType::ZeroRtt),
            (Self::V1, 0x2) | (Self::V2, 0x3) => Some(PacketType::Handshake),
            (Self::V1, 0x3) | (Self::V2, 0x0) => Some(PacketType::Retry),
            _ => None,
        }
    }

    /// Returns the first-byte type bits for a packet type.
    pub const fn packet_type_bits(self, packet_type: PacketType) -> u8 {
        match (self, packet_type) {
            (Self::V1, PacketType::Initial) | (Self::V2, PacketType::Retry) => 0x0,
            (Self::V1, PacketType::ZeroRtt) | (Self::V2, PacketType::Initial) => 0x1,
            (Self::V1, PacketType::Handshake) | (Self::V2, PacketType::ZeroRtt) => 0x2,
            (Self::V1, PacketType::Retry) | (Self::V2, PacketType::Handshake) => 0x3,
        }
    }
}

/// Transport parameter identifiers used by the version-information extension
/// (RFC 9368).
pub const VERSION_INFORMATION_ID: u64 = 0x11;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_type_bits_are_version_specific() {
        for version in [Version::V1, Version::V2] {
            for packet_type in [
                PacketType::Initial,
                PacketType::ZeroRtt,
                PacketType::Handshake,
                PacketType::Retry,
            ] {
                let bits = version.packet_type_bits(packet_type);
                assert_eq!(version.packet_type(bits), Some(packet_type));
            }
        }
    }

    #[test]
    fn v2_type_bits_differ_from_v1() {
        assert_ne!(
            Version::V1.packet_type_bits(PacketType::Initial),
            Version::V2.packet_type_bits(PacketType::Initial)
        );
    }
}
