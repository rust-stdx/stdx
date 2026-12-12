//! QUIC connection IDs (RFC 9000 §5.1).

use core::fmt;

/// Maximum connection ID length in bytes.
pub const MAX_CID_LEN: usize = 20;
/// Default connection ID length used by this crate.
pub const DEFAULT_CID_LEN: usize = 8;

/// A QUIC connection ID.
///
/// The inline representation avoids a heap allocation for the most common
/// case; connection IDs are never longer than 20 bytes.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionId {
    bytes: heapless::Vec<u8, MAX_CID_LEN>,
}

impl ConnectionId {
    /// Creates a connection ID from a slice.
    ///
    /// Returns `None` if the slice is longer than 20 bytes.
    pub fn new(bytes: &[u8]) -> Option<Self> {
        let bytes = heapless::Vec::from_slice(bytes).ok()?;
        Some(Self {
            bytes,
        })
    }

    /// Creates a connection ID, truncating at 20 bytes.
    pub fn from_slice_truncated(bytes: &[u8]) -> Self {
        let len = bytes.len().min(MAX_CID_LEN);
        Self::new(&bytes[..len]).expect("truncated to the maximum length")
    }

    /// Creates a connection ID from owned bytes.
    pub fn from_vec(bytes: heapless::Vec<u8, MAX_CID_LEN>) -> Self {
        Self {
            bytes,
        }
    }

    /// Returns the bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the length.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// Returns `true` if the ID is empty.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Decodes a long-header connection ID: one length byte followed by that
    /// many bytes. Returns the ID and the number of bytes consumed.
    pub fn decode_long(input: &[u8]) -> Option<(Self, usize)> {
        let (&len, rest) = input.split_first()?;
        let len = len as usize;
        if len > MAX_CID_LEN || rest.len() < len {
            return None;
        }
        let id = Self::new(&rest[..len])?;
        Some((id, 1 + len))
    }

    /// Encodes a long-header connection ID.
    pub fn encode_long(&self, out: &mut impl Extend<u8>) {
        out.extend(core::iter::once(self.bytes.len() as u8));
        out.extend(self.bytes.iter().copied());
    }
}

impl fmt::Debug for ConnectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConnectionId(")?;
        for byte in &self.bytes {
            write!(f, "{byte:02x}")?;
        }
        f.write_str(")")
    }
}

impl fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.bytes {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// A locally issued connection ID and its stateless-reset token.
#[derive(Clone, PartialEq, Eq)]
pub struct IssuedConnectionId {
    /// The sequence number.
    pub sequence: u64,
    /// The connection ID.
    pub id: ConnectionId,
    /// The 16-byte stateless reset token.
    pub reset_token: [u8; 16],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_encoding_round_trip() {
        let id = ConnectionId::new(&[1, 2, 3, 4, 5]).unwrap();
        let mut out = alloc::vec::Vec::new();
        id.encode_long(&mut out);
        assert_eq!(out, [5, 1, 2, 3, 4, 5]);
        let (decoded, consumed) = ConnectionId::decode_long(&out).unwrap();
        assert_eq!(decoded, id);
        assert_eq!(consumed, out.len());
    }

    #[test]
    fn rejects_oversized_ids() {
        assert!(ConnectionId::new(&[0; 21]).is_none());
        assert!(ConnectionId::decode_long(&[21, 0, 0, 0, 0]).is_none());
        assert!(ConnectionId::decode_long(&[5, 1, 2]).is_none());
    }

    #[test]
    fn empty_id_is_legal() {
        let id = ConnectionId::new(&[]).unwrap();
        assert!(id.is_empty());
        let mut out = alloc::vec::Vec::new();
        id.encode_long(&mut out);
        assert_eq!(out, [0]);
    }
}
