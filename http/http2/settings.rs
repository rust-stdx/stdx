//! HTTP/2 SETTINGS identifiers and validation.

use super::{DEFAULT_INITIAL_WINDOW_SIZE, DEFAULT_MAX_FRAME_SIZE, DEFAULT_MAX_HEADER_LIST_SIZE, Error};

/// The stream receive window this client advertises.
pub const LOCAL_INITIAL_WINDOW_SIZE: u32 = 1024 * 1024;

/// SETTINGS parameter identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum SettingId {
    /// SETTINGS_HEADER_TABLE_SIZE.
    HeaderTableSize = 0x01,
    /// SETTINGS_ENABLE_PUSH.
    EnablePush = 0x02,
    /// SETTINGS_MAX_CONCURRENT_STREAMS.
    MaxConcurrentStreams = 0x03,
    /// SETTINGS_INITIAL_WINDOW_SIZE.
    InitialWindowSize = 0x04,
    /// SETTINGS_MAX_FRAME_SIZE.
    MaxFrameSize = 0x05,
    /// SETTINGS_MAX_HEADER_LIST_SIZE.
    MaxHeaderListSize = 0x06,
    /// SETTINGS_ENABLE_CONNECT_PROTOCOL (RFC 8441).
    EnableConnectProtocol = 0x08,
    /// An unknown identifier.
    Unknown(u16),
}

impl SettingId {
    /// Converts a wire identifier.
    pub fn from_u16(value: u16) -> Self {
        match value {
            0x01 => SettingId::HeaderTableSize,
            0x02 => SettingId::EnablePush,
            0x03 => SettingId::MaxConcurrentStreams,
            0x04 => SettingId::InitialWindowSize,
            0x05 => SettingId::MaxFrameSize,
            0x06 => SettingId::MaxHeaderListSize,
            0x08 => SettingId::EnableConnectProtocol,
            other => SettingId::Unknown(other),
        }
    }

    /// Returns the wire identifier.
    pub fn as_u16(self) -> u16 {
        match self {
            SettingId::HeaderTableSize => 0x01,
            SettingId::EnablePush => 0x02,
            SettingId::MaxConcurrentStreams => 0x03,
            SettingId::InitialWindowSize => 0x04,
            SettingId::MaxFrameSize => 0x05,
            SettingId::MaxHeaderListSize => 0x06,
            SettingId::EnableConnectProtocol => 0x08,
            SettingId::Unknown(value) => value,
        }
    }
}

/// The effective peer SETTINGS.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// SETTINGS_HEADER_TABLE_SIZE.
    pub header_table_size: u32,
    /// SETTINGS_ENABLE_PUSH.
    pub enable_push: bool,
    /// SETTINGS_MAX_CONCURRENT_STREAMS.
    pub max_concurrent_streams: u32,
    /// SETTINGS_INITIAL_WINDOW_SIZE.
    pub initial_window_size: u32,
    /// SETTINGS_MAX_FRAME_SIZE.
    pub max_frame_size: u32,
    /// SETTINGS_MAX_HEADER_LIST_SIZE.
    pub max_header_list_size: u32,
    /// SETTINGS_ENABLE_CONNECT_PROTOCOL (RFC 8441).
    pub enable_connect_protocol: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            header_table_size: 4096,
            enable_push: true,
            max_concurrent_streams: u32::MAX,
            initial_window_size: DEFAULT_INITIAL_WINDOW_SIZE,
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            max_header_list_size: DEFAULT_MAX_HEADER_LIST_SIZE as u32,
            enable_connect_protocol: false,
        }
    }
}

impl Settings {
    /// Returns the SETTINGS this client sends.
    ///
    /// We advertise the conventional 4096-byte HPACK dynamic table. The
    /// decoder enforces this bound and accepts smaller peer size updates.
    pub fn local() -> Self {
        Settings {
            header_table_size: 4096,
            enable_push: false,
            max_concurrent_streams: 128,
            initial_window_size: LOCAL_INITIAL_WINDOW_SIZE,
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            max_header_list_size: DEFAULT_MAX_HEADER_LIST_SIZE as u32,
            enable_connect_protocol: false,
        }
    }

    /// Returns the local settings as wire pairs.
    pub fn local_pairs() -> Vec<(u16, u32)> {
        vec![
            (SettingId::HeaderTableSize.as_u16(), 4096),
            (SettingId::EnablePush.as_u16(), 0),
            (SettingId::MaxConcurrentStreams.as_u16(), 128),
            (SettingId::InitialWindowSize.as_u16(), LOCAL_INITIAL_WINDOW_SIZE),
            (SettingId::MaxFrameSize.as_u16(), DEFAULT_MAX_FRAME_SIZE),
            (SettingId::MaxHeaderListSize.as_u16(), DEFAULT_MAX_HEADER_LIST_SIZE as u32),
        ]
    }

    /// Applies and validates a peer SETTINGS frame.
    ///
    /// Returns the previous settings so the caller can adjust flow-control
    /// windows when `INITIAL_WINDOW_SIZE` changes.
    pub fn apply(&mut self, pairs: &[(u16, u32)]) -> Result<Settings, Error> {
        let previous = *self;
        let mut seen: small_collections::SmallVec<u16, 8> = small_collections::SmallVec::new();
        for (id, value) in pairs {
            if seen.contains(id) {
                return Err(Error::Protocol("duplicate SETTINGS identifier".into()));
            }
            seen.push(*id);
            match SettingId::from_u16(*id) {
                SettingId::HeaderTableSize => self.header_table_size = *value,
                SettingId::EnablePush => {
                    if *value > 1 {
                        return Err(Error::Protocol("invalid SETTINGS_ENABLE_PUSH".into()));
                    }
                    self.enable_push = *value == 1;
                }
                SettingId::MaxConcurrentStreams => self.max_concurrent_streams = *value,
                SettingId::InitialWindowSize => {
                    if *value > 0x7FFF_FFFF {
                        return Err(Error::Protocol("invalid SETTINGS_INITIAL_WINDOW_SIZE".into()));
                    }
                    self.initial_window_size = *value;
                }
                SettingId::MaxFrameSize => {
                    if !(16_384..=16_777_215).contains(value) {
                        return Err(Error::Protocol("invalid SETTINGS_MAX_FRAME_SIZE".into()));
                    }
                    self.max_frame_size = *value;
                }
                SettingId::MaxHeaderListSize => self.max_header_list_size = *value,
                SettingId::EnableConnectProtocol => {
                    if *value > 1 {
                        return Err(Error::Protocol("invalid SETTINGS_ENABLE_CONNECT_PROTOCOL".into()));
                    }
                    self.enable_connect_protocol = *value == 1;
                }
                SettingId::Unknown(_) => {}
            }
        }
        Ok(previous)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_initial_window() {
        let mut settings = Settings::default();
        assert!(settings.apply(&[(0x04, 0x8000_0000)]).is_err());
    }

    #[test]
    fn rejects_invalid_max_frame_size() {
        let mut settings = Settings::default();
        assert!(settings.apply(&[(0x05, 1024)]).is_err());
        assert!(settings.apply(&[(0x05, 20_000)]).is_ok());
    }

    #[test]
    fn ignores_unknown() {
        let mut settings = Settings::default();
        assert!(settings.apply(&[(0xffff, 1)]).is_ok());
    }

    #[test]
    fn applies_enable_connect_protocol() {
        let mut settings = Settings::default();
        assert!(!settings.enable_connect_protocol);
        settings.apply(&[(0x08, 1)]).unwrap();
        assert!(settings.enable_connect_protocol);
        assert!(settings.apply(&[(0x08, 2)]).is_err());
    }
}
