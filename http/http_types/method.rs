//! HTTP request methods.

use std::{fmt, str::FromStr};

use bytes::Bytes;

/// An HTTP request method.
///
/// Standard methods are represented by the constants on this type. Any other
/// valid RFC 9110 token is preserved exactly as supplied, including its case.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Method {
    inner: Repr,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Repr {
    Static(&'static str),
    Extension(Bytes),
}

/// Returned when a byte sequence is not a valid HTTP method token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidMethod {
    _priv: (),
}

impl InvalidMethod {
    const fn new() -> Self {
        InvalidMethod {
            _priv: (),
        }
    }
}

impl Method {
    /// `GET`.
    pub const GET: Method = Method {
        inner: Repr::Static("GET"),
    };
    /// `HEAD`.
    pub const HEAD: Method = Method {
        inner: Repr::Static("HEAD"),
    };
    /// `POST`.
    pub const POST: Method = Method {
        inner: Repr::Static("POST"),
    };
    /// `PUT`.
    pub const PUT: Method = Method {
        inner: Repr::Static("PUT"),
    };
    /// `DELETE`.
    pub const DELETE: Method = Method {
        inner: Repr::Static("DELETE"),
    };
    /// `CONNECT`.
    pub const CONNECT: Method = Method {
        inner: Repr::Static("CONNECT"),
    };
    /// `OPTIONS`.
    pub const OPTIONS: Method = Method {
        inner: Repr::Static("OPTIONS"),
    };
    /// `TRACE`.
    pub const TRACE: Method = Method {
        inner: Repr::Static("TRACE"),
    };
    /// `PATCH`.
    pub const PATCH: Method = Method {
        inner: Repr::Static("PATCH"),
    };
    /// `QUERY` (RFC 10008).
    pub const QUERY: Method = Method {
        inner: Repr::Static("QUERY"),
    };

    /// Parses a method token.
    ///
    /// Returns [`InvalidMethod`] when `src` is empty or contains a byte that is
    /// not an RFC 9110 token character.
    pub fn from_bytes(src: &[u8]) -> Result<Method, InvalidMethod> {
        if src.is_empty() || !src.iter().all(|byte| is_token_byte(*byte)) {
            return Err(InvalidMethod::new());
        }
        Ok(match src {
            b"GET" => Method::GET,
            b"HEAD" => Method::HEAD,
            b"POST" => Method::POST,
            b"PUT" => Method::PUT,
            b"DELETE" => Method::DELETE,
            b"CONNECT" => Method::CONNECT,
            b"OPTIONS" => Method::OPTIONS,
            b"TRACE" => Method::TRACE,
            b"PATCH" => Method::PATCH,
            b"QUERY" => Method::QUERY,
            _ => Method {
                inner: Repr::Extension(Bytes::copy_from_slice(src)),
            },
        })
    }

    /// Returns the method as a string.
    pub fn as_str(&self) -> &str {
        match &self.inner {
            Repr::Static(value) => value,
            // `from_bytes` only accepts ASCII token bytes.
            Repr::Extension(value) => std::str::from_utf8(value).expect("method is ASCII"),
        }
    }

    /// Returns the method as bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.as_str().as_bytes()
    }

    /// Returns `true` when the method is defined as safe by HTTP semantics.
    ///
    /// This includes `QUERY`, which is safe and idempotent (RFC 10008).
    pub fn is_safe(&self) -> bool {
        matches!(self.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE" | "QUERY")
    }

    /// Returns `true` when the method is defined as idempotent by HTTP
    /// semantics.
    ///
    /// This includes `QUERY`, which can be retried automatically (RFC 10008).
    pub fn is_idempotent(&self) -> bool {
        matches!(self.as_str(), "GET" | "HEAD" | "PUT" | "DELETE" | "OPTIONS" | "TRACE" | "QUERY")
    }
}

impl Default for Method {
    fn default() -> Self {
        Method::GET
    }
}

impl AsRef<str> for Method {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<str> for Method {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Method {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for Method {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<Method> for &Method {
    fn eq(&self, other: &Method) -> bool {
        *self == other
    }
}

impl PartialEq<&Method> for Method {
    fn eq(&self, other: &&Method) -> bool {
        self == *other
    }
}

impl FromStr for Method {
    type Err = InvalidMethod;

    fn from_str(src: &str) -> Result<Self, Self::Err> {
        Method::from_bytes(src.as_bytes())
    }
}

impl TryFrom<&str> for Method {
    type Error = InvalidMethod;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Method::from_bytes(value.as_bytes())
    }
}

impl TryFrom<String> for Method {
    type Error = InvalidMethod;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Method::from_bytes(value.as_bytes())
    }
}

impl fmt::Display for InvalidMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid HTTP method")
    }
}

impl std::error::Error for InvalidMethod {}

pub(crate) fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_methods_are_recognized() {
        for (bytes, method) in [
            (b"GET".as_slice(), Method::GET),
            (b"HEAD".as_slice(), Method::HEAD),
            (b"POST".as_slice(), Method::POST),
            (b"PUT".as_slice(), Method::PUT),
            (b"DELETE".as_slice(), Method::DELETE),
            (b"CONNECT".as_slice(), Method::CONNECT),
            (b"OPTIONS".as_slice(), Method::OPTIONS),
            (b"TRACE".as_slice(), Method::TRACE),
            (b"PATCH".as_slice(), Method::PATCH),
            (b"QUERY".as_slice(), Method::QUERY),
        ] {
            assert_eq!(Method::from_bytes(bytes).unwrap(), method);
            assert_eq!(method.as_bytes(), bytes);
        }
    }

    #[test]
    fn extension_methods_preserve_case() {
        let method = Method::from_bytes(b"x-custom").unwrap();
        assert_eq!(method.as_str(), "x-custom");
        assert_ne!(method, Method::GET);
        assert_eq!(method, "x-custom");
    }

    #[test]
    fn empty_and_invalid_methods_are_rejected() {
        for bytes in [
            b"".as_slice(),
            b"GE T".as_slice(),
            b"GET\r".as_slice(),
            b"G\xffT".as_slice(),
            b"GET\t".as_slice(),
        ] {
            assert!(Method::from_bytes(bytes).is_err());
        }
    }

    #[test]
    fn debug_and_display_use_the_wire_name() {
        assert_eq!(format!("{:?}", Method::POST), "POST");
        assert_eq!(format!("{}", Method::POST), "POST");
    }
}
