//! HTTP protocol versions.

use std::fmt;

/// The version of the HTTP protocol used by a message.
///
/// The type is a small `Copy` value. It implements `Ord` and `Hash`, and its
/// `Debug` representation matches the conventional HTTP spelling
/// (`HTTP/1.1`, `HTTP/2.0`, `HTTP/3.0`).
#[derive(Clone, Copy, PartialEq, PartialOrd, Eq, Ord, Hash)]
pub struct Version(Http);

impl Version {
    /// `HTTP/0.9`.
    pub const HTTP_09: Version = Version(Http::Http09);
    /// `HTTP/1.0`.
    pub const HTTP_10: Version = Version(Http::Http10);
    /// `HTTP/1.1`.
    pub const HTTP_11: Version = Version(Http::Http11);
    /// `HTTP/2.0`.
    pub const HTTP_2: Version = Version(Http::H2);
    /// `HTTP/3.0`.
    pub const HTTP_3: Version = Version(Http::H3);
}

#[derive(Clone, Copy, PartialEq, PartialOrd, Eq, Ord, Hash)]
enum Http {
    Http09,
    Http10,
    Http11,
    H2,
    H3,
}

impl Default for Version {
    #[inline]
    fn default() -> Self {
        Version::HTTP_11
    }
}

impl fmt::Debug for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            Http::Http09 => "HTTP/0.9",
            Http::Http10 => "HTTP/1.0",
            Http::Http11 => "HTTP/1.1",
            Http::H2 => "HTTP/2.0",
            Http::H3 => "HTTP/3.0",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_http_11() {
        assert_eq!(Version::default(), Version::HTTP_11);
    }

    #[test]
    fn debug_matches_http_spelling() {
        assert_eq!(format!("{:?}", Version::HTTP_09), "HTTP/0.9");
        assert_eq!(format!("{:?}", Version::HTTP_10), "HTTP/1.0");
        assert_eq!(format!("{:?}", Version::HTTP_11), "HTTP/1.1");
        assert_eq!(format!("{:?}", Version::HTTP_2), "HTTP/2.0");
        assert_eq!(format!("{:?}", Version::HTTP_3), "HTTP/3.0");
    }

    #[test]
    fn versions_are_ordered() {
        assert!(Version::HTTP_10 < Version::HTTP_11);
        assert!(Version::HTTP_11 < Version::HTTP_2);
        assert!(Version::HTTP_2 < Version::HTTP_3);
    }
}
