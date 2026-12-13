//! QUIC variable-length integers (RFC 9000 §16).

use core::fmt;

use crate::protocol::error::VarIntBoundsExceeded;

/// The largest value representable by a QUIC variable-length integer.
pub const MAX: u64 = (1 << 62) - 1;

/// A QUIC variable-length integer.
///
/// The type maintains the invariant that the value is at most `2^62 - 1`.
/// Non-minimal wire encodings are accepted when decoding, as required by the
/// RFC; encoding always uses the shortest form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct VarInt(u64);

impl VarInt {
    /// The maximum value.
    pub const MAX: Self = Self(MAX);
    /// The minimum value.
    pub const ZERO: Self = Self(0);

    /// Creates a value, returning an error if it exceeds `2^62 - 1`.
    pub const fn new(value: u64) -> Result<Self, VarIntBoundsExceeded> {
        if value > MAX {
            Err(VarIntBoundsExceeded)
        } else {
            Ok(Self(value))
        }
    }

    /// Creates a value, panicking if it exceeds `2^62 - 1`.
    ///
    /// Prefer [`VarInt::new`] or [`VarInt::from_u64`] for values that may come
    /// from an untrusted source.
    pub const fn from_u64_unchecked(value: u64) -> Self {
        assert!(value <= MAX);
        Self(value)
    }

    /// Creates a value from a `u64`, saturating at the maximum.
    pub const fn from_u64_saturating(value: u64) -> Self {
        if value > MAX { Self(MAX) } else { Self(value) }
    }

    /// Alias for [`VarInt::from_u64_saturating`].
    pub const fn from_u64(value: u64) -> Self {
        Self::from_u64_saturating(value)
    }

    /// Creates a value from a `u32`.
    pub const fn from_u32(value: u32) -> Self {
        Self(value as u64)
    }

    /// Returns the contained value.
    pub const fn into_inner(self) -> u64 {
        self.0
    }

    /// Returns the encoded size in bytes (1, 2, 4, or 8).
    pub const fn size(self) -> usize {
        Self::size_of(self.0)
    }

    /// Returns the encoded size of a raw value.
    pub const fn size_of(value: u64) -> usize {
        if value < (1 << 6) {
            1
        } else if value < (1 << 14) {
            2
        } else if value < (1 << 30) {
            4
        } else {
            8
        }
    }

    /// Encodes the value into `out`.
    pub fn encode(self, out: &mut impl Extend<u8>) {
        let mut buf = [0u8; 8];
        let len = self.encode_into(&mut buf);
        out.extend(buf[..len].iter().copied());
    }

    /// Encodes the value into a fixed buffer, returning the number of bytes
    /// written.
    pub fn encode_into(self, out: &mut [u8; 8]) -> usize {
        let value = self.0;
        if value < (1 << 6) {
            out[0] = value as u8;
            1
        } else if value < (1 << 14) {
            let v = (value as u16) | 0x4000;
            out[..2].copy_from_slice(&v.to_be_bytes());
            2
        } else if value < (1 << 30) {
            let v = (value as u32) | 0x8000_0000;
            out[..4].copy_from_slice(&v.to_be_bytes());
            4
        } else {
            let v = value | 0xc000_0000_0000_0000;
            out[..8].copy_from_slice(&v.to_be_bytes());
            8
        }
    }

    /// Decodes a value from `input`, returning the value and the number of
    /// bytes consumed.
    pub fn decode(input: &[u8]) -> Result<(Self, usize), DecodeError> {
        let Some(&first) = input.first() else {
            return Err(DecodeError::UnexpectedEnd);
        };
        let len = 1usize << (first >> 6);
        if input.len() < len {
            return Err(DecodeError::UnexpectedEnd);
        }
        let value = match len {
            1 => (first & 0x3f) as u64,
            2 => u16::from_be_bytes([input[0], input[1]]) as u64 & 0x3fff,
            4 => u32::from_be_bytes([input[0], input[1], input[2], input[3]]) as u64 & 0x3fff_ffff,
            8 => {
                u64::from_be_bytes([
                    input[0], input[1], input[2], input[3], input[4], input[5], input[6], input[7],
                ]) & MAX
            }
            _ => unreachable!(),
        };
        Ok((Self(value), len))
    }

    /// Decodes a value from a cursor, advancing it.
    pub fn decode_from(input: &mut &[u8]) -> Result<Self, DecodeError> {
        let (value, len) = Self::decode(input)?;
        *input = &input[len..];
        Ok(value)
    }
}

impl fmt::Display for VarInt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<VarInt> for u64 {
    fn from(value: VarInt) -> Self {
        value.0
    }
}

impl TryFrom<u64> for VarInt {
    type Error = VarIntBoundsExceeded;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<u8> for VarInt {
    fn from(value: u8) -> Self {
        Self(value as u64)
    }
}

impl From<u16> for VarInt {
    fn from(value: u16) -> Self {
        Self(value as u64)
    }
}

impl From<u32> for VarInt {
    fn from(value: u32) -> Self {
        Self(value as u64)
    }
}

impl From<usize> for VarInt {
    fn from(value: usize) -> Self {
        Self::from_u64_saturating(value as u64)
    }
}

/// A varint decoding error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The input ended in the middle of a varint.
    UnexpectedEnd,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unexpected end of variable-length integer")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for DecodeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_boundaries() {
        for value in [0u64, 1, 63, 64, 16_383, 16_384, 1_073_741_823, 1_073_741_824, MAX] {
            let varint = VarInt::new(value).unwrap();
            let mut out = [0u8; 8];
            let len = varint.encode_into(&mut out);
            let (decoded, consumed) = VarInt::decode(&out[..len]).unwrap();
            assert_eq!(decoded.into_inner(), value);
            assert_eq!(consumed, len);
            assert_eq!(len, VarInt::size_of(value));
        }
    }

    #[test]
    fn non_minimal_encodings_are_accepted() {
        // 0 encoded as a 2-byte varint.
        assert_eq!(VarInt::decode(&[0x40, 0x00]).unwrap().0.into_inner(), 0);
        // 0 encoded as an 8-byte varint.
        assert_eq!(VarInt::decode(&[0xc0, 0, 0, 0, 0, 0, 0, 0]).unwrap().0.into_inner(), 0);
    }

    #[test]
    fn truncated_input_is_rejected() {
        assert_eq!(VarInt::decode(&[]), Err(DecodeError::UnexpectedEnd));
        assert_eq!(VarInt::decode(&[0x40]), Err(DecodeError::UnexpectedEnd));
        assert_eq!(VarInt::decode(&[0x80, 0, 0]), Err(DecodeError::UnexpectedEnd));
        assert_eq!(VarInt::decode(&[0xc0, 0, 0, 0, 0, 0, 0]), Err(DecodeError::UnexpectedEnd));
    }

    #[test]
    fn too_large_is_rejected() {
        assert!(VarInt::new(MAX + 1).is_err());
        assert!(VarInt::new(u64::MAX).is_err());
    }
}
