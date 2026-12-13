//! QUIC packet headers and packet-number encoding (RFC 9000 §17).

use alloc::vec::Vec;
use core::fmt;

use bytes::Bytes;

use crate::protocol::{
    cid::{ConnectionId, MAX_CID_LEN},
    varint::VarInt,
    version::Version,
};

/// Long-header packet type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PacketType {
    /// Initial.
    Initial,
    /// 0-RTT.
    ZeroRtt,
    /// Handshake.
    Handshake,
    /// Retry.
    Retry,
}

/// Packet-number space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpaceId {
    /// Initial.
    Initial,
    /// Handshake.
    Handshake,
    /// 0-RTT and 1-RTT application data.
    Data,
}

impl SpaceId {
    /// Returns all spaces in discard order.
    pub const fn all() -> [Self; 3] {
        [Self::Initial, Self::Handshake, Self::Data]
    }

    /// Returns a stable index.
    pub const fn index(self) -> usize {
        match self {
            Self::Initial => 0,
            Self::Handshake => 1,
            Self::Data => 2,
        }
    }
}

/// An ECN codepoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EcnCodepoint {
    /// ECT(0).
    Ect0,
    /// ECT(1).
    Ect1,
    /// CE.
    Ce,
}

impl EcnCodepoint {
    /// Returns the two-bit ECN value.
    pub const fn bits(self) -> u8 {
        match self {
            Self::Ect0 => 0b10,
            Self::Ect1 => 0b01,
            Self::Ce => 0b11,
        }
    }
}

/// A parsed invariant packet header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketHeader {
    /// A long header with a supported version.
    Long {
        /// The packet type.
        packet_type: PacketType,
        /// The QUIC version.
        version: Version,
        /// Destination connection ID.
        dst_cid: ConnectionId,
        /// Source connection ID.
        src_cid: ConnectionId,
        /// Initial token, for Initial packets.
        token: Bytes,
        /// Offset of the packet number field.
        pn_offset: usize,
        /// Total packet length in the datagram, including header and payload.
        packet_len: usize,
        /// Declared payload length (packet number + frames + AEAD tag).
        payload_len: u64,
    },
    /// A Retry packet.
    Retry {
        /// The QUIC version.
        version: Version,
        /// Destination connection ID.
        dst_cid: ConnectionId,
        /// Source connection ID.
        src_cid: ConnectionId,
        /// Retry token (excluding the 16-byte integrity tag).
        token: Bytes,
        /// Total packet length.
        packet_len: usize,
    },
    /// A Version Negotiation packet.
    VersionNegotiate {
        /// Destination connection ID (the client's source CID).
        dst_cid: ConnectionId,
        /// Source connection ID (the client's destination CID).
        src_cid: ConnectionId,
        /// The version list as raw bytes (multiple of four).
        versions: Bytes,
        /// Total packet length.
        packet_len: usize,
    },
    /// A short header (1-RTT).
    Short {
        /// Destination connection ID.
        dst_cid: ConnectionId,
        /// Offset of the packet number field.
        pn_offset: usize,
        /// Total packet length (the rest of the datagram).
        packet_len: usize,
    },
}

impl PacketHeader {
    /// Returns the destination connection ID.
    pub fn dst_cid(&self) -> &ConnectionId {
        match self {
            Self::Long {
                dst_cid, ..
            }
            | Self::Retry {
                dst_cid, ..
            }
            | Self::VersionNegotiate {
                dst_cid, ..
            }
            | Self::Short {
                dst_cid, ..
            } => dst_cid,
        }
    }

    /// Returns the source connection ID, if present.
    pub fn src_cid(&self) -> Option<&ConnectionId> {
        match self {
            Self::Long {
                src_cid, ..
            }
            | Self::Retry {
                src_cid, ..
            }
            | Self::VersionNegotiate {
                src_cid, ..
            } => Some(src_cid),
            Self::Short {
                ..
            } => None,
        }
    }

    /// Returns the packet-number space.
    pub fn space(&self) -> Option<SpaceId> {
        match self {
            Self::Long {
                packet_type: PacketType::Initial,
                ..
            } => Some(SpaceId::Initial),
            Self::Long {
                packet_type: PacketType::Handshake,
                ..
            } => Some(SpaceId::Handshake),
            Self::Long {
                packet_type: PacketType::ZeroRtt,
                ..
            }
            | Self::Short {
                ..
            } => Some(SpaceId::Data),
            _ => None,
        }
    }

    /// Returns `true` for Initial packets.
    pub fn is_initial(&self) -> bool {
        matches!(
            self,
            Self::Long {
                packet_type: PacketType::Initial,
                ..
            }
        )
    }

    /// Returns `true` for 0-RTT packets.
    pub fn is_0rtt(&self) -> bool {
        matches!(
            self,
            Self::Long {
                packet_type: PacketType::ZeroRtt,
                ..
            }
        )
    }

    /// Returns `true` for short-header packets.
    pub fn is_short(&self) -> bool {
        matches!(self, Self::Short { .. })
    }

    /// Returns the packet length in the datagram.
    pub fn packet_len(&self) -> usize {
        match self {
            Self::Long {
                packet_len, ..
            }
            | Self::Retry {
                packet_len, ..
            }
            | Self::VersionNegotiate {
                packet_len, ..
            }
            | Self::Short {
                packet_len, ..
            } => *packet_len,
        }
    }

    /// Returns the offset of the packet number field, if protected.
    pub fn pn_offset(&self) -> Option<usize> {
        match self {
            Self::Long {
                pn_offset, ..
            }
            | Self::Short {
                pn_offset, ..
            } => Some(*pn_offset),
            _ => None,
        }
    }

    /// Returns the declared payload length, if present.
    pub fn payload_len(&self) -> Option<u64> {
        match self {
            Self::Long {
                payload_len, ..
            } => Some(*payload_len),
            _ => None,
        }
    }
}

/// A packet header decoding error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketError {
    /// The datagram is empty or truncated.
    UnexpectedEnd,
    /// The fixed bit is unset and GREASE is not enabled.
    FixedBitUnset,
    /// A connection ID length exceeds 20.
    InvalidConnectionIdLength,
    /// The version is not supported.
    UnsupportedVersion(u32),
    /// The long-header packet type is invalid.
    InvalidPacketType,
    /// The packet length is inconsistent.
    InvalidLength,
    /// A Retry packet is too short to contain its integrity tag.
    RetryTooShort,
}

impl fmt::Display for PacketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEnd => f.write_str("unexpected end of packet"),
            Self::FixedBitUnset => f.write_str("fixed bit is unset"),
            Self::InvalidConnectionIdLength => f.write_str("invalid connection ID length"),
            Self::UnsupportedVersion(version) => write!(f, "unsupported QUIC version {version:#x}"),
            Self::InvalidPacketType => f.write_str("invalid long-header packet type"),
            Self::InvalidLength => f.write_str("invalid packet length"),
            Self::RetryTooShort => f.write_str("Retry packet is too short"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for PacketError {}

/// Parses the invariant header of one packet at the start of `datagram`.
///
/// Returns the header and the number of bytes the packet occupies. The caller
/// may pass the remaining bytes to this function again to process coalesced
/// packets. `cid_len` is the locally configured short-header connection ID
/// length.
pub fn parse_invariant(
    datagram: &[u8],
    cid_len: usize,
    grease_quic_bit: bool,
) -> Result<(PacketHeader, usize), PacketError> {
    let first = *datagram.first().ok_or(PacketError::UnexpectedEnd)?;

    if first & 0x80 == 0 {
        if !grease_quic_bit && first & 0x40 == 0 {
            return Err(PacketError::FixedBitUnset);
        }
        if datagram.len() < 1 + cid_len {
            return Err(PacketError::UnexpectedEnd);
        }
        let dcid = ConnectionId::new(&datagram[1..1 + cid_len]).ok_or(PacketError::InvalidConnectionIdLength)?;
        let pn_offset = 1 + cid_len;
        return Ok((
            PacketHeader::Short {
                dst_cid: dcid,
                pn_offset,
                packet_len: datagram.len(),
            },
            datagram.len(),
        ));
    }

    if datagram.len() < 5 {
        return Err(PacketError::UnexpectedEnd);
    }
    let version_raw = u32::from_be_bytes([datagram[1], datagram[2], datagram[3], datagram[4]]);
    // Version Negotiation's first byte is an Unused field; only require the
    // fixed bit for real long-header packets (RFC 9000 §17.2.1).
    if version_raw != 0 && !grease_quic_bit && first & 0x40 == 0 {
        return Err(PacketError::FixedBitUnset);
    }
    let mut cursor = 5usize;
    if cursor >= datagram.len() {
        return Err(PacketError::UnexpectedEnd);
    }
    let (dst_cid, consumed) =
        ConnectionId::decode_long(&datagram[cursor..]).ok_or(PacketError::InvalidConnectionIdLength)?;
    cursor += consumed;
    if cursor >= datagram.len() {
        return Err(PacketError::UnexpectedEnd);
    }
    let (src_cid, consumed) =
        ConnectionId::decode_long(&datagram[cursor..]).ok_or(PacketError::InvalidConnectionIdLength)?;
    cursor += consumed;

    if version_raw == 0 {
        if datagram.len() < cursor {
            return Err(PacketError::UnexpectedEnd);
        }
        let versions = Bytes::copy_from_slice(&datagram[cursor..]);
        return Ok((
            PacketHeader::VersionNegotiate {
                dst_cid,
                src_cid,
                versions,
                packet_len: datagram.len(),
            },
            datagram.len(),
        ));
    }

    let Some(version) = Version::from_u32(version_raw) else {
        return Err(PacketError::UnsupportedVersion(version_raw));
    };
    let packet_type = version
        .packet_type((first >> 4) & 0x03)
        .ok_or(PacketError::InvalidPacketType)?;

    if packet_type == PacketType::Retry {
        if datagram.len() < cursor + 16 {
            return Err(PacketError::RetryTooShort);
        }
        let token = Bytes::copy_from_slice(&datagram[cursor..datagram.len() - 16]);
        return Ok((
            PacketHeader::Retry {
                version,
                dst_cid,
                src_cid,
                token,
                packet_len: datagram.len(),
            },
            datagram.len(),
        ));
    }

    let token = if packet_type == PacketType::Initial {
        let (len, consumed) = VarInt::decode(&datagram[cursor..]).map_err(|_| PacketError::UnexpectedEnd)?;
        cursor += consumed;
        let len = usize::try_from(len.into_inner()).map_err(|_| PacketError::InvalidLength)?;
        if datagram.len() < cursor + len {
            return Err(PacketError::UnexpectedEnd);
        }
        let token = Bytes::copy_from_slice(&datagram[cursor..cursor + len]);
        cursor += len;
        token
    } else {
        Bytes::new()
    };

    let (payload_len, consumed) = VarInt::decode(&datagram[cursor..]).map_err(|_| PacketError::UnexpectedEnd)?;
    cursor += consumed;
    let payload_len = payload_len.into_inner();
    let payload_len_usize = usize::try_from(payload_len).map_err(|_| PacketError::InvalidLength)?;
    let packet_len = cursor
        .checked_add(payload_len_usize)
        .ok_or(PacketError::InvalidLength)?;
    if datagram.len() < packet_len {
        return Err(PacketError::UnexpectedEnd);
    }

    Ok((
        PacketHeader::Long {
            packet_type,
            version,
            dst_cid,
            src_cid,
            token,
            pn_offset: cursor,
            packet_len,
            payload_len,
        },
        packet_len,
    ))
}

/// A truncated packet number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketNumber {
    value: u32,
    len: usize,
}

impl PacketNumber {
    /// Encodes a packet number using the minimum number of bytes needed to
    /// distinguish it from `largest_acked`.
    pub fn new(packet_number: u64, largest_acked: u64) -> Self {
        let range = packet_number.saturating_sub(largest_acked).saturating_mul(2);
        let len = if range < (1 << 8) {
            1
        } else if range < (1 << 16) {
            2
        } else if range < (1 << 24) {
            3
        } else {
            4
        };
        Self {
            value: packet_number as u32,
            len,
        }
    }

    /// Creates a truncated packet number with an explicit length.
    pub fn with_len(packet_number: u64, len: usize) -> Self {
        let len = len.clamp(1, 4);
        Self {
            value: packet_number as u32,
            len,
        }
    }

    /// Returns the encoded length (1..=4).
    #[allow(clippy::len_without_is_empty)]
    pub const fn len(self) -> usize {
        self.len
    }

    /// Encodes the packet number into `out`.
    pub fn encode(self, out: &mut impl Extend<u8>) {
        let bytes = self.value.to_be_bytes();
        out.extend(bytes[4 - self.len..].iter().copied());
    }

    /// Decodes a truncated packet number.
    pub fn decode(input: &[u8], len: usize) -> Option<Self> {
        if len == 0 || len > 4 || input.len() < len {
            return None;
        }
        let mut bytes = [0u8; 4];
        bytes[4 - len..].copy_from_slice(&input[..len]);
        Some(Self {
            value: u32::from_be_bytes(bytes),
            len,
        })
    }

    /// Expands a truncated packet number (RFC 9000 Appendix A.3).
    ///
    /// The two guards in the RFC pseudocode (`candidate < 2^62 - win` before
    /// adding and `candidate >= win` before subtracting) are required: without
    /// them a one-byte packet number can wrap to a value near `u64::MAX` and
    /// desynchronize or close the connection.
    pub fn expand(self, largest_received: u64) -> u64 {
        let truncated = self.value as u64;
        let nbits = self.len * 8;
        let win = 1u64 << nbits;
        let hwin = win / 2;
        let mask = win - 1;
        let expected = largest_received.wrapping_add(1);
        let candidate = (expected & !mask) | truncated;
        if expected >= hwin && candidate <= expected - hwin && candidate < (1u64 << 62) - win {
            candidate + win
        } else if candidate > expected.saturating_add(hwin) && candidate >= win {
            candidate - win
        } else {
            candidate
        }
    }
}

/// Reads the packet-number length from an unprotected first byte.
pub const fn packet_number_length(first: u8) -> usize {
    1 + (first & 0x03) as usize
}

/// Builds invariant long-header bytes.
pub fn encode_long_header(
    out: &mut Vec<u8>,
    version: Version,
    packet_type: PacketType,
    first_byte_bits: u8,
    dcid: &ConnectionId,
    scid: &ConnectionId,
) {
    out.push(0xc0 | (version.packet_type_bits(packet_type) << 4) | (first_byte_bits & 0x0f));
    out.extend_from_slice(&version.to_u32().to_be_bytes());
    dcid.encode_long(out);
    scid.encode_long(out);
}

/// Builds a Version Negotiation packet.
pub fn encode_version_negotiation(out: &mut Vec<u8>, dcid: &ConnectionId, scid: &ConnectionId, versions: &[u32]) {
    out.push(0x80);
    out.extend_from_slice(&0u32.to_be_bytes());
    dcid.encode_long(out);
    scid.encode_long(out);
    for version in versions {
        out.extend_from_slice(&version.to_be_bytes());
    }
}

/// Validates and parses a Version Negotiation version list.
pub fn parse_version_list(bytes: &[u8]) -> Result<Vec<u32>, PacketError> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(PacketError::InvalidLength);
    }
    let mut versions = Vec::with_capacity(bytes.len() / 4);
    let (chunks, _) = bytes.as_chunks::<4>();
    for chunk in chunks {
        let version = u32::from_be_bytes(*chunk);
        if version == 0 || versions.contains(&version) {
            return Err(PacketError::InvalidLength);
        }
        versions.push(version);
    }
    Ok(versions)
}

/// Returns the header protection sample range for a packet.
pub fn header_protection_sample(packet: &[u8], pn_offset: usize, sample_len: usize) -> Option<&[u8]> {
    let start = pn_offset.checked_add(4)?;
    let end = start.checked_add(sample_len)?;
    packet.get(start..end)
}

/// Returns the maximum short-header connection ID length.
pub const fn max_cid_len() -> usize {
    MAX_CID_LEN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_number_expansion_matches_rfc_example() {
        // RFC 9000 Appendix A.3, with a 2-byte packet number.
        let pn = PacketNumber::decode(&[0xac, 0x5c], 2).unwrap();
        assert_eq!(pn.expand(0xa82f30ea), 0xa82f30ea + 0xac5c - 0x30ea);
    }

    #[test]
    fn packet_number_expansion_handles_boundaries() {
        // RFC 9000 Appendix A.3: a one-byte PN 200 after largest_received=0 is
        // 200, not a wrapped value near u64::MAX.
        let pn = PacketNumber::decode(&[200], 1).unwrap();
        assert_eq!(pn.expand(0), 200);
        // One-byte PN 10 after 200 is 266 (add one window).
        let pn = PacketNumber::decode(&[10], 1).unwrap();
        assert_eq!(pn.expand(200), 266);
        // A PN in the expected window is unchanged.
        let pn = PacketNumber::decode(&[201], 1).unwrap();
        assert_eq!(pn.expand(200), 201);
    }

    #[test]
    fn packet_number_round_trip() {
        for value in [0u64, 1, 0xff, 0x100, 0xffff, 0x10000, 0xffff_ffff] {
            let pn = PacketNumber::new(value, value.saturating_sub(1));
            let mut out = Vec::new();
            pn.encode(&mut out);
            assert_eq!(out.len(), pn.len());
            let decoded = PacketNumber::decode(&out, out.len()).unwrap();
            assert_eq!(decoded.expand(value.saturating_sub(1)), value);
        }
    }

    #[test]
    fn short_header_parsing_is_bounds_checked() {
        let data = Bytes::from_static(&[0x40, 1, 2]);
        assert_eq!(parse_invariant(&data, 8, false), Err(PacketError::UnexpectedEnd));
    }

    #[test]
    fn long_header_parsing_is_bounds_checked() {
        let data = Bytes::from_static(&[0xc0, 0, 0, 0, 1]);
        assert_eq!(parse_invariant(&data, 8, false), Err(PacketError::UnexpectedEnd));
    }
}
