//! HTTP header names.

use std::{
    fmt,
    hash::{Hash, Hasher},
    str::FromStr,
};

use bytes::Bytes;

/// An HTTP header field name.
///
/// Names are normalized to ASCII lowercase and stored in a reference-counted
/// [`Bytes`] buffer. Standard names use a static buffer.
#[derive(Clone, PartialEq, Eq)]
pub struct HeaderName {
    inner: Bytes,
}

impl Hash for HeaderName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Must match `str`'s hash so `Borrow<str>` lookups are valid.
        self.as_str().hash(state);
    }
}

/// Returned when a byte sequence is not a valid HTTP header name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidHeaderName {
    _priv: (),
}

impl InvalidHeaderName {
    const fn new() -> Self {
        InvalidHeaderName {
            _priv: (),
        }
    }
}

impl HeaderName {
    /// Converts a static string to a header name without allocating.
    ///
    /// The string must contain only lowercase token characters. Invalid or
    /// uppercase input panics.
    pub const fn from_static(src: &'static str) -> HeaderName {
        if !is_valid_lowercase_name(src.as_bytes()) {
            panic!("HeaderName::from_static with invalid bytes");
        }
        HeaderName {
            inner: Bytes::from_static(src.as_bytes()),
        }
    }

    /// Parses a header name, lowercasing ASCII uppercase letters.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidHeaderName`] when the input is empty, longer than 1024
    /// bytes, or contains a byte that is not an RFC 9110 token character.
    pub fn from_bytes(src: &[u8]) -> Result<HeaderName, InvalidHeaderName> {
        if src.is_empty() || src.len() > 1024 || !src.iter().all(|byte| is_token_byte(*byte)) {
            return Err(InvalidHeaderName::new());
        }
        if !src.iter().any(|byte| byte.is_ascii_uppercase()) {
            if let Some(name) = standard_lowercase_name(src) {
                return Ok(HeaderName {
                    inner: Bytes::from_static(name.as_bytes()),
                });
            }
            return Ok(HeaderName {
                inner: Bytes::copy_from_slice(src),
            });
        }
        let mut out = Vec::with_capacity(src.len());
        for byte in src {
            out.push(byte.to_ascii_lowercase());
        }
        if let Some(name) = standard_lowercase_name(&out) {
            return Ok(HeaderName {
                inner: Bytes::from_static(name.as_bytes()),
            });
        }
        Ok(HeaderName {
            inner: Bytes::from(out),
        })
    }

    /// Parses a header name from an owned buffer, sharing it when possible.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidHeaderName`] under the same conditions as
    /// [`from_bytes`](Self::from_bytes). Uppercase input is copied and
    /// lowercased; already-lowercase input is stored without a copy.
    pub fn from_maybe_shared(src: Bytes) -> Result<HeaderName, InvalidHeaderName> {
        if src.is_empty() || src.len() > 1024 || !src.iter().all(|byte| is_token_byte(*byte)) {
            return Err(InvalidHeaderName::new());
        }
        if src.iter().any(|byte| byte.is_ascii_uppercase()) {
            return HeaderName::from_bytes(&src);
        }
        if let Some(name) = standard_lowercase_name(&src) {
            return Ok(HeaderName {
                inner: Bytes::from_static(name.as_bytes()),
            });
        }
        Ok(HeaderName {
            inner: src,
        })
    }

    /// Returns the lowercased name.
    pub fn as_str(&self) -> &str {
        // `from_bytes` validates token bytes and only stores ASCII.
        std::str::from_utf8(&self.inner).expect("header name is ASCII")
    }

    /// Returns the name as bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.inner
    }
}

impl fmt::Debug for HeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for HeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for HeaderName {
    type Err = InvalidHeaderName;

    fn from_str(src: &str) -> Result<Self, Self::Err> {
        HeaderName::from_bytes(src.as_bytes())
    }
}

impl TryFrom<&str> for HeaderName {
    type Error = InvalidHeaderName;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        HeaderName::from_bytes(value.as_bytes())
    }
}

impl TryFrom<String> for HeaderName {
    type Error = InvalidHeaderName;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        HeaderName::from_bytes(value.as_bytes())
    }
}

impl TryFrom<&String> for HeaderName {
    type Error = InvalidHeaderName;

    fn try_from(value: &String) -> Result<Self, Self::Error> {
        HeaderName::from_bytes(value.as_bytes())
    }
}

/// A header name usable for infallible map operations.
///
/// `&str` and `String` inputs are parsed immediately; invalid names panic, as
/// with [`HeaderMap::insert`](super::HeaderMap::insert).
pub trait IntoHeaderName {
    /// Converts the value into a header name.
    fn into_header_name(self) -> HeaderName;
}

impl IntoHeaderName for HeaderName {
    fn into_header_name(self) -> HeaderName {
        self
    }
}

impl IntoHeaderName for &HeaderName {
    fn into_header_name(self) -> HeaderName {
        self.clone()
    }
}

impl IntoHeaderName for &str {
    fn into_header_name(self) -> HeaderName {
        HeaderName::from_bytes(self.as_bytes()).expect("invalid header name")
    }
}

impl IntoHeaderName for String {
    fn into_header_name(self) -> HeaderName {
        HeaderName::from_bytes(self.as_bytes()).expect("invalid header name")
    }
}

impl IntoHeaderName for &String {
    fn into_header_name(self) -> HeaderName {
        HeaderName::from_bytes(self.as_bytes()).expect("invalid header name")
    }
}

/// A borrowed header name used for map lookups.
pub trait AsHeaderName {
    /// Returns the name as a string.
    fn as_header_name(&self) -> &str;
}

impl AsHeaderName for HeaderName {
    fn as_header_name(&self) -> &str {
        self.as_str()
    }
}

impl AsHeaderName for &HeaderName {
    fn as_header_name(&self) -> &str {
        self.as_str()
    }
}

impl AsHeaderName for &str {
    fn as_header_name(&self) -> &str {
        self
    }
}

impl AsHeaderName for String {
    fn as_header_name(&self) -> &str {
        self
    }
}

impl AsHeaderName for &String {
    fn as_header_name(&self) -> &str {
        self
    }
}

impl fmt::Display for InvalidHeaderName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid HTTP header name")
    }
}

impl std::error::Error for InvalidHeaderName {}

const TOKEN: [bool; 256] = {
    let mut table = [false; 256];
    let mut byte = 0;
    while byte < 256 {
        let value = byte as u8;
        table[byte] = (value >= b'0' && value <= b'9')
            || (value >= b'a' && value <= b'z')
            || (value >= b'A' && value <= b'Z')
            || matches!(
                value,
                b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        byte += 1;
    }
    table
};

fn is_token_byte(byte: u8) -> bool {
    TOKEN[byte as usize]
}

const fn is_valid_lowercase_name(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if !TOKEN[byte as usize] || (byte >= b'A' && byte <= b'Z') {
            return false;
        }
        index += 1;
    }
    true
}

fn standard_lowercase_name(bytes: &[u8]) -> Option<&'static str> {
    Some(match bytes {
        b"accept" => "accept",
        b"accept-encoding" => "accept-encoding",
        b"accept-language" => "accept-language",
        b"authorization" => "authorization",
        b"cache-control" => "cache-control",
        b"connection" => "connection",
        b"content-encoding" => "content-encoding",
        b"content-length" => "content-length",
        b"content-type" => "content-type",
        b"cookie" => "cookie",
        b"date" => "date",
        b"etag" => "etag",
        b"expect" => "expect",
        b"host" => "host",
        b"if-match" => "if-match",
        b"if-modified-since" => "if-modified-since",
        b"if-none-match" => "if-none-match",
        b"if-range" => "if-range",
        b"if-unmodified-since" => "if-unmodified-since",
        b"location" => "location",
        b"origin" => "origin",
        b"proxy-authorization" => "proxy-authorization",
        b"range" => "range",
        b"referer" => "referer",
        b"sec-websocket-accept" => "sec-websocket-accept",
        b"sec-websocket-extensions" => "sec-websocket-extensions",
        b"sec-websocket-key" => "sec-websocket-key",
        b"sec-websocket-protocol" => "sec-websocket-protocol",
        b"sec-websocket-version" => "sec-websocket-version",
        b"server" => "server",
        b"set-cookie" => "set-cookie",
        b"te" => "te",
        b"trailer" => "trailer",
        b"transfer-encoding" => "transfer-encoding",
        b"upgrade" => "upgrade",
        b"user-agent" => "user-agent",
        b"vary" => "vary",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_lowercased() {
        assert_eq!(HeaderName::from_bytes(b"HOST").unwrap().as_str(), "host");
        assert_eq!(HeaderName::from_bytes(b"X-Custom").unwrap().as_str(), "x-custom");
    }

    #[test]
    fn standard_names_are_shared() {
        let name = HeaderName::from_bytes(b"Content-Length").unwrap();
        assert_eq!(name, crate::http_types::header::CONTENT_LENGTH);
    }

    #[test]
    fn invalid_names_are_rejected() {
        for name in [
            b"".as_slice(),
            b"bad name".as_slice(),
            b"bad:name".as_slice(),
            b"bad\r\n".as_slice(),
            b"bad\xff".as_slice(),
        ] {
            assert!(HeaderName::from_bytes(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn owned_names_share_lowercase_input() {
        let bytes = Bytes::from_static(b"x-owned-name");
        let expected = bytes.as_ptr();
        let name = HeaderName::from_maybe_shared(bytes).unwrap();
        assert_eq!(name.as_str(), "x-owned-name");
        assert_eq!(name.as_bytes().as_ptr(), expected);
    }

    #[test]
    fn owned_names_lowercase_uppercase_input() {
        assert_eq!(
            HeaderName::from_maybe_shared(Bytes::from_static(b"X-Owned"))
                .unwrap()
                .as_str(),
            "x-owned"
        );
        assert_eq!(
            HeaderName::from_maybe_shared(Bytes::from_static(b"Content-Length")).unwrap(),
            crate::http_types::header::CONTENT_LENGTH
        );
    }

    #[test]
    fn owned_names_are_validated() {
        for name in [
            b"".as_slice(),
            b"bad name".as_slice(),
            b"bad:name".as_slice(),
            b"bad\r\n".as_slice(),
            b"bad\xff".as_slice(),
        ] {
            assert!(HeaderName::from_maybe_shared(Bytes::copy_from_slice(name)).is_err(), "{name:?}");
        }
    }

    #[test]
    fn static_names_are_validated() {
        assert_eq!(HeaderName::from_static("host"), crate::http_types::header::HOST);
    }

    #[test]
    #[should_panic]
    fn static_names_reject_uppercase() {
        let _ = HeaderName::from_static("Host");
    }
}
