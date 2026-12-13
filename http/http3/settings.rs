//! HTTP/3 SETTINGS identifiers and validation.

use small_collections::SmallVec;

/// SETTINGS_QPACK_MAX_TABLE_CAPACITY.
pub const QPACK_MAX_TABLE_CAPACITY: u64 = 0x01;
/// Reserved HTTP/2 setting identifier.
pub const RESERVED_HTTP2_0X2: u64 = 0x02;
/// Reserved HTTP/2 setting identifier.
pub const RESERVED_HTTP2_0X3: u64 = 0x03;
/// Reserved HTTP/2 setting identifier.
pub const RESERVED_HTTP2_0X4: u64 = 0x04;
/// Reserved HTTP/2 setting identifier.
pub const RESERVED_HTTP2_0X5: u64 = 0x05;
/// SETTINGS_MAX_FIELD_SECTION_SIZE.
pub const MAX_FIELD_SECTION_SIZE: u64 = 0x06;
/// SETTINGS_QPACK_BLOCKED_STREAMS.
pub const QPACK_BLOCKED_STREAMS: u64 = 0x07;
/// SETTINGS_ENABLE_CONNECT_PROTOCOL.
pub const ENABLE_CONNECT_PROTOCOL: u64 = 0x08;
/// SETTINGS_H3_DATAGRAM.
pub const H3_DATAGRAM: u64 = 0x33;

/// The effective peer SETTINGS.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// Maximum decoded field section size the peer accepts.
    pub max_field_section_size: u64,
    /// The peer's QPACK decoder dynamic table capacity.
    pub qpack_max_table_capacity: u64,
    /// The peer's QPACK blocked-stream limit.
    pub qpack_blocked_streams: u64,
    /// Whether the peer supports extended CONNECT.
    pub enable_connect_protocol: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            max_field_section_size: u64::MAX,
            qpack_max_table_capacity: 0,
            qpack_blocked_streams: 0,
            enable_connect_protocol: false,
        }
    }
}

impl Settings {
    /// Returns the settings this client sends.
    pub fn local() -> Self {
        Self::local_with(crate::http3::DEFAULT_HTTP3_MAX_FIELD_SECTION_SIZE as u64)
    }

    /// Returns the local settings for a specific maximum decoded field section
    /// size. The advertised value must match the decoder limit.
    pub fn local_with(max_field_section_size: u64) -> Self {
        Self::local_with_qpack(max_field_section_size, crate::http3::qpack::DEFAULT_MAX_TABLE_CAPACITY as u64)
    }

    /// Returns the local settings with explicit QPACK dynamic-table limits.
    pub fn local_with_qpack(max_field_section_size: u64, qpack_max_table_capacity: u64) -> Self {
        Settings {
            max_field_section_size,
            qpack_max_table_capacity,
            qpack_blocked_streams: 0,
            enable_connect_protocol: false,
        }
    }

    /// Returns the local settings as wire pairs.
    pub fn local_pairs() -> Vec<(u64, u64)> {
        Self::local_pairs_with(crate::http3::DEFAULT_HTTP3_MAX_FIELD_SECTION_SIZE as u64)
    }

    /// Returns local settings as wire pairs with a specific field section size.
    pub fn local_pairs_with(max_field_section_size: u64) -> Vec<(u64, u64)> {
        Self::local_pairs_with_qpack(max_field_section_size, crate::http3::qpack::DEFAULT_MAX_TABLE_CAPACITY as u64)
    }

    /// Returns local settings as wire pairs with explicit QPACK limits.
    pub fn local_pairs_with_qpack(max_field_section_size: u64, qpack_max_table_capacity: u64) -> Vec<(u64, u64)> {
        Self::local_pairs_with_qpack_and_connect(max_field_section_size, qpack_max_table_capacity, false)
    }

    /// Returns local settings as wire pairs, optionally advertising extended
    /// `CONNECT` support (RFC 9220, RFC 8441 setting `0x08`).
    pub fn local_pairs_with_qpack_and_connect(
        max_field_section_size: u64,
        qpack_max_table_capacity: u64,
        enable_connect_protocol: bool,
    ) -> Vec<(u64, u64)> {
        let mut pairs = vec![
            (MAX_FIELD_SECTION_SIZE, max_field_section_size),
            (QPACK_MAX_TABLE_CAPACITY, qpack_max_table_capacity),
            (QPACK_BLOCKED_STREAMS, 0),
        ];
        if enable_connect_protocol {
            pairs.push((ENABLE_CONNECT_PROTOCOL, 1));
        }
        pairs
    }

    /// Applies a peer SETTINGS frame.
    pub fn apply(&mut self, pairs: &[(u64, u64)]) -> Result<(), &'static str> {
        const MAX_SETTINGS: usize = 64;
        if pairs.len() > MAX_SETTINGS {
            return Err("too many HTTP/3 settings");
        }
        let mut seen: SmallVec<u64, 8> = SmallVec::new();
        for (id, value) in pairs {
            if matches!(*id, 0x02..=0x05) {
                return Err("reserved HTTP/2 setting identifier");
            }
            if seen.contains(id) {
                return Err("duplicate HTTP/3 setting identifier");
            }
            seen.push(*id);
            match *id {
                MAX_FIELD_SECTION_SIZE => self.max_field_section_size = *value,
                QPACK_MAX_TABLE_CAPACITY => self.qpack_max_table_capacity = *value,
                QPACK_BLOCKED_STREAMS => self.qpack_blocked_streams = *value,
                ENABLE_CONNECT_PROTOCOL => {
                    if *value > 1 {
                        return Err("invalid SETTINGS_ENABLE_CONNECT_PROTOCOL");
                    }
                    self.enable_connect_protocol = *value == 1;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_duplicates() {
        let mut settings = Settings::default();
        assert!(
            settings
                .apply(&[(MAX_FIELD_SECTION_SIZE, 1), (MAX_FIELD_SECTION_SIZE, 2)])
                .is_err()
        );
    }

    #[test]
    fn rejects_reserved_http2_ids() {
        let mut settings = Settings::default();
        assert!(settings.apply(&[(0x04, 1)]).is_err());
    }

    #[test]
    fn accepts_known_and_unknown() {
        let mut settings = Settings::default();
        assert!(settings.apply(&[(MAX_FIELD_SECTION_SIZE, 100), (0xdead, 1)]).is_ok());
    }

    #[test]
    fn local_pairs_use_the_configured_field_section_size() {
        let pairs = Settings::local_pairs_with(32 * 1024);
        assert!(pairs.contains(&(MAX_FIELD_SECTION_SIZE, 32 * 1024)));
        let settings = Settings::local_with(32 * 1024);
        assert_eq!(settings.max_field_section_size, 32 * 1024);
    }

    #[test]
    fn local_pairs_advertise_the_dynamic_table_capacity() {
        let pairs = Settings::local_pairs();
        assert!(pairs.contains(&(QPACK_MAX_TABLE_CAPACITY, 4096)));
        assert!(pairs.contains(&(QPACK_BLOCKED_STREAMS, 0)));
        let stateless = Settings::local_pairs_with_qpack(64 * 1024, 0);
        assert!(stateless.contains(&(QPACK_MAX_TABLE_CAPACITY, 0)));
    }

    #[test]
    fn rejects_too_many_settings() {
        let pairs: Vec<(u64, u64)> = (0..65).map(|id| (0x1000 + id, 1)).collect();
        let mut settings = Settings::default();
        assert!(settings.apply(&pairs).is_err());
    }
}
