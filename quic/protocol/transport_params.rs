//! QUIC transport parameters (RFC 9000 §18, RFC 9368, RFC 9287, RFC 9221).

use alloc::vec::Vec;
use core::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

use small_collections::SmallVec;

use crate::protocol::{
    cid::{ConnectionId, MAX_CID_LEN},
    error::{TransportError, TransportErrorCode},
    varint::VarInt,
    version::{VERSION_INFORMATION_ID, Version},
};

const ORIGINAL_DESTINATION_CONNECTION_ID: u64 = 0x00;
const MAX_IDLE_TIMEOUT: u64 = 0x01;
const STATELESS_RESET_TOKEN: u64 = 0x02;
const MAX_UDP_PAYLOAD_SIZE: u64 = 0x03;
const INITIAL_MAX_DATA: u64 = 0x04;
const INITIAL_MAX_STREAM_DATA_BIDI_LOCAL: u64 = 0x05;
const INITIAL_MAX_STREAM_DATA_BIDI_REMOTE: u64 = 0x06;
const INITIAL_MAX_STREAM_DATA_UNI: u64 = 0x07;
const INITIAL_MAX_STREAMS_BIDI: u64 = 0x08;
const INITIAL_MAX_STREAMS_UNI: u64 = 0x09;
const ACK_DELAY_EXPONENT: u64 = 0x0a;
const MAX_ACK_DELAY: u64 = 0x0b;
const DISABLE_ACTIVE_MIGRATION: u64 = 0x0c;
const PREFERRED_ADDRESS: u64 = 0x0d;
const ACTIVE_CONNECTION_ID_LIMIT: u64 = 0x0e;
const INITIAL_SOURCE_CONNECTION_ID: u64 = 0x0f;
const RETRY_SOURCE_CONNECTION_ID: u64 = 0x10;
const MAX_DATAGRAM_FRAME_SIZE: u64 = 0x20;
const GREASE_QUIC_BIT: u64 = 0x2ab2;

/// The maximum number of distinct transport parameters accepted.
const MAX_PARAMS: usize = 256;

/// A server preferred address (RFC 9000 §18.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferredAddress {
    /// IPv4 address and port, if any.
    pub ipv4: Option<SocketAddrV4>,
    /// IPv6 address and port, if any.
    pub ipv6: Option<SocketAddrV6>,
    /// Connection ID to use on the new path.
    pub connection_id: ConnectionId,
    /// Stateless reset token for the new connection ID.
    pub reset_token: [u8; 16],
}

/// Version information from RFC 9368.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionInformation {
    /// The version the sender selected.
    pub chosen: u32,
    /// The versions the sender supports, including `chosen`.
    pub available: Vec<u32>,
}

/// The transport parameters negotiated during the TLS handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportParameters {
    /// Original destination connection ID (server only).
    pub original_destination_connection_id: Option<ConnectionId>,
    /// Idle timeout in milliseconds; `0` or absent disables it.
    pub max_idle_timeout: Option<u64>,
    /// Stateless reset token for the server's initial connection ID.
    pub stateless_reset_token: Option<[u8; 16]>,
    /// Maximum UDP payload size the sender can receive.
    pub max_udp_payload_size: u64,
    /// Initial connection-level flow-control limit.
    pub initial_max_data: u64,
    /// Initial flow-control limit for locally initiated bidirectional streams.
    pub initial_max_stream_data_bidi_local: u64,
    /// Initial flow-control limit for peer-initiated bidirectional streams.
    pub initial_max_stream_data_bidi_remote: u64,
    /// Initial flow-control limit for unidirectional streams.
    pub initial_max_stream_data_uni: u64,
    /// Initial number of peer-initiated bidirectional streams.
    pub initial_max_streams_bidi: u64,
    /// Initial number of peer-initiated unidirectional streams.
    pub initial_max_streams_uni: u64,
    /// ACK delay exponent.
    pub ack_delay_exponent: u64,
    /// Maximum ACK delay in milliseconds.
    pub max_ack_delay: u64,
    /// Whether the sender forbids active migration.
    pub disable_active_migration: bool,
    /// Server preferred address.
    pub preferred_address: Option<PreferredAddress>,
    /// Maximum number of connection IDs the sender will store.
    pub active_connection_id_limit: u64,
    /// The sender's initial source connection ID.
    pub initial_source_connection_id: Option<ConnectionId>,
    /// The Retry source connection ID (server only).
    pub retry_source_connection_id: Option<ConnectionId>,
    /// Maximum DATAGRAM frame size, if the extension is supported.
    pub max_datagram_frame_size: Option<u64>,
    /// Whether the sender accepts the GREASE QUIC bit.
    pub grease_quic_bit: bool,
    /// Version information extension.
    pub version_information: Option<VersionInformation>,
}

impl Default for TransportParameters {
    fn default() -> Self {
        Self {
            original_destination_connection_id: None,
            max_idle_timeout: None,
            stateless_reset_token: None,
            max_udp_payload_size: 65_527,
            initial_max_data: 0,
            initial_max_stream_data_bidi_local: 0,
            initial_max_stream_data_bidi_remote: 0,
            initial_max_stream_data_uni: 0,
            initial_max_streams_bidi: 0,
            initial_max_streams_uni: 0,
            ack_delay_exponent: 3,
            max_ack_delay: 25,
            disable_active_migration: false,
            preferred_address: None,
            active_connection_id_limit: 2,
            initial_source_connection_id: None,
            retry_source_connection_id: None,
            max_datagram_frame_size: None,
            grease_quic_bit: false,
            version_information: None,
        }
    }
}

impl TransportParameters {
    /// Validates values and side-specific constraints.
    pub fn validate(&self, side: crate::protocol::Side) -> Result<(), TransportError> {
        if self.ack_delay_exponent > 20 {
            return Err(param_error("ack_delay_exponent exceeds 20"));
        }
        if self.max_ack_delay > (1 << 14) - 1 {
            return Err(param_error("max_ack_delay is too large"));
        }
        if self.active_connection_id_limit < 2 {
            return Err(param_error("active_connection_id_limit is below 2"));
        }
        if self.initial_max_streams_bidi > (1 << 60) || self.initial_max_streams_uni > (1 << 60) {
            return Err(param_error("initial_max_streams exceeds 2^60"));
        }
        if self.max_udp_payload_size < 1200 {
            return Err(param_error("max_udp_payload_size is below 1200"));
        }
        // quiche advertises 65536 (the draft-01 recommendation) rather than
        // the RFC 9221 maximum of 65535. Accept both for interoperability;
        // larger values remain invalid.
        if self
            .max_datagram_frame_size
            .is_some_and(|size| size > u64::from(u16::MAX) + 1)
        {
            return Err(param_error("max_datagram_frame_size is too large"));
        }
        if side == crate::protocol::Side::Client {
            if self.original_destination_connection_id.is_some() {
                return Err(param_error("client sent original_destination_connection_id"));
            }
            if self.stateless_reset_token.is_some() {
                return Err(param_error("client sent stateless_reset_token"));
            }
            if self.preferred_address.is_some() {
                return Err(param_error("client sent preferred_address"));
            }
            if self.retry_source_connection_id.is_some() {
                return Err(param_error("client sent retry_source_connection_id"));
            }
        }
        if let Some(info) = &self.version_information {
            if info.available.is_empty() || !info.available.contains(&info.chosen) {
                return Err(param_error("invalid version_information"));
            }
            let mut seen: SmallVec<u32, 8> = SmallVec::new();
            for version in &info.available {
                if *version == 0 || seen.contains(version) {
                    return Err(param_error("invalid version_information version list"));
                }
                seen.push(*version);
            }
        }
        Ok(())
    }

    /// Encodes the parameters.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(cid) = &self.original_destination_connection_id {
            write_bytes(&mut out, ORIGINAL_DESTINATION_CONNECTION_ID, cid.as_bytes());
        }
        if let Some(timeout) = self.max_idle_timeout {
            write_varint(&mut out, MAX_IDLE_TIMEOUT, timeout);
        }
        if let Some(token) = &self.stateless_reset_token {
            write_bytes(&mut out, STATELESS_RESET_TOKEN, token);
        }
        write_varint(&mut out, MAX_UDP_PAYLOAD_SIZE, self.max_udp_payload_size);
        write_varint(&mut out, INITIAL_MAX_DATA, self.initial_max_data);
        write_varint(
            &mut out,
            INITIAL_MAX_STREAM_DATA_BIDI_LOCAL,
            self.initial_max_stream_data_bidi_local,
        );
        write_varint(
            &mut out,
            INITIAL_MAX_STREAM_DATA_BIDI_REMOTE,
            self.initial_max_stream_data_bidi_remote,
        );
        write_varint(&mut out, INITIAL_MAX_STREAM_DATA_UNI, self.initial_max_stream_data_uni);
        write_varint(&mut out, INITIAL_MAX_STREAMS_BIDI, self.initial_max_streams_bidi);
        write_varint(&mut out, INITIAL_MAX_STREAMS_UNI, self.initial_max_streams_uni);
        write_varint(&mut out, ACK_DELAY_EXPONENT, self.ack_delay_exponent);
        write_varint(&mut out, MAX_ACK_DELAY, self.max_ack_delay);
        if self.disable_active_migration {
            write_bytes(&mut out, DISABLE_ACTIVE_MIGRATION, &[]);
        }
        if let Some(preferred) = &self.preferred_address {
            let mut value = Vec::with_capacity(4 + 2 + 16 + 2 + 1 + preferred.connection_id.len() + 16);
            let v4 = preferred.ipv4;
            value.extend_from_slice(&v4.map_or(Ipv4Addr::UNSPECIFIED, |addr| *addr.ip()).octets());
            value.extend_from_slice(&v4.map_or(0, |addr| addr.port()).to_be_bytes());
            let v6 = preferred.ipv6;
            value.extend_from_slice(&v6.map_or(Ipv6Addr::UNSPECIFIED, |addr| *addr.ip()).octets());
            value.extend_from_slice(&v6.map_or(0, |addr| addr.port()).to_be_bytes());
            value.push(preferred.connection_id.len() as u8);
            value.extend_from_slice(preferred.connection_id.as_bytes());
            value.extend_from_slice(&preferred.reset_token);
            write_bytes(&mut out, PREFERRED_ADDRESS, &value);
        }
        write_varint(&mut out, ACTIVE_CONNECTION_ID_LIMIT, self.active_connection_id_limit);
        if let Some(cid) = &self.initial_source_connection_id {
            write_bytes(&mut out, INITIAL_SOURCE_CONNECTION_ID, cid.as_bytes());
        }
        if let Some(cid) = &self.retry_source_connection_id {
            write_bytes(&mut out, RETRY_SOURCE_CONNECTION_ID, cid.as_bytes());
        }
        if let Some(size) = self.max_datagram_frame_size {
            write_varint(&mut out, MAX_DATAGRAM_FRAME_SIZE, size);
        }
        if self.grease_quic_bit {
            write_bytes(&mut out, GREASE_QUIC_BIT, &[]);
        }
        if let Some(info) = &self.version_information {
            let mut value = Vec::with_capacity(4 + info.available.len() * 4);
            value.extend_from_slice(&info.chosen.to_be_bytes());
            for version in &info.available {
                value.extend_from_slice(&version.to_be_bytes());
            }
            write_bytes(&mut out, VERSION_INFORMATION_ID, &value);
        }
        out
    }

    /// Decodes transport parameters, rejecting duplicates and malformed
    /// values.
    pub fn decode(input: &[u8]) -> Result<Self, TransportError> {
        let mut params = Self::default();
        let mut seen: SmallVec<u64, 16> = SmallVec::new();
        let mut cursor = 0usize;
        while cursor < input.len() {
            let (id, n) = VarInt::decode(&input[cursor..]).map_err(|_| param_error("truncated parameter ID"))?;
            cursor += n;
            let (len, n) = VarInt::decode(&input[cursor..]).map_err(|_| param_error("truncated parameter length"))?;
            cursor += n;
            let len = usize::try_from(len.into_inner()).map_err(|_| param_error("parameter length overflow"))?;
            let end = cursor
                .checked_add(len)
                .ok_or_else(|| param_error("parameter length overflow"))?;
            if end > input.len() {
                return Err(param_error("truncated parameter value"));
            }
            let value = &input[cursor..end];
            cursor = end;
            let id = id.into_inner();
            if seen.len() >= MAX_PARAMS {
                return Err(param_error("too many transport parameters"));
            }
            if seen.contains(&id) {
                return Err(param_error("duplicate transport parameter"));
            }
            seen.push(id);

            match id {
                ORIGINAL_DESTINATION_CONNECTION_ID => {
                    params.original_destination_connection_id = Some(parse_cid(value)?);
                }
                MAX_IDLE_TIMEOUT => params.max_idle_timeout = Some(parse_varint(value)?),
                STATELESS_RESET_TOKEN => {
                    if value.len() != 16 {
                        return Err(param_error("stateless_reset_token has the wrong length"));
                    }
                    let mut token = [0u8; 16];
                    token.copy_from_slice(value);
                    params.stateless_reset_token = Some(token);
                }
                MAX_UDP_PAYLOAD_SIZE => params.max_udp_payload_size = parse_varint(value)?,
                INITIAL_MAX_DATA => params.initial_max_data = parse_varint(value)?,
                INITIAL_MAX_STREAM_DATA_BIDI_LOCAL => {
                    params.initial_max_stream_data_bidi_local = parse_varint(value)?;
                }
                INITIAL_MAX_STREAM_DATA_BIDI_REMOTE => {
                    params.initial_max_stream_data_bidi_remote = parse_varint(value)?;
                }
                INITIAL_MAX_STREAM_DATA_UNI => {
                    params.initial_max_stream_data_uni = parse_varint(value)?;
                }
                INITIAL_MAX_STREAMS_BIDI => params.initial_max_streams_bidi = parse_varint(value)?,
                INITIAL_MAX_STREAMS_UNI => params.initial_max_streams_uni = parse_varint(value)?,
                ACK_DELAY_EXPONENT => params.ack_delay_exponent = parse_varint(value)?,
                MAX_ACK_DELAY => params.max_ack_delay = parse_varint(value)?,
                DISABLE_ACTIVE_MIGRATION => {
                    if !value.is_empty() {
                        return Err(param_error("disable_active_migration must be empty"));
                    }
                    params.disable_active_migration = true;
                }
                PREFERRED_ADDRESS => params.preferred_address = Some(parse_preferred_address(value)?),
                ACTIVE_CONNECTION_ID_LIMIT => {
                    params.active_connection_id_limit = parse_varint(value)?;
                }
                INITIAL_SOURCE_CONNECTION_ID => {
                    params.initial_source_connection_id = Some(parse_cid(value)?);
                }
                RETRY_SOURCE_CONNECTION_ID => {
                    params.retry_source_connection_id = Some(parse_cid(value)?);
                }
                MAX_DATAGRAM_FRAME_SIZE => {
                    params.max_datagram_frame_size = Some(parse_varint(value)?);
                }
                GREASE_QUIC_BIT => {
                    if !value.is_empty() {
                        return Err(param_error("grease_quic_bit must be empty"));
                    }
                    params.grease_quic_bit = true;
                }
                VERSION_INFORMATION_ID => {
                    params.version_information = Some(parse_version_information(value)?);
                }
                _ => {}
            }
        }
        Ok(params)
    }

    /// Returns the effective maximum UDP payload size, clamped to a sane
    /// range.
    pub fn effective_max_udp_payload_size(&self) -> usize {
        usize::try_from(self.max_udp_payload_size)
            .unwrap_or(65_527)
            .clamp(1200, 65_527)
    }

    /// Returns the selected version from `version_information`, if any.
    pub fn selected_version(&self) -> Option<u32> {
        self.version_information.as_ref().map(|info| info.chosen)
    }

    /// Returns the version list from `version_information`, if any.
    pub fn available_versions(&self) -> Option<&[u32]> {
        self.version_information.as_ref().map(|info| info.available.as_slice())
    }

    /// Constructs local version information for the given supported versions.
    pub fn set_version_information(&mut self, chosen: Version, available: &[u32]) {
        self.version_information = Some(VersionInformation {
            chosen: chosen.to_u32(),
            available: available.to_vec(),
        });
    }
}

fn write_varint(out: &mut Vec<u8>, id: u64, value: u64) {
    VarInt::from_u64_saturating(id).encode(out);
    let value = VarInt::from_u64_saturating(value);
    VarInt::from_u64_saturating(value.size() as u64).encode(out);
    value.encode(out);
}

fn write_bytes(out: &mut Vec<u8>, id: u64, value: &[u8]) {
    VarInt::from_u64_saturating(id).encode(out);
    VarInt::from_u64_saturating(value.len() as u64).encode(out);
    out.extend_from_slice(value);
}

fn parse_varint(value: &[u8]) -> Result<u64, TransportError> {
    let (decoded, consumed) = VarInt::decode(value).map_err(|_| param_error("malformed varint parameter"))?;
    if consumed != value.len() {
        return Err(param_error("malformed varint parameter"));
    }
    Ok(decoded.into_inner())
}

fn parse_cid(value: &[u8]) -> Result<ConnectionId, TransportError> {
    if value.len() > MAX_CID_LEN {
        return Err(param_error("connection ID is too long"));
    }
    ConnectionId::new(value).ok_or_else(|| param_error("invalid connection ID"))
}

fn parse_preferred_address(value: &[u8]) -> Result<PreferredAddress, TransportError> {
    if value.len() < 4 + 2 + 16 + 2 + 1 + 16 {
        return Err(param_error("truncated preferred_address"));
    }
    let mut cursor = 0usize;
    let ipv4 = Ipv4Addr::new(value[0], value[1], value[2], value[3]);
    cursor += 4;
    let port4 = u16::from_be_bytes([value[cursor], value[cursor + 1]]);
    cursor += 2;
    let ipv6 = Ipv6Addr::from(<[u8; 16]>::try_from(&value[cursor..cursor + 16]).unwrap());
    cursor += 16;
    let port6 = u16::from_be_bytes([value[cursor], value[cursor + 1]]);
    cursor += 2;
    let cid_len = value[cursor] as usize;
    cursor += 1;
    if cid_len == 0 || cid_len > MAX_CID_LEN || value.len() < cursor + cid_len + 16 {
        return Err(param_error("invalid preferred_address connection ID"));
    }
    let connection_id = ConnectionId::new(&value[cursor..cursor + cid_len])
        .ok_or_else(|| param_error("invalid preferred_address connection ID"))?;
    cursor += cid_len;
    let mut reset_token = [0u8; 16];
    reset_token.copy_from_slice(&value[cursor..cursor + 16]);
    cursor += 16;
    if cursor != value.len() {
        return Err(param_error("trailing bytes in preferred_address"));
    }
    Ok(PreferredAddress {
        ipv4: (port4 != 0 && !ipv4.is_unspecified()).then_some(SocketAddrV4::new(ipv4, port4)),
        ipv6: (port6 != 0 && !ipv6.is_unspecified()).then_some(SocketAddrV6::new(ipv6, port6, 0, 0)),
        connection_id,
        reset_token,
    })
}

fn parse_version_information(value: &[u8]) -> Result<VersionInformation, TransportError> {
    if value.len() < 4 || !value.len().is_multiple_of(4) {
        return Err(param_error("malformed version_information"));
    }
    let chosen = u32::from_be_bytes([value[0], value[1], value[2], value[3]]);
    if chosen == 0 {
        return Err(param_error("version_information chosen version is zero"));
    }
    let mut available = Vec::with_capacity((value.len() - 4) / 4);
    let (chunks, _) = value[4..].as_chunks::<4>();
    for chunk in chunks {
        available.push(u32::from_be_bytes(*chunk));
    }
    Ok(VersionInformation {
        chosen,
        available,
    })
}

fn param_error(reason: &'static str) -> TransportError {
    TransportError::new(TransportErrorCode::TRANSPORT_PARAMETER_ERROR, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip() {
        let params = TransportParameters::default();
        let encoded = params.encode();
        let decoded = TransportParameters::decode(&encoded).unwrap();
        assert_eq!(decoded, params);
    }

    #[test]
    fn duplicate_parameter_is_rejected() {
        let mut bytes = Vec::new();
        write_varint(&mut bytes, ACK_DELAY_EXPONENT, 3);
        write_varint(&mut bytes, ACK_DELAY_EXPONENT, 4);
        assert!(TransportParameters::decode(&bytes).is_err());
    }

    #[test]
    fn truncated_value_is_rejected() {
        let bytes = [0x03, 0x04, 0x00];
        assert!(TransportParameters::decode(&bytes).is_err());
    }

    #[test]
    fn invalid_values_are_rejected() {
        let mut params = TransportParameters {
            ack_delay_exponent: 21,
            ..Default::default()
        };
        assert!(params.validate(crate::protocol::Side::Client).is_err());
        params.ack_delay_exponent = 3;
        params.active_connection_id_limit = 1;
        assert!(params.validate(crate::protocol::Side::Client).is_err());
    }

    #[test]
    fn version_information_round_trip() {
        let mut params = TransportParameters::default();
        params.set_version_information(Version::V2, &[VERSION_INFORMATION_ID as u32, 1]);
        let encoded = params.encode();
        let decoded = TransportParameters::decode(&encoded).unwrap();
        assert_eq!(decoded.selected_version(), Some(Version::V2.to_u32()));
    }
}
