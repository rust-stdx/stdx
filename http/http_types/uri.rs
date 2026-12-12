//! Request targets and URI parsing.
//!
//! The parser is deliberately narrower than a general URI implementation. It
//! accepts the forms an HTTP request target can take (origin-form,
//! absolute-form, authority-form for `CONNECT`, and `*`), plus relative
//! references used by the high-level client before it resolves a base URL.

use std::{fmt, ops::Range, str::FromStr};

use bytes::Bytes;
use url::Url;

/// A parsed HTTP request target.
///
/// The original bytes are stored in one reference-counted buffer. Component
/// accessors return slices into that buffer.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Uri {
    data: Bytes,
    scheme: Option<Range<usize>>,
    authority: Option<Range<usize>>,
    path: Option<Range<usize>>,
    query: Option<Range<usize>>,
    path_query: Option<Range<usize>>,
    authority_form: bool,
    asterisk: bool,
}

/// Returned when a string is not a valid HTTP request target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidUri {
    _priv: (),
}

impl InvalidUri {
    const fn new() -> Self {
        InvalidUri {
            _priv: (),
        }
    }
}

impl Uri {
    /// Parses a static request target without copying its bytes.
    ///
    /// # Panics
    ///
    /// Panics when `src` is not a valid request target.
    pub fn from_static(src: &'static str) -> Uri {
        Uri::parse(Bytes::from_static(src.as_bytes())).expect("static request target is invalid")
    }

    /// Returns the target exactly as parsed.
    pub fn as_str(&self) -> &str {
        // Every byte was validated as visible ASCII.
        std::str::from_utf8(&self.data).expect("URI is ASCII")
    }

    /// Returns the scheme, for absolute-form URIs.
    pub fn scheme(&self) -> Option<&str> {
        self.scheme.as_ref().map(|range| &self.as_str()[range.clone()])
    }

    /// Returns the authority, when present.
    pub fn authority(&self) -> Option<&str> {
        self.authority.as_ref().map(|range| &self.as_str()[range.clone()])
    }

    /// Returns the path.
    ///
    /// Returns `*` for the asterisk-form, the empty string for an
    /// authority-form target, and `/` for an absolute URI with an empty path.
    pub fn path(&self) -> &str {
        if self.asterisk {
            return "*";
        }
        if self.authority_form {
            return "";
        }
        match &self.path {
            Some(range) => &self.as_str()[range.clone()],
            None if self.authority.is_some() => "/",
            None => "",
        }
    }

    /// Returns the query, without the leading `?`.
    pub fn query(&self) -> Option<&str> {
        self.query.as_ref().map(|range| &self.as_str()[range.clone()])
    }

    /// Returns the path and query, without a leading `?` for the query alone.
    ///
    /// Returns `None` for authority-form targets.
    pub fn path_and_query(&self) -> Option<&str> {
        if self.asterisk {
            return Some("*");
        }
        if self.authority_form {
            return None;
        }
        if let Some(range) = &self.path_query {
            return Some(&self.as_str()[range.clone()]);
        }
        if self.authority.is_some() {
            return Some("/");
        }
        None
    }

    /// Returns `true` for authority-form targets.
    pub fn is_authority_form(&self) -> bool {
        self.authority_form
    }

    fn parse(data: Bytes) -> Result<Uri, InvalidUri> {
        validate_uri_bytes(&data)?;
        let text = std::str::from_utf8(&data).expect("URI is ASCII");
        if text == "*" {
            return Ok(Uri {
                data,
                scheme: None,
                authority: None,
                path: None,
                query: None,
                path_query: None,
                authority_form: false,
                asterisk: true,
            });
        }

        let base_end = text.find('#').unwrap_or(text.len());
        let base = &text[..base_end];
        let mut scheme = None;
        let mut authority = None;
        let mut path_query_start = 0usize;

        if let Some(colon) = base.find(':') {
            let candidate = &base[..colon];
            if is_scheme(candidate) {
                let after = &base[colon + 1..];
                if let Some(rest) = after.strip_prefix("//") {
                    scheme = Some(0..colon);
                    let authority_start = colon + 3;
                    let authority_end = find_authority_end(base, authority_start)?;
                    validate_authority(&base[authority_start..authority_end])?;
                    authority = Some(authority_start..authority_end);
                    path_query_start = authority_end;
                    let _ = rest;
                } else if authority_form_candidate(base) {
                    validate_authority(base)?;
                    return Ok(Uri {
                        authority: Some(0..base.len()),
                        data,
                        scheme: None,
                        path: None,
                        query: None,
                        path_query: None,
                        authority_form: true,
                        asterisk: false,
                    });
                } else {
                    return Err(InvalidUri::new());
                }
            }
        }

        if scheme.is_none() && base.starts_with("//") {
            let authority_start = 2;
            let authority_end = find_authority_end(base, authority_start)?;
            validate_authority(&base[authority_start..authority_end])?;
            authority = Some(authority_start..authority_end);
            path_query_start = authority_end;
        } else if scheme.is_none() && authority.is_none() && starts_with_authority_form(base) {
            validate_authority(base)?;
            return Ok(Uri {
                authority: Some(0..base.len()),
                data,
                scheme: None,
                path: None,
                query: None,
                path_query: None,
                authority_form: true,
                asterisk: false,
            });
        }

        // `scheme://authority?query` has an empty path. Normalize it to
        // `scheme://authority/?query` so `path_and_query` remains contiguous.
        if authority.is_some() && path_query_start < base.len() && base.as_bytes()[path_query_start] == b'?' {
            let mut normalized = Vec::with_capacity(data.len() + 1);
            normalized.extend_from_slice(&data[..path_query_start]);
            normalized.push(b'/');
            normalized.extend_from_slice(&data[path_query_start..]);
            return Uri::parse(Bytes::from(normalized));
        }

        let path_end = base[path_query_start..]
            .find('?')
            .map(|offset| path_query_start + offset)
            .unwrap_or(base.len());
        let path = if path_query_start < path_end {
            validate_path_slice(&base[path_query_start..path_end])?;
            Some(path_query_start..path_end)
        } else {
            None
        };
        let query = if path_end < base.len() {
            let query = &base[path_end + 1..];
            validate_query(query)?;
            Some(path_end + 1..base.len())
        } else {
            None
        };
        let path_query = if path.is_some() || query.is_some() {
            Some(path_query_start..base.len())
        } else {
            None
        };

        Ok(Uri {
            data,
            scheme,
            authority,
            path,
            query,
            path_query,
            authority_form: false,
            asterisk: false,
        })
    }
}

/// Parses an HTTP origin-form request target (or `*` when allowed).
///
/// Unlike the general URI parser, a leading `//` is always a path and never an
/// authority, and fragments are rejected. This is the parser request handlers
/// and clients must use for a request-target path-and-query.
pub(crate) fn parse_path_and_query(target: &str, allow_asterisk: bool) -> Result<Uri, InvalidUri> {
    parse_path_and_query_bytes(Bytes::copy_from_slice(target.as_bytes()), allow_asterisk)
}

/// Owned-buffer variant of [`parse_path_and_query`] used by the zero-copy
/// HTTP/1 parser.
pub(crate) fn parse_path_and_query_bytes(data: Bytes, allow_asterisk: bool) -> Result<Uri, InvalidUri> {
    validate_uri_bytes(&data)?;
    let target = std::str::from_utf8(&data).map_err(|_| InvalidUri::new())?;
    if target == "*" {
        if !allow_asterisk {
            return Err(InvalidUri::new());
        }
        return Ok(Uri {
            data,
            scheme: None,
            authority: None,
            path: None,
            query: None,
            path_query: None,
            authority_form: false,
            asterisk: true,
        });
    }
    if !target.starts_with('/') || target.contains('#') {
        return Err(InvalidUri::new());
    }
    let (path_end, query) = match target.find('?') {
        Some(index) => (index, Some(index + 1..target.len())),
        None => (target.len(), None),
    };
    validate_path_slice(&target[..path_end])?;
    if let Some(range) = &query {
        validate_query(&target[range.clone()])?;
    }
    let len = target.len();
    Ok(Uri {
        data,
        scheme: None,
        authority: None,
        path: Some(0..path_end),
        query,
        path_query: Some(0..len),
        authority_form: false,
        asterisk: false,
    })
}

impl fmt::Debug for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for Uri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Default for Uri {
    fn default() -> Self {
        Uri::from_static("/")
    }
}

impl FromStr for Uri {
    type Err = InvalidUri;

    fn from_str(src: &str) -> Result<Self, Self::Err> {
        Uri::try_from(src)
    }
}

impl TryFrom<&str> for Uri {
    type Error = InvalidUri;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match Uri::parse(Bytes::copy_from_slice(value.as_bytes())) {
            Ok(uri) => Ok(uri),
            Err(error) if !value.is_ascii() => {
                // Absolute URLs may contain a Unicode host or path. Reuse the
                // URL parser's ASCII serialization in that case.
                let url = Url::parse(value).map_err(|_| error)?;
                Uri::try_from(url.as_str())
            }
            Err(error) => Err(error),
        }
    }
}

impl TryFrom<String> for Uri {
    type Error = InvalidUri;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_ascii() {
            return Uri::parse(Bytes::from(value));
        }
        let url = Url::parse(&value).map_err(|_| InvalidUri::new())?;
        Uri::try_from(url.as_str())
    }
}

impl TryFrom<&String> for Uri {
    type Error = InvalidUri;

    fn try_from(value: &String) -> Result<Self, Self::Error> {
        Uri::try_from(value.as_str())
    }
}

impl TryFrom<Bytes> for Uri {
    type Error = InvalidUri;

    fn try_from(value: Bytes) -> Result<Self, Self::Error> {
        Uri::parse(value)
    }
}

impl TryFrom<&[u8]> for Uri {
    type Error = InvalidUri;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        Uri::parse(Bytes::copy_from_slice(value))
    }
}

impl fmt::Display for InvalidUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid HTTP request target")
    }
}

impl std::error::Error for InvalidUri {}

/// Validates an RFC 9110 scheme.
pub(crate) fn validate_scheme(text: &str) -> Result<(), InvalidUri> {
    if is_scheme(text) {
        Ok(())
    } else {
        Err(InvalidUri::new())
    }
}

/// Validates an RFC 9110 authority (userinfo, host, and optional port).
pub(crate) fn validate_authority(text: &str) -> Result<(), InvalidUri> {
    if !text.is_empty() && text.bytes().all(is_authority_byte) {
        let host_port = match text.rsplit_once('@') {
            Some((userinfo, host_port)) => {
                if userinfo.is_empty()
                    || userinfo.contains('@')
                    || !userinfo.bytes().all(is_userinfo_byte)
                    || validate_percent_escapes(userinfo).is_err()
                {
                    return Err(InvalidUri::new());
                }
                host_port
            }
            None => text,
        };
        if host_port.starts_with('[') {
            let end = host_port.find(']').ok_or_else(InvalidUri::new)?;
            if end == 1 || !host_port[1..end].bytes().all(is_ipv6_byte) {
                return Err(InvalidUri::new());
            }
            let rest = &host_port[end + 1..];
            if rest.is_empty() {
                return Ok(());
            }
            let port = rest.strip_prefix(':').ok_or_else(InvalidUri::new)?;
            validate_port(port)?;
            return Ok(());
        }
        if let Some((host, port)) = host_port.rsplit_once(':') {
            if host.is_empty() || !host.bytes().all(is_reg_name_byte) || validate_percent_escapes(host).is_err() {
                return Err(InvalidUri::new());
            }
            validate_port(port)?;
        } else if host_port.is_empty()
            || !host_port.bytes().all(is_reg_name_byte)
            || validate_percent_escapes(host_port).is_err()
        {
            return Err(InvalidUri::new());
        }
        Ok(())
    } else {
        Err(InvalidUri::new())
    }
}

/// Validates a path for an HTTP/2 or HTTP/3 `:path` pseudo-header.
///
/// Unlike a standalone path, `:path` may contain a query string.
pub(crate) fn validate_path(text: &str) -> Result<(), InvalidUri> {
    if text == "*" {
        return Ok(());
    }
    if text.is_empty() || !text.starts_with('/') {
        return Err(InvalidUri::new());
    }
    let (path, query) = match text.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (text, None),
    };
    if !path.bytes().all(is_path_byte) {
        return Err(InvalidUri::new());
    }
    if let Some(query) = query
        && !query.bytes().all(is_query_byte)
    {
        return Err(InvalidUri::new());
    }
    validate_percent_escapes(text)
}

/// Validates a query string.
pub(crate) fn validate_query(text: &str) -> Result<(), InvalidUri> {
    if !text.bytes().all(is_query_byte) {
        return Err(InvalidUri::new());
    }
    validate_percent_escapes(text)
}

fn validate_path_slice(text: &str) -> Result<(), InvalidUri> {
    if !text.bytes().all(is_path_byte) {
        return Err(InvalidUri::new());
    }
    validate_percent_escapes(text)
}

fn validate_uri_bytes(data: &[u8]) -> Result<(), InvalidUri> {
    if data.is_empty() || data.iter().any(|byte| !(*byte > b' ' && *byte < 0x7f)) {
        return Err(InvalidUri::new());
    }
    Ok(())
}

fn validate_port(port: &str) -> Result<(), InvalidUri> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(InvalidUri::new());
    }
    port.parse::<u16>().map(|_| ()).map_err(|_| InvalidUri::new())
}

fn validate_percent_escapes(text: &str) -> Result<(), InvalidUri> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return Err(InvalidUri::new());
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    Ok(())
}

fn is_scheme(text: &str) -> bool {
    let mut bytes = text.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

/// Returns the first `/`, `?`, `#`, or end after `start`.
fn find_authority_end(text: &str, start: usize) -> Result<usize, InvalidUri> {
    if start >= text.len() {
        return Err(InvalidUri::new());
    }
    Ok(text[start..]
        .find(['/', '?', '#'])
        .map(|offset| start + offset)
        .unwrap_or(text.len()))
}

fn authority_form_candidate(text: &str) -> bool {
    if text.is_empty() || text.contains('/') || text.contains('?') || text.contains('#') {
        return false;
    }
    if text.starts_with('[') {
        return text.contains(']');
    }
    match text.rsplit_once(':') {
        Some((host, port)) => {
            !host.is_empty()
                && !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit())
                && validate_port(port).is_ok()
                && validate_authority(text).is_ok()
        }
        None => false,
    }
}

fn starts_with_authority_form(text: &str) -> bool {
    text.starts_with('[') && authority_form_candidate(text)
}

fn is_authority_byte(byte: u8) -> bool {
    byte > b' ' && byte < 0x7f
}

fn is_userinfo_byte(byte: u8) -> bool {
    byte > b' ' && byte < 0x7f && byte != b'@'
}

fn is_reg_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'.'
                | b'_'
                | b'~'
                | b'%'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
        )
}

fn is_ipv6_byte(byte: u8) -> bool {
    byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.' | b'%')
}

fn is_path_byte(byte: u8) -> bool {
    byte > b' '
        && byte < 0x7f
        && byte != b'#'
        && byte != b'?'
        && byte != b'"'
        && byte != b'<'
        && byte != b'>'
        && byte != b'\\'
}

fn is_query_byte(byte: u8) -> bool {
    byte > b' ' && byte < 0x7f && byte != b'#' && byte != b'"' && byte != b'<' && byte != b'>' && byte != b'\\'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_form() {
        let uri = Uri::try_from("/path/to?q=1&x=2").unwrap();
        assert_eq!(uri.path(), "/path/to");
        assert_eq!(uri.query(), Some("q=1&x=2"));
        assert_eq!(uri.path_and_query(), Some("/path/to?q=1&x=2"));
        assert_eq!(uri.scheme(), None);
        assert_eq!(uri.authority(), None);
    }

    #[test]
    fn absolute_form() {
        let uri = Uri::try_from("https://user:pass@example.com:8443/a?b=1#frag").unwrap();
        assert_eq!(uri.scheme(), Some("https"));
        assert_eq!(uri.authority(), Some("user:pass@example.com:8443"));
        assert_eq!(uri.path(), "/a");
        assert_eq!(uri.query(), Some("b=1"));
        assert_eq!(uri.path_and_query(), Some("/a?b=1"));
    }

    #[test]
    fn absolute_form_with_empty_path_normalizes() {
        let uri = Uri::try_from("https://example.com?q=1").unwrap();
        assert_eq!(uri.path(), "/");
        assert_eq!(uri.query(), Some("q=1"));
        assert_eq!(uri.path_and_query(), Some("/?q=1"));

        let uri = Uri::try_from("https://example.com").unwrap();
        assert_eq!(uri.path(), "/");
        assert_eq!(uri.query(), None);
        assert_eq!(uri.path_and_query(), Some("/"));
    }

    #[test]
    fn authority_form_for_connect() {
        let uri = Uri::try_from("example.com:443").unwrap();
        assert!(uri.is_authority_form());
        assert_eq!(uri.authority(), Some("example.com:443"));
        assert_eq!(uri.path(), "");
        assert_eq!(uri.path_and_query(), None);

        let uri = Uri::try_from("[2001:db8::1]:443").unwrap();
        assert!(uri.is_authority_form());
        assert_eq!(uri.authority(), Some("[2001:db8::1]:443"));
    }

    #[test]
    fn asterisk_form() {
        let uri = Uri::from_static("*");
        assert_eq!(uri.path(), "*");
        assert_eq!(uri.path_and_query(), Some("*"));
    }

    #[test]
    fn non_ascii_absolute_urls_are_serialized_as_uri() {
        let uri = Uri::try_from("https://café.example/é").unwrap();
        assert_eq!(uri.scheme(), Some("https"));
        assert_eq!(uri.authority(), Some("xn--caf-dma.example"));
        assert_eq!(uri.path(), "/%C3%A9");
    }

    #[test]
    fn relative_path_is_accepted() {
        let uri = Uri::try_from("v1/things?q=1").unwrap();
        assert_eq!(uri.path(), "v1/things");
        assert_eq!(uri.query(), Some("q=1"));
    }

    #[test]
    fn invalid_targets_are_rejected() {
        for value in [
            "",
            "has space",
            "/bad\n",
            "https://",
            "https://host:99999/",
            "https://host/%zz",
            "http://host:port/",
        ] {
            assert!(Uri::try_from(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn percent_escapes_are_validated() {
        assert!(Uri::try_from("/a%20b").is_ok());
        assert!(Uri::try_from("/a%2").is_err());
        assert!(Uri::try_from("/a%2g").is_err());
    }

    #[test]
    fn scheme_and_authority_helpers() {
        assert!(validate_scheme("https").is_ok());
        assert!(validate_scheme("1https").is_err());
        assert!(validate_authority("example.com:443").is_ok());
        assert!(validate_authority("[::1]:443").is_ok());
        assert!(validate_authority("example.com:99999").is_err());
        assert!(validate_authority("bad host").is_err());
    }

    #[test]
    fn request_target_paths_do_not_become_authorities() {
        for (target, expected) in [
            ("//foo", "//foo"),
            ("//foo/bar", "//foo/bar"),
            ("/", "/"),
            ("/a?b=1", "/a"),
        ] {
            let uri = parse_path_and_query(target, false).unwrap();
            assert_eq!(uri.path(), expected, "{target:?}");
            assert!(uri.authority().is_none(), "{target:?}");
        }
        assert!(parse_path_and_query("/a#b", false).is_err());
        assert!(parse_path_and_query("foo", false).is_err());
        assert!(parse_path_and_query("*", false).is_err());
        assert!(parse_path_and_query("*", true).unwrap().path() == "*");
    }

    #[test]
    fn pseudo_header_path_allows_a_query() {
        assert!(validate_path("/a/b?x=1").is_ok());
        assert!(validate_path("/a/b?").is_ok());
        assert!(validate_path("*").is_ok());
        assert!(validate_path("/a#fragment").is_err());
        assert!(validate_path("a/b").is_err());
        assert!(validate_path("/a?x=%zz").is_err());
    }
}
