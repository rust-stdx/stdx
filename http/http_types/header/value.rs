//! HTTP header values.

use std::{fmt, str::FromStr};

use bytes::Bytes;

/// An HTTP header field value.
///
/// Values are stored as a reference-counted [`Bytes`] buffer. Constructors that
/// accept a `Bytes` or `String` can take ownership without copying.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct HeaderValue {
    inner: Bytes,
}

/// Returned when bytes are not a valid HTTP header value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidHeaderValue {
    _priv: (),
}

impl InvalidHeaderValue {
    const fn new() -> Self {
        InvalidHeaderValue {
            _priv: (),
        }
    }
}

impl HeaderValue {
    /// Converts a static string to a header value without allocating.
    ///
    /// Only visible ASCII characters (`32..=126`) and horizontal tab are
    /// permitted. Invalid input panics.
    pub const fn from_static(src: &'static str) -> HeaderValue {
        let bytes = src.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if !is_valid_ascii(bytes[index]) {
                panic!("HeaderValue::from_static with invalid bytes");
            }
            index += 1;
        }
        HeaderValue {
            inner: Bytes::from_static(bytes),
        }
    }

    /// Parses a header value from a string.
    ///
    /// Only visible ASCII characters (`32..=126`) and horizontal tab are
    /// permitted. Use [`from_bytes`](Self::from_bytes) for values that contain
    /// opaque bytes.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(src: &str) -> Result<HeaderValue, InvalidHeaderValue> {
        if !is_valid_ascii_slice(src.as_bytes()) {
            return Err(InvalidHeaderValue::new());
        }
        Ok(HeaderValue {
            inner: Bytes::copy_from_slice(src.as_bytes()),
        })
    }

    /// Parses a header value from bytes.
    ///
    /// Bytes in `32..=255` except `127` (DEL), plus horizontal tab, are
    /// permitted. Use [`to_str`](Self::to_str) to check whether the value is
    /// visible ASCII.
    pub fn from_bytes(src: &[u8]) -> Result<HeaderValue, InvalidHeaderValue> {
        if !is_valid_ascii_or_opaque_slice(src) {
            return Err(InvalidHeaderValue::new());
        }
        Ok(HeaderValue {
            inner: Bytes::copy_from_slice(src),
        })
    }

    /// Parses a header value from a buffer, taking ownership when possible.
    ///
    /// Validation is identical to [`from_bytes`](Self::from_bytes).
    pub fn from_maybe_shared<T>(src: T) -> Result<HeaderValue, InvalidHeaderValue>
    where
        T: AsRef<[u8]> + Into<Bytes>,
    {
        if !is_valid_ascii_or_opaque_slice(src.as_ref()) {
            return Err(InvalidHeaderValue::new());
        }
        Ok(HeaderValue {
            inner: src.into(),
        })
    }

    /// Returns the value as bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.inner
    }

    /// Returns the value as a string when it contains only visible ASCII.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidHeaderValue`] when the value contains opaque bytes or
    /// characters that cannot be represented in a string.
    pub fn to_str(&self) -> Result<&str, InvalidHeaderValue> {
        if !is_valid_ascii_slice(&self.inner) {
            return Err(InvalidHeaderValue::new());
        }
        Ok(std::str::from_utf8(&self.inner).expect("validated as visible ASCII"))
    }

    /// Returns the value length in bytes.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` when the value is empty.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

impl fmt::Debug for HeaderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"")?;
        let mut start = 0;
        for (index, byte) in self.inner.iter().enumerate() {
            if !is_valid_ascii(*byte) || *byte == b'"' || *byte == b'\\' {
                if start != index {
                    f.write_str(std::str::from_utf8(&self.inner[start..index]).expect("validated ASCII"))?;
                }
                match *byte {
                    b'"' => f.write_str("\\\"")?,
                    b'\\' => f.write_str("\\\\")?,
                    other => write!(f, "\\x{other:x}")?,
                }
                start = index + 1;
            }
        }
        if start != self.inner.len() {
            f.write_str(std::str::from_utf8(&self.inner[start..]).expect("validated ASCII"))?;
        }
        f.write_str("\"")
    }
}

impl FromStr for HeaderValue {
    type Err = InvalidHeaderValue;

    fn from_str(src: &str) -> Result<Self, Self::Err> {
        HeaderValue::from_str(src)
    }
}

impl TryFrom<&str> for HeaderValue {
    type Error = InvalidHeaderValue;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        HeaderValue::from_str(value)
    }
}

impl TryFrom<String> for HeaderValue {
    type Error = InvalidHeaderValue;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if !is_valid_ascii_slice(value.as_bytes()) {
            return Err(InvalidHeaderValue::new());
        }
        Ok(HeaderValue {
            inner: Bytes::from(value),
        })
    }
}

impl TryFrom<&String> for HeaderValue {
    type Error = InvalidHeaderValue;

    fn try_from(value: &String) -> Result<Self, Self::Error> {
        HeaderValue::from_str(value.as_str())
    }
}

impl TryFrom<&[u8]> for HeaderValue {
    type Error = InvalidHeaderValue;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        HeaderValue::from_bytes(value)
    }
}

impl PartialEq<str> for HeaderValue {
    fn eq(&self, other: &str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<&str> for HeaderValue {
    fn eq(&self, other: &&str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<String> for HeaderValue {
    fn eq(&self, other: &String) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl PartialEq<[u8]> for HeaderValue {
    fn eq(&self, other: &[u8]) -> bool {
        self.as_bytes() == other
    }
}

impl fmt::Display for InvalidHeaderValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid HTTP header value")
    }
}

impl std::error::Error for InvalidHeaderValue {}

const fn is_valid_ascii(byte: u8) -> bool {
    byte >= 32 && byte < 127 || byte == b'\t'
}

const fn is_valid_ascii_or_opaque(byte: u8) -> bool {
    byte >= 32 && byte != 127 || byte == b'\t'
}

// Accumulate the result instead of returning early so the loop can vectorize.
fn is_valid_ascii_slice(bytes: &[u8]) -> bool {
    let mut bad = false;
    for &byte in bytes {
        bad |= !is_valid_ascii(byte);
    }
    !bad
}

fn is_valid_ascii_or_opaque_slice(bytes: &[u8]) -> bool {
    let mut bad = false;
    for &byte in bytes {
        bad |= !is_valid_ascii_or_opaque(byte);
    }
    !bad
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_and_string_constructors_accept_visible_ascii_and_tab() {
        assert_eq!(HeaderValue::from_static("hello\tworld").as_bytes(), b"hello\tworld");
        assert!(HeaderValue::from_str("hello\tworld").is_ok());
        assert!(HeaderValue::from_str("hello\nworld").is_err());
        assert!(HeaderValue::from_str("héllo").is_err());
    }

    #[test]
    fn byte_constructors_accept_opaque_bytes_but_not_del() {
        assert!(HeaderValue::from_bytes(&[0x80, 0xff]).is_ok());
        assert!(HeaderValue::from_bytes(&[127]).is_err());
        assert!(HeaderValue::from_bytes(&[0]).is_err());
    }

    #[test]
    fn to_str_rejects_opaque_bytes() {
        let value = HeaderValue::from_bytes(&[0x80]).unwrap();
        assert!(value.to_str().is_err());
        assert_eq!(HeaderValue::from_static("ok").to_str().unwrap(), "ok");
    }

    #[test]
    fn maybe_shared_takes_ownership() {
        let bytes = Bytes::from_static(b"value");
        let value = HeaderValue::from_maybe_shared(bytes.clone()).unwrap();
        assert_eq!(value.as_bytes(), b"value");
        assert_eq!(bytes.as_ptr(), value.as_bytes().as_ptr());
    }

    #[test]
    fn equality_with_strings_uses_raw_bytes() {
        assert_eq!(HeaderValue::from_static("value"), "value");
        assert_eq!(HeaderValue::from_static("value"), String::from("value"));
    }
}
