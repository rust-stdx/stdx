//! Bounded HPACK (RFC 7541) for HTTP/2.
//!
//! The encoder only emits static-table references and literals, which is
//! always valid. The decoder implements the dynamic table because some servers
//! (including Let's Encrypt's CDN) use it regardless of the advertised table
//! size. The table size is bounded by [`DEFAULT_MAX_DYNAMIC_TABLE_SIZE`] and a
//! peer can only shrink the effective size with a dynamic table size update;
//! updates larger than the advertised limit are rejected.

use std::collections::VecDeque;

use bytes::{BufMut, Bytes, BytesMut};
use small_collections::SmallVec;

use crate::{
    http_types::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    huffman,
};

/// The largest HPACK dynamic table this decoder accepts.
///
/// This matches the conventional HTTP/2 default and is also the value
/// advertised in `SETTINGS_HEADER_TABLE_SIZE`.
pub const DEFAULT_MAX_DYNAMIC_TABLE_SIZE: usize = 4096;

const HPACK_STATIC: &[(&str, &str)] = &[
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

/// Errors from the HPACK codec.
#[derive(Debug, thiserror::Error)]
pub enum HpackError {
    /// The block ended in the middle of a field.
    #[error("truncated HPACK block")]
    Truncated,
    /// An integer or string length is malformed or overflows.
    #[error("invalid HPACK integer")]
    BadInteger,
    /// The field representation prefix is invalid.
    #[error("invalid HPACK prefix")]
    BadPrefix,
    /// An indexed reference does not name a static or live dynamic entry.
    #[error("invalid HPACK index")]
    InvalidIndex,
    /// A dynamic table size update exceeds the advertised limit.
    #[error("HPACK dynamic table size update exceeds the advertised limit")]
    DynamicTableSizeUnsupported,
    /// Huffman decoding failed.
    #[error("invalid HPACK Huffman string")]
    Huffman,
    /// A header name or value is invalid.
    #[error("invalid HPACK header field")]
    InvalidHeader,
    /// The decoded header list exceeds the configured limit.
    #[error("HPACK header list exceeds {limit} bytes")]
    HeaderTooLarge {
        /// The configured limit.
        limit: usize,
    },
    /// There are too many header fields.
    #[error("too many HPACK header fields (limit {limit})")]
    TooManyFields {
        /// The configured limit.
        limit: usize,
    },
    /// The response is missing `:status`.
    #[error("HTTP/2 response is missing :status")]
    MissingStatus,
    /// `:status` is invalid or duplicated.
    #[error("invalid HTTP/2 :status")]
    InvalidStatus,
    /// The request is missing `:method`.
    #[error("HTTP/2 request is missing :method")]
    MissingMethod,
}

impl HpackError {
    /// Returns `true` when the connection's HPACK decoding context can no
    /// longer be trusted, so the caller must close the connection.
    ///
    /// Semantic field errors are stream-scoped because [`HpackDecoder`]
    /// finishes decoding the entire field block before validating it. A
    /// compression or limit error is connection-scoped: the block may have
    /// been abandoned in the middle of a state update.
    pub fn is_fatal(&self) -> bool {
        !matches!(
            self,
            HpackError::InvalidHeader
                | HpackError::InvalidStatus
                | HpackError::MissingStatus
                | HpackError::MissingMethod
        )
    }
}

/// A decoded HTTP/2 request head.
///
/// Pseudo-headers are validated and removed from [`headers`](Self::headers).
/// This mirrors [`HpackDecoder::decode_response`] and is useful for
/// server-side code and protocol tests built on the public codec.
#[derive(Clone, Debug)]
pub struct RequestHead {
    /// The request method.
    pub method: Method,
    /// The `:scheme` pseudo-header, when present.
    pub scheme: Option<String>,
    /// The `:authority` pseudo-header, when present.
    pub authority: Option<String>,
    /// The `:path` pseudo-header, or `/` when the peer omitted it.
    pub path: String,
    /// The `:protocol` pseudo-header, used by RFC 8441 extended `CONNECT`.
    pub protocol: Option<String>,
    /// Regular request headers.
    pub headers: HeaderMap,
}

/// HPACK encoder with no dynamic table.
#[derive(Default)]
pub struct HpackEncoder;

impl HpackEncoder {
    /// Creates an encoder.
    pub fn new() -> Self {
        HpackEncoder
    }

    /// Encodes fields into a header block.
    pub fn encode(&mut self, fields: &[(&[u8], &[u8])]) -> BytesMut {
        let mut out = BytesMut::with_capacity(64 + fields.iter().map(|(n, v)| n.len() + v.len()).sum::<usize>());
        for (name, value) in fields {
            if let Some(index) = static_full_match(name, value) {
                encode_integer(&mut out, index as u64, 7, 0x80);
                continue;
            }
            if let Some(index) = static_name_match(name) {
                encode_integer(&mut out, index as u64, 4, 0x00);
            } else {
                out.put_u8(0x00);
                encode_string(&mut out, name);
            }
            encode_string(&mut out, value);
        }
        out
    }
}

#[derive(Clone, Debug)]
struct DynamicEntry {
    name: Bytes,
    value: Bytes,
}

/// A bounded HPACK dynamic table.
///
/// Entries are stored newest first, so dynamic index 62 maps to element 0.
#[derive(Clone, Debug)]
struct DynamicTable {
    entries: VecDeque<DynamicEntry>,
    size: usize,
    max_size: usize,
}

impl DynamicTable {
    fn new(max_size: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            size: 0,
            max_size,
        }
    }

    fn get(&self, index: usize) -> Option<(&Bytes, &Bytes)> {
        self.entries.get(index).map(|entry| (&entry.name, &entry.value))
    }

    fn set_max_size(&mut self, max_size: usize) {
        self.max_size = max_size;
        self.evict();
    }

    fn insert(&mut self, name: Bytes, value: Bytes) {
        let entry_size = name.len().saturating_add(value.len()).saturating_add(32);
        if entry_size > self.max_size {
            self.entries.clear();
            self.size = 0;
            return;
        }

        while self.size.saturating_add(entry_size) > self.max_size {
            if !self.evict_oldest() {
                break;
            }
        }

        self.size = self.size.saturating_add(entry_size);
        self.entries.push_front(DynamicEntry {
            name,
            value,
        });
    }

    fn evict(&mut self) {
        while self.size > self.max_size {
            if !self.evict_oldest() {
                break;
            }
        }
    }

    fn evict_oldest(&mut self) -> bool {
        let Some(entry) = self.entries.pop_back() else {
            return false;
        };
        let entry_size = entry.name.len().saturating_add(entry.value.len()).saturating_add(32);
        self.size = self.size.saturating_sub(entry_size);
        true
    }
}

/// HPACK decoder with a bounded dynamic table.
#[derive(Clone, Debug)]
pub struct HpackDecoder {
    /// Maximum decoded field-list size (name + value + 32 per field).
    pub max_header_list_size: usize,
    /// Maximum number of fields.
    pub max_fields: usize,
    table: DynamicTable,
    max_table_size: usize,
}

impl Default for HpackDecoder {
    fn default() -> Self {
        HpackDecoder {
            max_header_list_size: 64 * 1024,
            max_fields: 128,
            table: DynamicTable::new(DEFAULT_MAX_DYNAMIC_TABLE_SIZE),
            max_table_size: DEFAULT_MAX_DYNAMIC_TABLE_SIZE,
        }
    }
}

impl HpackDecoder {
    /// Creates a decoder with the given header-list limits.
    ///
    /// The dynamic table accepts the standard 4096-byte default. Use
    /// [`HpackDecoder::with_table_size`] to change it.
    pub fn new(max_header_list_size: usize, max_fields: usize) -> Self {
        Self::with_table_size(max_header_list_size, max_fields, DEFAULT_MAX_DYNAMIC_TABLE_SIZE)
    }

    /// Creates a decoder with explicit header-list and dynamic-table limits.
    pub fn with_table_size(max_header_list_size: usize, max_fields: usize, max_table_size: usize) -> Self {
        HpackDecoder {
            max_header_list_size,
            max_fields,
            table: DynamicTable::new(max_table_size),
            max_table_size,
        }
    }

    /// Decodes an HTTP/2 response header block.
    pub fn decode_response(&mut self, block: &[u8]) -> Result<(StatusCode, HeaderMap), HpackError> {
        let mut status = None;
        let mut headers = HeaderMap::with_capacity(self.max_fields.min(16));
        let mut seen_regular = false;

        for (name, value) in self.decode_fields(block)? {
            if name.first() == Some(&b':') {
                // RFC 9113 §8.1: pseudo-header fields must precede regular
                // fields. Enforcing this also removes a request-smuggling
                // primitive when a response is downgraded.
                if seen_regular {
                    return Err(HpackError::InvalidHeader);
                }
                if name.as_ref() != b":status" {
                    return Err(HpackError::InvalidHeader);
                }
                if status.is_some() {
                    return Err(HpackError::InvalidStatus);
                }
                if value.len() != 3 || !value.iter().all(|byte| byte.is_ascii_digit()) {
                    return Err(HpackError::InvalidStatus);
                }
                let code = u16::from_ascii(&value).map_err(|_| HpackError::InvalidStatus)?;
                status = Some(StatusCode::from_u16(code).map_err(|_| HpackError::InvalidStatus)?);
                continue;
            }

            seen_regular = true;
            validate_header(&name, &value, is_forbidden_response_header)?;
            let name = header_name(name)?;
            let value = HeaderValue::from_maybe_shared(value).map_err(|_| HpackError::InvalidHeader)?;
            headers.try_append(name, value).map_err(|_| HpackError::InvalidHeader)?;
        }

        let status = status.ok_or(HpackError::MissingStatus)?;
        Ok((status, headers))
    }

    /// Decodes an HTTP/2 trailer field section.
    ///
    /// Trailers have no `:status` pseudo-header and must not contain any other
    /// pseudo-header. The fields are otherwise validated like response fields.
    pub fn decode_trailers(&mut self, block: &[u8]) -> Result<HeaderMap, HpackError> {
        let mut headers = HeaderMap::with_capacity(self.max_fields.min(16));
        for (name, value) in self.decode_fields(block)? {
            if name.first() == Some(&b':') {
                return Err(HpackError::InvalidHeader);
            }
            validate_header(&name, &value, is_forbidden_response_header)?;
            let name = header_name(name)?;
            let value = HeaderValue::from_maybe_shared(value).map_err(|_| HpackError::InvalidHeader)?;
            headers.try_append(name, value).map_err(|_| HpackError::InvalidHeader)?;
        }
        Ok(headers)
    }

    /// Decodes an HTTP/2 request header block.
    pub fn decode_request(&mut self, block: &[u8]) -> Result<RequestHead, HpackError> {
        let mut method = None;
        let mut scheme = None;
        let mut authority = None;
        let mut path = None;
        let mut protocol = None;
        let mut headers = HeaderMap::with_capacity(self.max_fields.min(16));
        let mut seen_regular = false;

        for (name, value) in self.decode_fields(block)? {
            if name.first() == Some(&b':') {
                if seen_regular {
                    return Err(HpackError::InvalidHeader);
                }
                let text = std::str::from_utf8(&value)
                    .map_err(|_| HpackError::InvalidHeader)?
                    .to_owned();
                match name.as_ref() {
                    b":method" => {
                        if method.is_some() {
                            return Err(HpackError::InvalidHeader);
                        }
                        method = Some(Method::from_bytes(text.as_bytes()).map_err(|_| HpackError::InvalidHeader)?);
                    }
                    b":scheme" => {
                        validate_scheme(&text)?;
                        if scheme.replace(text).is_some() {
                            return Err(HpackError::InvalidHeader);
                        }
                    }
                    b":authority" => {
                        validate_authority(&text)?;
                        if authority.replace(text).is_some() {
                            return Err(HpackError::InvalidHeader);
                        }
                    }
                    b":path" => {
                        validate_path(&text)?;
                        if path.replace(text).is_some() {
                            return Err(HpackError::InvalidHeader);
                        }
                    }
                    b":protocol" => {
                        validate_protocol(&text)?;
                        if protocol.replace(text).is_some() {
                            return Err(HpackError::InvalidHeader);
                        }
                    }
                    _ => return Err(HpackError::InvalidHeader),
                }
                continue;
            }

            seen_regular = true;
            validate_header(&name, &value, is_forbidden_request_header)?;
            let name = header_name(name)?;
            let value = HeaderValue::from_maybe_shared(value).map_err(|_| HpackError::InvalidHeader)?;
            headers.try_append(name, value).map_err(|_| HpackError::InvalidHeader)?;
        }

        let method = method.ok_or(HpackError::MissingMethod)?;
        let extended_connect = method == Method::CONNECT && protocol.is_some();
        let plain_connect = method == Method::CONNECT && protocol.is_none();
        if plain_connect {
            // RFC 9113 §8.5: CONNECT carries `:authority` and omits
            // `:scheme` and `:path`.
            if scheme.is_some() || path.is_some() || authority.is_none() {
                return Err(HpackError::InvalidHeader);
            }
        } else {
            // RFC 9113 §8.3: `:method`, `:scheme`, and `:path` are required.
            // Extended CONNECT (RFC 8441) additionally carries `:protocol`.
            if scheme.is_none() || path.is_none() {
                return Err(HpackError::InvalidHeader);
            }
            if extended_connect && authority.is_none() {
                return Err(HpackError::InvalidHeader);
            }
        }
        if protocol.is_some() && method != Method::CONNECT {
            return Err(HpackError::InvalidHeader);
        }

        Ok(RequestHead {
            method,
            scheme,
            authority,
            path: path.unwrap_or_else(|| "/".into()),
            protocol,
            headers,
        })
    }

    /// Decodes a header block only to advance the dynamic-table state.
    ///
    /// This is used when a header block must be processed for a stream that
    /// is already closed or was cancelled. The decoded fields are discarded
    /// and the header-list limits are not applied, because dropping a block
    /// would desynchronize the connection-wide HPACK context. The encoded
    /// block itself is bounded by the caller.
    pub fn decode_discard(&mut self, block: &[u8]) -> Result<(), HpackError> {
        self.decode_fields_inner(block, false).map(|_| ())
    }

    fn decode_fields(&mut self, block: &[u8]) -> Result<SmallVec<(Bytes, Bytes), 16>, HpackError> {
        self.decode_fields_inner(block, true)
    }

    fn decode_fields_inner(&mut self, block: &[u8], collect: bool) -> Result<SmallVec<(Bytes, Bytes), 16>, HpackError> {
        let mut pos = 0usize;
        let mut size = 0usize;
        let mut fields: SmallVec<(Bytes, Bytes), 16> = SmallVec::new();
        let mut saw_field = false;

        while pos < block.len() {
            let first = block[pos];
            let (name, value, consumed) = if first & 0x80 != 0 {
                let (index, consumed) = decode_integer(block, pos, 7)?;
                let (name, value) = self.lookup(index)?;
                (name, value, consumed)
            } else if first & 0x40 == 0 && first & 0x20 != 0 {
                // RFC 7541 §4.2: a dynamic table size update can only appear
                // before the first field of a header block.
                if saw_field {
                    return Err(HpackError::BadPrefix);
                }
                let (size_update, consumed) = decode_integer(block, pos, 5)?;
                let size_update = usize::try_from(size_update).map_err(|_| HpackError::BadInteger)?;
                if size_update > self.max_table_size {
                    return Err(HpackError::DynamicTableSizeUnsupported);
                }
                self.table.set_max_size(size_update);
                pos += consumed;
                continue;
            } else {
                let incremental = first & 0x40 != 0;
                let prefix_bits = if incremental { 6 } else { 4 };
                let (index, index_len) = decode_integer(block, pos, prefix_bits)?;
                let mut cursor = pos + index_len;
                let max_string = if collect { self.remaining(size) } else { usize::MAX };
                let name = if index == 0 {
                    let (name, consumed) = decode_string(block, cursor, max_string)?;
                    cursor += consumed;
                    Bytes::from(name)
                } else {
                    self.lookup_name(index)?
                };
                let (value, consumed) = decode_string(block, cursor, max_string)?;
                cursor += consumed;
                let value = Bytes::from(value);

                if incremental {
                    self.table.insert(name.clone(), value.clone());
                }

                (name, value, cursor - pos)
            };

            pos += consumed;
            if collect {
                size = size
                    .checked_add(name.len())
                    .and_then(|value_size| value_size.checked_add(value.len()))
                    .and_then(|value_size| value_size.checked_add(32))
                    .ok_or(HpackError::HeaderTooLarge {
                        limit: self.max_header_list_size,
                    })?;
                if size > self.max_header_list_size {
                    return Err(HpackError::HeaderTooLarge {
                        limit: self.max_header_list_size,
                    });
                }
                if fields.len() >= self.max_fields {
                    return Err(HpackError::TooManyFields {
                        limit: self.max_fields,
                    });
                }
                fields.push((name, value));
            }
            saw_field = true;
        }

        Ok(fields)
    }

    fn lookup(&self, index: u64) -> Result<(Bytes, Bytes), HpackError> {
        let index = usize::try_from(index).map_err(|_| HpackError::BadInteger)?;
        if index == 0 {
            return Err(HpackError::BadPrefix);
        }
        if index <= HPACK_STATIC.len() {
            let (name, value) = HPACK_STATIC[index - 1];
            return Ok((Bytes::from_static(name.as_bytes()), Bytes::from_static(value.as_bytes())));
        }
        let dynamic_index = index - HPACK_STATIC.len() - 1;
        self.table
            .get(dynamic_index)
            .map(|(name, value)| (name.clone(), value.clone()))
            .ok_or(HpackError::InvalidIndex)
    }

    fn lookup_name(&self, index: u64) -> Result<Bytes, HpackError> {
        let index = usize::try_from(index).map_err(|_| HpackError::BadInteger)?;
        if index == 0 {
            return Err(HpackError::BadPrefix);
        }
        if index <= HPACK_STATIC.len() {
            return Ok(Bytes::from_static(HPACK_STATIC[index - 1].0.as_bytes()));
        }
        let dynamic_index = index - HPACK_STATIC.len() - 1;
        self.table
            .get(dynamic_index)
            .map(|(name, _)| name.clone())
            .ok_or(HpackError::InvalidIndex)
    }

    fn remaining(&self, used: usize) -> usize {
        self.max_header_list_size.saturating_sub(used)
    }
}

fn header_name(name: Bytes) -> Result<HeaderName, HpackError> {
    HeaderName::from_maybe_shared(name).map_err(|_| HpackError::InvalidHeader)
}

fn validate_header(name: &[u8], value: &[u8], forbidden: fn(&[u8], &[u8]) -> bool) -> Result<(), HpackError> {
    if name.is_empty() || name.iter().any(|byte| byte.is_ascii_uppercase()) || !is_valid_name(name) {
        return Err(HpackError::InvalidHeader);
    }
    if forbidden(name, value) {
        return Err(HpackError::InvalidHeader);
    }
    if value.first().is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        || value.last().is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        || HeaderValue::from_bytes(value).is_err()
    {
        return Err(HpackError::InvalidHeader);
    }
    Ok(())
}

/// Validates the `:scheme` pseudo-header value.
///
/// Pseudo-header values are used to reconstruct an HTTP/1.1 request line when
/// a message is downgraded. Control characters or spaces here are a request
/// smuggling primitive, so they are rejected before the URI parser runs.
fn validate_scheme(text: &str) -> Result<(), HpackError> {
    if text.is_empty() || text.bytes().any(|byte| byte.is_ascii_control() || byte == b' ') {
        return Err(HpackError::InvalidHeader);
    }
    crate::http_types::uri::validate_scheme(text).map_err(|_| HpackError::InvalidHeader)
}

/// Validates the `:authority` pseudo-header value.
///
/// Userinfo is rejected because HTTP/2 and HTTP/3 authorities must not carry
/// the deprecated URI userinfo component for `http`/`https` requests.
fn validate_authority(text: &str) -> Result<(), HpackError> {
    if text.is_empty()
        || text.contains('@')
        || text
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ' || matches!(byte, b'/' | b'?' | b'#'))
    {
        return Err(HpackError::InvalidHeader);
    }
    crate::http_types::uri::validate_authority(text).map_err(|_| HpackError::InvalidHeader)
}

/// Validates the `:path` pseudo-header value.
///
/// `:path` must be a path-and-query, not a full URI. `*` is accepted for
/// `OPTIONS *`; everything else must parse as `PathAndQuery`. This rejects
/// CR/LF, spaces, fragments, and malformed percent escapes.
fn validate_path(text: &str) -> Result<(), HpackError> {
    if text.is_empty() || text.bytes().any(|byte| byte.is_ascii_control() || byte == b' ') {
        return Err(HpackError::InvalidHeader);
    }
    if text == "*" {
        return Ok(());
    }
    if !text.starts_with('/') {
        return Err(HpackError::InvalidHeader);
    }
    crate::http_types::uri::validate_path(text).map_err(|_| HpackError::InvalidHeader)
}

/// Validates the RFC 8441 `:protocol` pseudo-header value as a token.
fn validate_protocol(text: &str) -> Result<(), HpackError> {
    if text.is_empty() || !text.bytes().all(is_token_byte) {
        return Err(HpackError::InvalidHeader);
    }
    Ok(())
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn is_valid_name(name: &[u8]) -> bool {
    name.iter().all(|byte| {
        matches!(
            byte,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'
                | b'_' | b'`' | b'|' | b'~' | b'0'..=b'9' | b'a'..=b'z' | b':'
        )
    })
}

fn is_forbidden_response_header(name: &[u8], _value: &[u8]) -> bool {
    matches!(
        name,
        b"connection" | b"proxy-connection" | b"keep-alive" | b"transfer-encoding" | b"upgrade" | b"te"
    )
}

fn is_forbidden_request_header(name: &[u8], value: &[u8]) -> bool {
    matches!(
        name,
        b"connection" | b"proxy-connection" | b"keep-alive" | b"transfer-encoding" | b"upgrade"
    ) || (name == b"te" && !value.eq_ignore_ascii_case(b"trailers"))
}

fn static_full_match(name: &[u8], value: &[u8]) -> Option<usize> {
    HPACK_STATIC
        .iter()
        .position(|(static_name, static_value)| {
            static_name.as_bytes().eq_ignore_ascii_case(name) && static_value.as_bytes() == value
        })
        .map(|index| index + 1)
}

fn static_name_match(name: &[u8]) -> Option<usize> {
    HPACK_STATIC
        .iter()
        .position(|(static_name, _)| static_name.as_bytes().eq_ignore_ascii_case(name))
        .map(|index| index + 1)
}

fn encode_integer(out: &mut BytesMut, mut value: u64, prefix_bits: u32, prefix: u8) {
    let max = (1u64 << prefix_bits) - 1;
    if value < max {
        out.put_u8(prefix | value as u8);
        return;
    }
    out.put_u8(prefix | max as u8);
    value -= max;
    while value >= 128 {
        out.put_u8((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.put_u8(value as u8);
}

fn encode_string(out: &mut BytesMut, value: &[u8]) {
    encode_integer(out, value.len() as u64, 7, 0x00);
    out.extend_from_slice(value);
}

fn decode_integer(data: &[u8], pos: usize, prefix_bits: u32) -> Result<(u64, usize), HpackError> {
    let first = *data.get(pos).ok_or(HpackError::Truncated)?;
    let max = (1u64 << prefix_bits) - 1;
    let value = (first as u64) & max;
    if value < max {
        return Ok((value, 1));
    }
    let mut value = max;
    let mut shift = 0u32;
    let mut cursor = pos + 1;
    loop {
        let byte = *data.get(cursor).ok_or(HpackError::Truncated)?;
        cursor += 1;
        if shift > 56 {
            return Err(HpackError::BadInteger);
        }
        value = value
            .checked_add(((byte & 0x7f) as u64) << shift)
            .ok_or(HpackError::BadInteger)?;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    Ok((value, cursor - pos))
}

fn decode_string(data: &[u8], pos: usize, max_output: usize) -> Result<(Vec<u8>, usize), HpackError> {
    let first = *data.get(pos).ok_or(HpackError::Truncated)?;
    let huffman = first & 0x80 != 0;
    let (length, prefix_len) = decode_integer(data, pos, 7)?;
    let start = pos + prefix_len;
    let length = usize::try_from(length).map_err(|_| HpackError::BadInteger)?;
    let end = start.checked_add(length).ok_or(HpackError::BadInteger)?;
    if end > data.len() {
        return Err(HpackError::Truncated);
    }
    let raw = &data[start..end];
    let value = if huffman {
        huffman::decode(raw, max_output).map_err(|_| HpackError::Huffman)?
    } else {
        if raw.len() > max_output {
            return Err(HpackError::HeaderTooLarge {
                limit: max_output,
            });
        }
        raw.to_vec()
    };
    Ok((value, end - pos))
}

trait AsciiExt {
    fn from_ascii(value: &[u8]) -> Result<u16, ()>;
}

impl AsciiExt for u16 {
    fn from_ascii(value: &[u8]) -> Result<u16, ()> {
        let mut out = 0u16;
        for byte in value {
            out = out * 10 + (*byte - b'0') as u16;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(fields: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut encoder = HpackEncoder::new();
        encoder.encode(fields).to_vec()
    }

    #[test]
    fn decodes_static_status() {
        let mut decoder = HpackDecoder::default();
        let (status, headers) = decoder.decode_response(&[0x88]).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert!(headers.is_empty());
    }

    #[test]
    fn round_trips_request_headers() {
        let block = response(&[
            (b":method", b"POST"),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
            (b":path", b"/upload"),
            (b"user-agent", b"stdx"),
            (b"content-length", b"424242"),
        ]);
        let mut decoder = HpackDecoder::default();
        let head = decoder.decode_request(&block).unwrap();
        assert_eq!(head.method, Method::POST);
        assert_eq!(head.scheme.as_deref(), Some("https"));
        assert_eq!(head.authority.as_deref(), Some("example.com"));
        assert_eq!(head.path, "/upload");
        assert_eq!(head.headers.get("user-agent").unwrap(), "stdx");
        assert_eq!(head.headers.get("content-length").unwrap(), "424242");
    }

    #[test]
    fn plain_connect_decodes_without_path() {
        let block = response(&[(b":method", b"CONNECT"), (b":authority", b"example.com:443")]);
        let mut decoder = HpackDecoder::default();
        let head = decoder.decode_request(&block).unwrap();
        assert_eq!(head.method, Method::CONNECT);
        assert_eq!(head.path, "/");
    }

    #[test]
    fn plain_connect_rejects_path_and_scheme() {
        for extra in [(b":path".as_slice(), b"/".as_slice()), (b":scheme", b"https")] {
            let fields = [
                (b":method".as_slice(), b"CONNECT".as_slice()),
                (b":authority", b"example.com:443"),
                extra,
            ];
            let block = response(&fields);
            let mut decoder = HpackDecoder::default();
            assert!(matches!(decoder.decode_request(&block), Err(HpackError::InvalidHeader)));
        }
    }

    #[test]
    fn rejects_request_without_method() {
        let block = response(&[(b":scheme", b"https"), (b":path", b"/")]);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_request(&block), Err(HpackError::MissingMethod)));
    }

    #[test]
    fn rejects_pseudo_header_after_regular_header() {
        let block = response(&[
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":path", b"/"),
            (b"accept", b"*/*"),
            (b":authority", b"example.com"),
        ]);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_request(&block), Err(HpackError::InvalidHeader)));
    }

    #[test]
    fn decodes_literal_response_header() {
        let wire = response(&[(b":status", b"200"), (b"content-type", b"text/plain")]);
        let mut decoder = HpackDecoder::default();
        let (status, headers) = decoder.decode_response(&wire).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("content-type").unwrap(), "text/plain");
    }

    #[test]
    fn rejects_missing_dynamic_reference() {
        let mut decoder = HpackDecoder::default();
        // Indexed field with index 62 (the first dynamic entry) before any
        // dynamic entry has been inserted.
        assert!(matches!(decoder.decode_response(&[0xBE]), Err(HpackError::InvalidIndex)));
    }

    fn dynamic_table_block() -> Vec<u8> {
        let mut out = BytesMut::new();
        // Dynamic table size update to 256 bytes.
        encode_integer(&mut out, 256, 5, 0x20);
        // :status: 200 (static index 8).
        out.put_u8(0x88);
        // Literal with incremental indexing, new name, value "one".
        out.put_u8(0x40);
        encode_string(&mut out, b"x-dynamic");
        encode_string(&mut out, b"one");
        out.to_vec()
    }

    #[test]
    fn uses_dynamic_table_across_header_blocks() {
        let mut decoder = HpackDecoder::default();
        let (status, headers) = decoder.decode_response(&dynamic_table_block()).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("x-dynamic").unwrap(), "one");

        // Index 62 is the most recently inserted dynamic entry.
        let mut second = BytesMut::new();
        encode_integer(&mut second, 256, 5, 0x20);
        second.put_u8(0x88);
        second.put_u8(0xBE);
        let (status, headers) = decoder.decode_response(&second).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("x-dynamic").unwrap(), "one");
    }

    #[test]
    fn dynamic_table_size_update_must_be_first() {
        let mut block = BytesMut::from(&dynamic_table_block()[..]);
        // Append a size update after a field.
        encode_integer(&mut block, 128, 5, 0x20);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_response(&block), Err(HpackError::BadPrefix)));
    }

    #[test]
    fn rejects_oversized_dynamic_table_update() {
        let mut block = BytesMut::new();
        encode_integer(&mut block, (DEFAULT_MAX_DYNAMIC_TABLE_SIZE + 1) as u64, 5, 0x20);
        block.put_u8(0x88);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(
            decoder.decode_response(&block),
            Err(HpackError::DynamicTableSizeUnsupported)
        ));
    }

    #[test]
    fn dynamic_table_evicts_oldest_entries() {
        let mut block = BytesMut::new();
        // Each entry is name + value + 32. x-first is 40 bytes and x-second
        // is 41 bytes, so a 80-byte table must evict the older entry.
        encode_integer(&mut block, 80, 5, 0x20);
        block.put_u8(0x88);
        block.put_u8(0x40);
        encode_string(&mut block, b"x-first");
        encode_string(&mut block, b"1");
        block.put_u8(0x40);
        encode_string(&mut block, b"x-second");
        encode_string(&mut block, b"2");

        let mut decoder = HpackDecoder::default();
        let (_, headers) = decoder.decode_response(&block).unwrap();
        assert_eq!(headers.get("x-first").unwrap(), "1");
        assert_eq!(headers.get("x-second").unwrap(), "2");

        // Index 62 is x-second; index 63 (x-first) was evicted.
        let mut lookup = BytesMut::new();
        encode_integer(&mut lookup, 80, 5, 0x20);
        lookup.put_u8(0x88);
        lookup.put_u8(0xBE);
        let (_, headers) = decoder.decode_response(&lookup).unwrap();
        assert_eq!(headers.get("x-second").unwrap(), "2");

        let mut stale = BytesMut::new();
        encode_integer(&mut stale, 80, 5, 0x20);
        stale.put_u8(0x88);
        stale.put_u8(0xBF);
        assert!(matches!(decoder.decode_response(&stale), Err(HpackError::InvalidIndex)));
    }

    #[test]
    fn request_te_trailers_is_allowed() {
        let block = response(&[
            (b":method", b"POST"),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
            (b":path", b"/svc"),
            (b"te", b"trailers"),
        ]);
        let mut decoder = HpackDecoder::default();
        decoder.decode_request(&block).unwrap();

        let block = response(&[
            (b":method", b"POST"),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
            (b":path", b"/svc"),
            (b"te", b"gzip"),
        ]);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_request(&block), Err(HpackError::InvalidHeader)));
    }

    #[test]
    fn rejects_leading_and_trailing_whitespace() {
        let block = response(&[(b":status", b"200"), (b"x-padded", b" value ")]);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_response(&block), Err(HpackError::InvalidHeader)));
    }

    #[test]
    fn rejects_uppercase_name() {
        let wire = response(&[(b":status", b"200"), (b"X-Upper", b"value")]);
        let mut decoder = HpackDecoder::default();
        assert!(decoder.decode_response(&wire).is_err());
    }

    #[test]
    fn rejects_oversized_list() {
        let wire = response(&[(b":status", b"200"), (b"x-long", &[b'a'; 1024])]);
        let mut decoder = HpackDecoder::new(128, 16);
        assert!(matches!(
            decoder.decode_response(&wire),
            Err(HpackError::HeaderTooLarge { .. }) | Err(HpackError::TooManyFields { .. })
        ));
    }

    #[test]
    fn typical_response_allocation_budget() {
        let fields: Vec<(&[u8], &[u8])> = vec![
            (b":status", b"200"),
            (b"date", b"Mon, 01 Jan 2026 00:00:00 GMT"),
            (b"content-type", b"application/json"),
            (b"content-length", b"1234"),
            (b"server", b"example"),
            (b"cache-control", b"no-cache"),
            (b"etag", b"abc123"),
            (b"vary", b"accept-encoding"),
            (b"x-request-id", b"0123456789"),
            (b"set-cookie", b"a=b"),
        ];
        let block = HpackEncoder::new().encode(&fields);
        let mut decoder = HpackDecoder::default();
        let ((), counters) = alloc_counter::measure(|| {
            decoder.decode_response(&block).unwrap();
        });
        assert!(
            counters.calls <= 23,
            "HPACK decoded a typical response with {} allocations",
            counters.calls
        );
    }

    #[test]
    fn dynamic_name_references_do_not_copy_the_name() {
        let mut decoder = HpackDecoder::default();
        let mut first = BytesMut::new();
        first.extend_from_slice(&[0x88, 0x40]);
        encode_string(&mut first, b"x-dynamic-name");
        encode_string(&mut first, b"value");
        decoder.decode_response(&first).unwrap();

        let mut second = BytesMut::new();
        second.extend_from_slice(&[0x88]);
        for _ in 0..8 {
            second.extend_from_slice(&[0xBE]);
        }
        let (_, counters) = alloc_counter::measure(|| {
            decoder.decode_response(&second).unwrap();
        });
        assert!(counters.calls <= 12, "dynamic references allocated {} times", counters.calls);
    }

    #[test]
    fn oversized_field_count_is_an_error_not_a_panic() {
        let mut fields: Vec<(Vec<u8>, Vec<u8>)> = vec![(b":status".to_vec(), b"200".to_vec())];
        for index in 0..33_000 {
            fields.push((format!("x-{index}").into_bytes(), Vec::new()));
        }
        let refs: Vec<(&[u8], &[u8])> = fields
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice()))
            .collect();
        let block = HpackEncoder::new().encode(&refs);
        let mut decoder = HpackDecoder::new(8 * 1024 * 1024, 40_000);
        assert!(decoder.decode_response(&block).is_err());
    }

    #[test]
    fn discard_advances_the_dynamic_table() {
        let mut decoder = HpackDecoder::default();
        // Decode the block only for state, as the driver does for a stream
        // that the caller has already cancelled.
        decoder.decode_discard(&dynamic_table_block()).unwrap();

        let mut second = BytesMut::new();
        encode_integer(&mut second, 256, 5, 0x20);
        second.put_u8(0x88);
        second.put_u8(0xBE);
        let (status, headers) = decoder.decode_response(&second).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("x-dynamic").unwrap(), "one");
    }

    #[test]
    fn discard_does_not_apply_header_list_limits() {
        let mut fields = Vec::new();
        for index in 0..200 {
            fields.push((format!("x-{index}").into_bytes(), Vec::new()));
        }
        let refs: Vec<(&[u8], &[u8])> = fields
            .iter()
            .map(|(name, value)| (name.as_slice(), value.as_slice()))
            .collect();
        let block = HpackEncoder::new().encode(&refs);
        let mut decoder = HpackDecoder::new(128, 4);
        // Collecting rejects the block, but discarding must consume it so a
        // later block still decodes against the same compression context.
        assert!(decoder.decode_response(&block).is_err());
        let mut decoder = HpackDecoder::new(128, 4);
        decoder.decode_discard(&block).unwrap();
    }

    #[test]
    fn rejects_crlf_in_path_pseudo_header() {
        let block = response(&[(b":method", b"GET"), (b":scheme", b"https"), (b":path", b"/a\r\nx")]);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_request(&block), Err(HpackError::InvalidHeader)));
    }

    #[test]
    fn rejects_request_without_path() {
        let block = response(&[
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
        ]);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_request(&block), Err(HpackError::InvalidHeader)));
    }

    #[test]
    fn rejects_status_after_regular_field() {
        let block = response(&[(b"content-type", b"text/plain"), (b":status", b"200")]);
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_response(&block), Err(HpackError::InvalidHeader)));
    }

    #[test]
    fn never_indexed_literal_does_not_update_the_table() {
        // :status 200, then a never-indexed literal with a new name.
        let mut block = vec![0x88, 0x10, 0x07];
        block.extend_from_slice(b"x-never");
        block.push(0x05);
        block.extend_from_slice(b"value");
        let mut decoder = HpackDecoder::default();
        let (status, headers) = decoder.decode_response(&block).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("x-never").unwrap(), "value");
        // Dynamic index 62 must still be empty.
        assert!(matches!(decoder.decode_response(&[0x88, 0xBE]), Err(HpackError::InvalidIndex)));
    }

    #[test]
    fn rejects_overlong_integers() {
        // Indexed field with a continuation chain longer than is meaningful.
        let block = [0xff, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00];
        let mut decoder = HpackDecoder::default();
        assert!(matches!(decoder.decode_response(&block), Err(HpackError::BadInteger)));
    }

    #[test]
    fn rfc7541_c1_integer_examples() {
        let mut out = BytesMut::new();
        encode_integer(&mut out, 10, 5, 0);
        assert_eq!(&out[..], &[0x0a]);
        assert_eq!(decode_integer(&out, 0, 5).unwrap(), (10, 1));

        out.clear();
        encode_integer(&mut out, 1337, 5, 0);
        assert_eq!(&out[..], &[0x1f, 0x9a, 0x0a]);
        assert_eq!(decode_integer(&out, 0, 5).unwrap(), (1337, 3));

        out.clear();
        encode_integer(&mut out, 42, 8, 0);
        assert_eq!(&out[..], &[0x2a]);
    }

    #[test]
    fn rfc7541_c2_single_field_representations() {
        // C.2.1: literal with incremental indexing.
        let c21 = [
            0x40, 0x0a, b'c', b'u', b's', b't', b'o', b'm', b'-', b'k', b'e', b'y', 0x0d, b'c', b'u', b's', b't', b'o',
            b'm', b'-', b'h', b'e', b'a', b'd', b'e', b'r',
        ];
        let mut decoder = HpackDecoder::default();
        let fields = decoder.decode_fields(&c21).unwrap();
        assert_eq!(fields[0].0.as_ref(), b"custom-key");
        assert_eq!(&fields[0].1[..], b"custom-header");

        // C.2.2: literal without indexing.
        let c22 = [
            0x04, 0x0c, b'/', b's', b'a', b'm', b'p', b'l', b'e', b'/', b'p', b'a', b't', b'h',
        ];
        let mut decoder = HpackDecoder::default();
        let fields = decoder.decode_fields(&c22).unwrap();
        assert_eq!(fields[0].0.as_ref(), b":path");
        assert_eq!(&fields[0].1[..], b"/sample/path");
        assert!(matches!(decoder.decode_response(&[0x88, 0xBE]), Err(HpackError::InvalidIndex)));

        // C.2.4: indexed field.
        let mut decoder = HpackDecoder::default();
        let fields = decoder.decode_fields(&[0x82]).unwrap();
        assert_eq!(fields[0].0.as_ref(), b":method");
        assert_eq!(&fields[0].1[..], b"GET");
    }

    fn decode_rfc_request_sequence(blocks: &[&[u8]], expected: &[&[(&str, &str)]]) {
        let mut decoder = HpackDecoder::default();
        for (block, fields) in blocks.iter().zip(expected) {
            let head = decoder.decode_request(block).unwrap();
            for (name, value) in *fields {
                if *name == ":method" {
                    assert_eq!(head.method.as_str(), *value);
                } else if *name == ":scheme" {
                    assert_eq!(head.scheme.as_deref(), Some(*value));
                } else if *name == ":path" {
                    assert_eq!(head.path, *value);
                } else if *name == ":authority" {
                    assert_eq!(head.authority.as_deref(), Some(*value));
                } else {
                    assert_eq!(head.headers.get(*name).unwrap(), *value);
                }
            }
        }
    }

    #[test]
    fn rfc7541_c3_requests_without_huffman() {
        let first = [
            0x82, 0x86, 0x84, 0x41, 0x0f, b'w', b'w', b'w', b'.', b'e', b'x', b'a', b'm', b'p', b'l', b'e', b'.', b'c',
            b'o', b'm',
        ];
        let second = [
            0x82, 0x86, 0x84, 0xbe, 0x58, 0x08, b'n', b'o', b'-', b'c', b'a', b'c', b'h', b'e',
        ];
        let third = [
            0x82, 0x87, 0x85, 0xbf, 0x40, 0x0a, b'c', b'u', b's', b't', b'o', b'm', b'-', b'k', b'e', b'y', 0x0c, b'c',
            b'u', b's', b't', b'o', b'm', b'-', b'v', b'a', b'l', b'u', b'e',
        ];
        decode_rfc_request_sequence(
            &[&first, &second, &third],
            &[
                &[
                    (":method", "GET"),
                    (":scheme", "http"),
                    (":path", "/"),
                    (":authority", "www.example.com"),
                ],
                &[
                    (":method", "GET"),
                    (":scheme", "http"),
                    (":path", "/"),
                    (":authority", "www.example.com"),
                    ("cache-control", "no-cache"),
                ],
                &[
                    (":method", "GET"),
                    (":scheme", "https"),
                    (":path", "/index.html"),
                    (":authority", "www.example.com"),
                    ("custom-key", "custom-value"),
                ],
            ],
        );
    }

    #[test]
    fn rfc7541_c4_requests_with_huffman() {
        // RFC 7541, Appendix C.4.
        let first = [
            0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
        ];
        let second = [0x82, 0x86, 0x84, 0xbe, 0x58, 0x86, 0xa8, 0xeb, 0x10, 0x64, 0x9c, 0xbf];
        let third = [
            0x82, 0x87, 0x85, 0xbf, 0x40, 0x88, 0x25, 0xa8, 0x49, 0xe9, 0x5b, 0xa9, 0x7d, 0x7f, 0x89, 0x25, 0xa8, 0x49,
            0xe9, 0x5b, 0xb8, 0xe8, 0xb4, 0xbf,
        ];
        decode_rfc_request_sequence(
            &[&first, &second, &third],
            &[
                &[
                    (":method", "GET"),
                    (":scheme", "http"),
                    (":path", "/"),
                    (":authority", "www.example.com"),
                ],
                &[
                    (":method", "GET"),
                    (":scheme", "http"),
                    (":path", "/"),
                    (":authority", "www.example.com"),
                    ("cache-control", "no-cache"),
                ],
                &[
                    (":method", "GET"),
                    (":scheme", "https"),
                    (":path", "/index.html"),
                    (":authority", "www.example.com"),
                    ("custom-key", "custom-value"),
                ],
            ],
        );
    }

    fn decode_rfc_response_sequence(blocks: &[&[u8]], statuses: &[u16], table_size: usize) {
        let mut decoder = HpackDecoder::with_table_size(64 * 1024, 128, table_size);
        for (block, status) in blocks.iter().zip(statuses) {
            let (decoded, headers) = decoder.decode_response(block).unwrap();
            assert_eq!(decoded.as_u16(), *status);
            assert_eq!(headers.get("cache-control").unwrap(), "private");
            assert_eq!(headers.get("location").unwrap(), "https://www.example.com");
        }
    }

    #[test]
    fn rfc7541_c5_responses_without_huffman() {
        // RFC 7541, Appendix C.5. The RFC uses a 256-byte table.
        let first = [
            0x48, 0x03, b'3', b'0', b'2', 0x58, 0x07, b'p', b'r', b'i', b'v', b'a', b't', b'e', 0x61, 0x1d, b'M', b'o',
            b'n', b',', b' ', b'2', b'1', b' ', b'O', b'c', b't', b' ', b'2', b'0', b'1', b'3', b' ', b'2', b'0', b':',
            b'1', b'3', b':', b'2', b'1', b' ', b'G', b'M', b'T', 0x6e, 0x17, b'h', b't', b't', b'p', b's', b':', b'/',
            b'/', b'w', b'w', b'w', b'.', b'e', b'x', b'a', b'm', b'p', b'l', b'e', b'.', b'c', b'o', b'm',
        ];
        let second = [0x48, 0x03, b'3', b'0', b'7', 0xc1, 0xc0, 0xbf];
        let third = [
            0x88, 0xc1, 0x61, 0x1d, b'M', b'o', b'n', b',', b' ', b'2', b'1', b' ', b'O', b'c', b't', b' ', b'2', b'0',
            b'1', b'3', b' ', b'2', b'0', b':', b'1', b'3', b':', b'2', b'2', b' ', b'G', b'M', b'T', 0xc0, 0x5a, 0x04,
            b'g', b'z', b'i', b'p', 0x77, 0x38, b'f', b'o', b'o', b'=', b'A', b'S', b'D', b'J', b'K', b'H', b'Q', b'K',
            b'B', b'Z', b'X', b'O', b'Q', b'W', b'E', b'O', b'P', b'I', b'U', b'A', b'X', b'Q', b'W', b'E', b'O', b'I',
            b'U', b';', b' ', b'm', b'a', b'x', b'-', b'a', b'g', b'e', b'=', b'3', b'6', b'0', b'0', b';', b' ', b'v',
            b'e', b'r', b's', b'i', b'o', b'n', b'=', b'1',
        ];
        decode_rfc_response_sequence(&[&first, &second, &third], &[302, 307, 200], 256);
    }

    #[test]
    fn rfc7541_c6_responses_with_huffman() {
        // RFC 7541, Appendix C.6.
        let first = [
            0x48, 0x82, 0x64, 0x02, 0x58, 0x85, 0xae, 0xc3, 0x77, 0x1a, 0x4b, 0x61, 0x96, 0xd0, 0x7a, 0xbe, 0x94, 0x10,
            0x54, 0xd4, 0x44, 0xa8, 0x20, 0x05, 0x95, 0x04, 0x0b, 0x81, 0x66, 0xe0, 0x82, 0xa6, 0x2d, 0x1b, 0xff, 0x6e,
            0x91, 0x9d, 0x29, 0xad, 0x17, 0x18, 0x63, 0xc7, 0x8f, 0x0b, 0x97, 0xc8, 0xe9, 0xae, 0x82, 0xae, 0x43, 0xd3,
        ];
        let second = [0x48, 0x83, 0x64, 0x0e, 0xff, 0xc1, 0xc0, 0xbf];
        let third = [
            0x88, 0xc1, 0x61, 0x96, 0xd0, 0x7a, 0xbe, 0x94, 0x10, 0x54, 0xd4, 0x44, 0xa8, 0x20, 0x05, 0x95, 0x04, 0x0b,
            0x81, 0x66, 0xe0, 0x84, 0xa6, 0x2d, 0x1b, 0xff, 0xc0, 0x5a, 0x83, 0x9b, 0xd9, 0xab, 0x77, 0xad, 0x94, 0xe7,
            0x82, 0x1d, 0xd7, 0xf2, 0xe6, 0xc7, 0xb3, 0x35, 0xdf, 0xdf, 0xcd, 0x5b, 0x39, 0x60, 0xd5, 0xaf, 0x27, 0x08,
            0x7f, 0x36, 0x72, 0xc1, 0xab, 0x27, 0x0f, 0xb5, 0x29, 0x1f, 0x95, 0x87, 0x31, 0x60, 0x65, 0xc0, 0x03, 0xed,
            0x4e, 0xe5, 0xb1, 0x06, 0x3d, 0x50, 0x07,
        ];
        decode_rfc_response_sequence(&[&first, &second, &third], &[302, 307, 200], 256);
    }
    #[test]
    fn pseudo_random_inputs_do_not_panic() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut decoder = HpackDecoder::default();
        for _ in 0..20_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (state as usize) & 0xff;
            let mut block = vec![0u8; len];
            for byte in &mut block {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (state >> 32) as u8;
            }
            let _ = decoder.decode_response(&block);
            let _ = decoder.decode_trailers(&block);
            let _ = decoder.decode_request(&block);
            let _ = decoder.decode_discard(&block);
        }
        let mut small = HpackDecoder::new(64, 4);
        for _ in 0..2_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (state as usize) & 0x7f;
            let mut block = vec![0u8; len];
            for byte in &mut block {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (state >> 32) as u8;
            }
            let _ = small.decode_response(&block);
        }
    }
}
