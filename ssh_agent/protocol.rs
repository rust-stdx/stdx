//! SSH agent wire-format parsing and request encoding.
//!
//! The agent protocol is a sequence of length-prefixed frames:
//!
//! ```text
//! uint32  length (includes the type byte)
//! byte    message type
//! byte[]  message body
//! ```
//!
//! All helpers in this module are bounds checked and reject truncated or
//! trailing input. They never allocate based on an untrusted length before
//! checking that the length fits in the containing frame.

use alloc::{string::String, vec::Vec};
use core::fmt;

use crate::error::ProtocolError;

/// Maximum accepted frame length, matching OpenSSH's `AGENT_MAX_LEN`.
pub const DEFAULT_MAX_FRAME_LEN: usize = 256 * 1024;

/// Maximum number of identities returned by [`crate::Agent::list_keys`].
///
/// This matches OpenSSH's `AGENT_MAX_IDENTITIES`.
pub const DEFAULT_MAX_IDENTITIES: usize = 2048;

/// Hard upper bound accepted by [`crate::Agent::set_max_frame_len`].
pub const HARD_MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Longest algorithm or extension name accepted by this crate.
pub const MAX_ALGORITHM_NAME_LEN: usize = 128;

pub(crate) const SSH_AGENT_FAILURE: u8 = 5;
pub(crate) const SSH_AGENT_SUCCESS: u8 = 6;
pub(crate) const SSH_AGENTC_REQUEST_IDENTITIES: u8 = 11;
pub(crate) const SSH_AGENT_IDENTITIES_ANSWER: u8 = 12;
pub(crate) const SSH_AGENTC_SIGN_REQUEST: u8 = 13;
pub(crate) const SSH_AGENT_SIGN_RESPONSE: u8 = 14;
pub(crate) const SSH_AGENTC_REMOVE_IDENTITY: u8 = 18;
pub(crate) const SSH_AGENTC_REMOVE_ALL_IDENTITIES: u8 = 19;
pub(crate) const SSH_AGENTC_LOCK: u8 = 22;
pub(crate) const SSH_AGENTC_UNLOCK: u8 = 23;
pub(crate) const SSH_AGENTC_EXTENSION: u8 = 27;
pub(crate) const SSH_AGENT_EXTENSION_FAILURE: u8 = 28;
pub(crate) const SSH_AGENT_EXTENSION_RESPONSE: u8 = 29;

/// RSA signature flags understood by
/// [`SSH_AGENTC_SIGN_REQUEST`](https://www.rfc-editor.org/rfc/rfc9987).
pub const SSH_AGENT_RSA_SHA2_256: u32 = 0x02;

/// RSA signature flag requesting an `rsa-sha2-512` signature.
pub const SSH_AGENT_RSA_SHA2_512: u32 = 0x04;

/// The message types used by the SSH agent protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageType {
    /// `SSH_AGENT_FAILURE` (5).
    Failure,
    /// `SSH_AGENT_SUCCESS` (6).
    Success,
    /// `SSH_AGENT_IDENTITIES_ANSWER` (12).
    IdentitiesAnswer,
    /// `SSH_AGENT_SIGN_RESPONSE` (14).
    SignResponse,
    /// `SSH_AGENT_EXTENSION_FAILURE` (28).
    ExtensionFailure,
    /// `SSH_AGENT_EXTENSION_RESPONSE` (29).
    ExtensionResponse,
    /// A message type not defined by the protocol.
    Other(u8),
}

impl MessageType {
    /// Maps a wire message type to its enum representation.
    #[inline]
    pub const fn from_byte(byte: u8) -> Self {
        match byte {
            SSH_AGENT_FAILURE => Self::Failure,
            SSH_AGENT_SUCCESS => Self::Success,
            SSH_AGENT_IDENTITIES_ANSWER => Self::IdentitiesAnswer,
            SSH_AGENT_SIGN_RESPONSE => Self::SignResponse,
            SSH_AGENT_EXTENSION_FAILURE => Self::ExtensionFailure,
            SSH_AGENT_EXTENSION_RESPONSE => Self::ExtensionResponse,
            other => Self::Other(other),
        }
    }

    /// Returns the wire representation of this message type.
    #[inline]
    pub const fn as_byte(self) -> u8 {
        match self {
            Self::Failure => SSH_AGENT_FAILURE,
            Self::Success => SSH_AGENT_SUCCESS,
            Self::IdentitiesAnswer => SSH_AGENT_IDENTITIES_ANSWER,
            Self::SignResponse => SSH_AGENT_SIGN_RESPONSE,
            Self::ExtensionFailure => SSH_AGENT_EXTENSION_FAILURE,
            Self::ExtensionResponse => SSH_AGENT_EXTENSION_RESPONSE,
            Self::Other(byte) => byte,
        }
    }
}

impl fmt::Display for MessageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failure => f.write_str("SSH_AGENT_FAILURE"),
            Self::Success => f.write_str("SSH_AGENT_SUCCESS"),
            Self::IdentitiesAnswer => f.write_str("SSH_AGENT_IDENTITIES_ANSWER"),
            Self::SignResponse => f.write_str("SSH_AGENT_SIGN_RESPONSE"),
            Self::ExtensionFailure => f.write_str("SSH_AGENT_EXTENSION_FAILURE"),
            Self::ExtensionResponse => f.write_str("SSH_AGENT_EXTENSION_RESPONSE"),
            Self::Other(byte) => write!(f, "unknown message type {byte}"),
        }
    }
}

/// A complete, validated agent frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    /// The message type.
    pub message_type: MessageType,
    /// The message body, without the type byte.
    pub body: &'a [u8],
}

/// Parses one complete frame from `data`.
///
/// `max_len` is the largest accepted value of the frame's length field,
/// including the type byte.
///
/// # Errors
///
/// Returns [`ProtocolError`] if the header is missing, the length is zero or
/// greater than `max_len`, the body is truncated, or `data` contains trailing
/// bytes.
pub fn parse_frame(data: &[u8], max_len: usize) -> Result<Frame<'_>, ProtocolError> {
    let header = data.get(..4).ok_or(ProtocolError::ShortHeader)?;
    let mut length_bytes = [0u8; 4];
    length_bytes.copy_from_slice(header);
    let length = u32::from_be_bytes(length_bytes) as usize;

    if length == 0 {
        return Err(ProtocolError::ZeroLength);
    }
    if length > max_len {
        return Err(ProtocolError::TooLarge {
            length,
            limit: max_len,
        });
    }

    let end = 4usize.checked_add(length).ok_or(ProtocolError::Overflow)?;
    let frame = data.get(..end).ok_or(ProtocolError::Truncated)?;
    if frame.len() != end {
        return Err(ProtocolError::Truncated);
    }
    if data.len() != end {
        return Err(ProtocolError::TrailingBytes);
    }

    let message_type = MessageType::from_byte(frame[4]);
    Ok(Frame {
        message_type,
        body: &frame[5..],
    })
}

/// A bounds-checked reader over an SSH agent message body.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    /// Creates a reader over `data`.
    #[inline]
    pub const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
        }
    }

    /// Returns the number of unread bytes.
    #[inline]
    pub const fn remaining(&self) -> usize {
        self.data.len() - self.position
    }

    /// Returns `true` when there are no unread bytes.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// Reads one byte.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Truncated`] if no byte remains.
    pub fn read_u8(&mut self) -> Result<u8, ProtocolError> {
        let byte = *self.data.get(self.position).ok_or(ProtocolError::Truncated)?;
        self.position += 1;
        Ok(byte)
    }

    /// Reads a big-endian `u32`.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Truncated`] if fewer than four bytes remain.
    pub fn read_u32(&mut self) -> Result<u32, ProtocolError> {
        let end = self.position.checked_add(4).ok_or(ProtocolError::Overflow)?;
        let bytes = self.data.get(self.position..end).ok_or(ProtocolError::Truncated)?;
        self.position = end;
        let mut value = [0u8; 4];
        value.copy_from_slice(bytes);
        Ok(u32::from_be_bytes(value))
    }

    /// Reads exactly `length` bytes without a length prefix.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::Truncated`] if fewer than `length` bytes
    /// remain.
    pub fn read_bytes(&mut self, length: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self.position.checked_add(length).ok_or(ProtocolError::Overflow)?;
        let value = self.data.get(self.position..end).ok_or(ProtocolError::Truncated)?;
        self.position = end;
        Ok(value)
    }

    /// Reads a length-prefixed SSH `string` and returns a borrowed slice.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::InvalidStringLength`] if the declared length
    /// does not fit in the remaining input.
    pub fn read_string(&mut self) -> Result<&'a [u8], ProtocolError> {
        let length = self.read_u32()? as usize;
        let end = self.position.checked_add(length).ok_or(ProtocolError::Overflow)?;
        let value = self
            .data
            .get(self.position..end)
            .ok_or(ProtocolError::InvalidStringLength)?;
        self.position = end;
        Ok(value)
    }

    /// Reads an SSH `mpint` as its unsigned big-endian magnitude.
    ///
    /// The returned slice retains the wire representation; callers that need
    /// an unsigned integer should strip a single leading zero byte. This
    /// method rejects negative values.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError`] if the field is truncated or negative.
    pub fn read_mpint(&mut self) -> Result<&'a [u8], ProtocolError> {
        let value = self.read_string()?;
        if value.first().is_some_and(|byte| byte & 0x80 != 0) {
            return Err(ProtocolError::InvalidKey);
        }
        Ok(value)
    }

    /// Requires that the whole input has been consumed.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError::TrailingBytes`] if unread bytes remain.
    pub fn finish(&self) -> Result<(), ProtocolError> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(ProtocolError::TrailingBytes)
        }
    }
}

/// Encodes a length-prefixed SSH `string`.
///
/// # Errors
///
/// Returns [`ProtocolError::Overflow`] if `data.len()` does not fit in a
/// `u32`.
pub fn encode_string(out: &mut Vec<u8>, data: &[u8]) -> Result<(), ProtocolError> {
    let length = u32::try_from(data.len()).map_err(|_| ProtocolError::Overflow)?;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// Formats an algorithm name for errors and diagnostics.
pub(crate) fn algorithm_string(data: &[u8]) -> Result<String, ProtocolError> {
    if data.len() > MAX_ALGORITHM_NAME_LEN {
        return Err(ProtocolError::AlgorithmTooLong);
    }
    if data.is_empty() || !data.is_ascii() {
        return Err(ProtocolError::InvalidAlgorithm);
    }
    let text = core::str::from_utf8(data).map_err(|_| ProtocolError::InvalidAlgorithm)?;
    if !text.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(ProtocolError::InvalidAlgorithm);
    }
    Ok(String::from(text))
}

/// Validates an extension name supplied by the caller.
pub(crate) fn validate_extension_name(name: &str) -> Result<(), ProtocolError> {
    if name.is_empty() || name.len() > MAX_ALGORITHM_NAME_LEN || !name.is_ascii() {
        return Err(ProtocolError::InvalidAlgorithm);
    }
    if !name.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(ProtocolError::InvalidAlgorithm);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_success_frame() {
        let frame = parse_frame(&[0, 0, 0, 1, SSH_AGENT_SUCCESS], 256).unwrap();
        assert_eq!(frame.message_type, MessageType::Success);
        assert!(frame.body.is_empty());
    }

    #[test]
    fn rejects_zero_length() {
        assert_eq!(parse_frame(&[0, 0, 0, 0], 256), Err(ProtocolError::ZeroLength));
    }

    #[test]
    fn rejects_short_header() {
        assert_eq!(parse_frame(&[0, 0, 0], 256), Err(ProtocolError::ShortHeader));
    }

    #[test]
    fn rejects_truncated_body() {
        assert_eq!(parse_frame(&[0, 0, 0, 5, 6], 256), Err(ProtocolError::Truncated));
    }

    #[test]
    fn rejects_trailing_bytes() {
        assert_eq!(parse_frame(&[0, 0, 0, 1, 6, 0], 256), Err(ProtocolError::TrailingBytes));
    }

    #[test]
    fn rejects_oversized_frame_before_reading_body() {
        assert_eq!(
            parse_frame(&[0, 1, 0, 0], 256),
            Err(ProtocolError::TooLarge {
                length: 65536,
                limit: 256
            })
        );
    }

    #[test]
    fn rejects_u32_max_length() {
        assert_eq!(
            parse_frame(&[0xff, 0xff, 0xff, 0xff], 256),
            Err(ProtocolError::TooLarge {
                length: u32::MAX as usize,
                limit: 256
            })
        );
    }

    #[test]
    fn reader_checks_string_lengths() {
        let mut reader = Reader::new(&[0, 0, 0, 5, 1, 2]);
        assert_eq!(reader.read_string(), Err(ProtocolError::InvalidStringLength));
    }

    #[test]
    fn reader_rejects_negative_mpint() {
        let mut reader = Reader::new(&[0, 0, 0, 1, 0x80]);
        assert_eq!(reader.read_mpint(), Err(ProtocolError::InvalidKey));
    }

    #[test]
    fn encode_string_roundtrips() {
        let mut out = Vec::new();
        encode_string(&mut out, b"ssh-ed25519").unwrap();
        let mut reader = Reader::new(&out);
        assert_eq!(reader.read_string().unwrap(), b"ssh-ed25519");
        reader.finish().unwrap();
    }
}
