//! QPACK (RFC 9204) for HTTP/3.
//!
//! The static table below is the RFC 9204 Appendix A table, indexed from 0.
//!
//! The decoder maintains a bounded dynamic table fed by the peer's encoder
//! stream. The client advertises `SETTINGS_QPACK_MAX_TABLE_CAPACITY = 4096`
//! and `SETTINGS_QPACK_BLOCKED_STREAMS = 0` by default: field sections that
//! reference insertions the decoder has not acknowledged are rejected as a
//! connection error instead of buffering blocked streams. The table can be
//! disabled by advertising a capacity of zero.
//!
//! The encoder remains stateless and only emits static-table references and
//! literals. This avoids section-acknowledgement tracking on the request path
//! and the compression-oracle surface of a shared request table.

use std::collections::VecDeque;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use small_collections::SmallVec;

use crate::{
    http_types::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    huffman,
};

pub(crate) const QPACK_STATIC: &[(&str, &str)] = &[
    (":authority", ""),
    (":path", "/"),
    ("age", "0"),
    ("content-disposition", ""),
    ("content-length", "0"),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("referer", ""),
    ("set-cookie", ""),
    (":method", "CONNECT"),
    (":method", "DELETE"),
    (":method", "GET"),
    (":method", "HEAD"),
    (":method", "OPTIONS"),
    (":method", "POST"),
    (":method", "PUT"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "103"),
    (":status", "200"),
    (":status", "304"),
    (":status", "404"),
    (":status", "503"),
    ("accept", "*/*"),
    ("accept", "application/dns-message"),
    ("accept-encoding", "gzip, deflate, br"),
    ("accept-ranges", "bytes"),
    ("access-control-allow-headers", "cache-control"),
    ("access-control-allow-headers", "content-type"),
    ("access-control-allow-origin", "*"),
    ("cache-control", "max-age=0"),
    ("cache-control", "max-age=2592000"),
    ("cache-control", "max-age=604800"),
    ("cache-control", "no-cache"),
    ("cache-control", "no-store"),
    ("cache-control", "public, max-age=31536000"),
    ("content-encoding", "br"),
    ("content-encoding", "gzip"),
    ("content-type", "application/dns-message"),
    ("content-type", "application/javascript"),
    ("content-type", "application/json"),
    ("content-type", "application/x-www-form-urlencoded"),
    ("content-type", "image/gif"),
    ("content-type", "image/jpeg"),
    ("content-type", "image/png"),
    ("content-type", "text/css"),
    ("content-type", "text/html; charset=utf-8"),
    ("content-type", "text/plain"),
    ("content-type", "text/plain;charset=utf-8"),
    ("range", "bytes=0-"),
    ("strict-transport-security", "max-age=31536000"),
    ("strict-transport-security", "max-age=31536000; includesubdomains"),
    ("strict-transport-security", "max-age=31536000; includesubdomains; preload"),
    ("vary", "accept-encoding"),
    ("vary", "origin"),
    ("x-content-type-options", "nosniff"),
    ("x-xss-protection", "1; mode=block"),
    (":status", "100"),
    (":status", "204"),
    (":status", "206"),
    (":status", "302"),
    (":status", "400"),
    (":status", "403"),
    (":status", "421"),
    (":status", "425"),
    (":status", "500"),
    ("accept-language", ""),
    ("access-control-allow-credentials", "FALSE"),
    ("access-control-allow-credentials", "TRUE"),
    ("access-control-allow-headers", "*"),
    ("access-control-allow-methods", "get"),
    ("access-control-allow-methods", "get, post, options"),
    ("access-control-allow-methods", "options"),
    ("access-control-expose-headers", "content-length"),
    ("access-control-request-headers", "content-type"),
    ("access-control-request-method", "get"),
    ("access-control-request-method", "post"),
    ("alt-svc", "clear"),
    ("authorization", ""),
    (
        "content-security-policy",
        "script-src 'none'; object-src 'none'; base-uri 'none'",
    ),
    ("early-data", "1"),
    ("expect-ct", ""),
    ("forwarded", ""),
    ("if-range", ""),
    ("origin", ""),
    ("purpose", "prefetch"),
    ("server", ""),
    ("timing-allow-origin", "*"),
    ("upgrade-insecure-requests", "1"),
    ("user-agent", ""),
    ("x-forwarded-for", ""),
    ("x-frame-options", "deny"),
    ("x-frame-options", "sameorigin"),
];

/// QPACK decoding errors.
#[derive(Debug, thiserror::Error)]
pub enum QpackError {
    /// The block ended in the middle of a field.
    #[error("truncated QPACK block")]
    Truncated,
    /// An integer is invalid or overflows.
    #[error("invalid QPACK integer")]
    BadInteger,
    /// The representation prefix is invalid.
    #[error("invalid QPACK prefix")]
    BadPrefix,
    /// A dynamic table reference was received while no dynamic table is
    /// available.
    #[error("QPACK dynamic table references are not supported")]
    DynamicTableUnsupported,
    /// A dynamic table reference is invalid, evicted, or above the declared
    /// Required Insert Count.
    #[error("invalid QPACK dynamic table index")]
    InvalidIndex,
    /// The field section needs more insertions than the decoder has received.
    ///
    /// With `SETTINGS_QPACK_BLOCKED_STREAMS = 0` a conformant peer never sends
    /// this, so the caller treats it as a connection error.
    #[error("QPACK field section is blocked on insert count {required_insert_count}")]
    Blocked {
        /// The Required Insert Count of the blocked section.
        required_insert_count: u64,
    },
    /// The encoder stream carried an invalid instruction.
    #[error("invalid QPACK encoder instruction: {0}")]
    EncoderStream(&'static str),
    /// A Huffman string is invalid.
    #[error("invalid QPACK Huffman string")]
    Huffman,
    /// A header field is invalid.
    #[error("invalid QPACK header field")]
    InvalidHeader,
    /// The decoded field list exceeds the configured limit.
    #[error("QPACK header list exceeds {limit} bytes")]
    HeaderTooLarge {
        /// The limit.
        limit: usize,
    },
    /// There are too many fields.
    #[error("too many QPACK header fields (limit {limit})")]
    TooManyFields {
        /// The limit.
        limit: usize,
    },
    /// The response is missing `:status`.
    #[error("HTTP/3 response is missing :status")]
    MissingStatus,
    /// `:status` is invalid or duplicated.
    #[error("invalid HTTP/3 :status")]
    InvalidStatus,
    /// The request is missing `:method`.
    #[error("HTTP/3 request is missing :method")]
    MissingMethod,
}

/// A decoded HTTP/3 request head.
#[derive(Clone, Debug)]
pub struct RequestHead {
    /// The request method.
    pub method: Method,
    /// The `:scheme` pseudo-header, when present.
    pub scheme: Option<String>,
    /// The `:authority` pseudo-header, when present.
    pub authority: Option<String>,
    /// The `:path` pseudo-header, or `/` when omitted.
    pub path: String,
    /// The `:protocol` pseudo-header, used by RFC 8441 extended `CONNECT`.
    pub protocol: Option<String>,
    /// Regular request headers.
    pub headers: HeaderMap,
}

/// QPACK encoder with no dynamic table.
#[derive(Default)]
pub struct QpackEncoder;

impl QpackEncoder {
    /// Creates an encoder.
    pub fn new() -> Self {
        QpackEncoder
    }

    /// Encodes fields with Required Insert Count 0 and Base 0.
    pub fn encode(&mut self, fields: &[(&[u8], &[u8])]) -> BytesMut {
        let mut out = BytesMut::with_capacity(16 + fields.iter().map(|(n, v)| n.len() + v.len()).sum::<usize>());
        out.put_u8(0); // Required Insert Count = 0.
        out.put_u8(0); // Sign = 0, Delta Base = 0.
        for (name, value) in fields {
            if let Some(index) = static_full_match(name, value) {
                encode_integer(&mut out, index as u64, 6, 0xC0);
                continue;
            }
            if let Some(index) = static_name_match(name) {
                // Literal with static name reference, never-indexed (N=1).
                encode_integer(&mut out, index as u64, 4, 0x70);
                encode_string(&mut out, value);
                continue;
            }
            // Literal with literal name.
            let length = name.len() as u64;
            if length < 7 {
                // Literal name, never-indexed (N=1), no Huffman.
                out.put_u8(0x30 | length as u8);
            } else {
                out.put_u8(0x37);
                let mut rest = length - 7;
                while rest >= 128 {
                    out.put_u8((rest & 0x7f) as u8 | 0x80);
                    rest >>= 7;
                }
                out.put_u8(rest as u8);
            }
            out.extend_from_slice(name);
            encode_string(&mut out, value);
        }
        out
    }
}

/// The default dynamic table capacity advertised by the client.
pub const DEFAULT_MAX_TABLE_CAPACITY: usize = 4096;

/// Maximum size of the decoder-instruction queue.
const MAX_INSTRUCTIONS: usize = 64 * 1024;

#[derive(Clone, Debug)]
struct DynamicEntry {
    name: Bytes,
    value: Bytes,
}

#[derive(Clone, Debug, Default)]
struct DynamicTable {
    entries: VecDeque<DynamicEntry>,
    size: usize,
    capacity: usize,
    max_capacity: usize,
    insert_count: u64,
}

impl DynamicTable {
    fn get_abs(&self, absolute: u64) -> Option<&DynamicEntry> {
        if absolute >= self.insert_count {
            return None;
        }
        let len = self.entries.len() as u64;
        if absolute + len < self.insert_count {
            return None;
        }
        let index = absolute - (self.insert_count - len);
        self.entries.get(index as usize)
    }

    fn get_encoder_relative(&self, index: u64) -> Result<&DynamicEntry, QpackError> {
        let absolute = self
            .insert_count
            .checked_sub(index + 1)
            .ok_or(QpackError::EncoderStream("dynamic name index out of range"))?;
        self.get_abs(absolute)
            .ok_or(QpackError::EncoderStream("dynamic name index was evicted"))
    }

    fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.evict();
    }

    fn evict(&mut self) {
        while self.size > self.capacity {
            self.evict_oldest();
        }
    }

    fn evict_oldest(&mut self) {
        let Some(entry) = self.entries.pop_front() else {
            self.size = 0;
            return;
        };
        self.size = self.size.saturating_sub(entry.name.len() + entry.value.len() + 32);
    }

    fn insert(&mut self, name: Bytes, value: Bytes) -> Result<(), QpackError> {
        let entry_size = name.len().saturating_add(value.len()).saturating_add(32);
        if entry_size > self.capacity || entry_size > self.max_capacity {
            return Err(QpackError::EncoderStream("entry exceeds the dynamic table capacity"));
        }
        while self.size.saturating_add(entry_size) > self.capacity {
            if self.entries.is_empty() {
                return Err(QpackError::EncoderStream("dynamic table capacity underflow"));
            }
            self.evict_oldest();
        }
        self.size = self.size.saturating_add(entry_size);
        self.entries.push_back(DynamicEntry {
            name,
            value,
        });
        self.insert_count = self.insert_count.saturating_add(1);
        Ok(())
    }
}

/// A QPACK decoder with a bounded dynamic table.
///
/// One decoder must be shared by every field section on a connection and fed
/// by the peer's encoder stream. [`decode_response`](Self::decode_response)
/// and the other plain methods decode without emitting Section
/// Acknowledgment instructions; use the `_on` variants from a live connection
/// so the peer can release references and evict entries.
#[derive(Clone, Debug)]
pub struct QpackDecoder {
    /// Maximum decoded field-list size (name + value + 32 per field).
    pub max_header_list_size: usize,
    /// Maximum number of fields.
    pub max_fields: usize,
    table: DynamicTable,
    known_received_count: u64,
    encoder_buffer: BytesMut,
    instructions: BytesMut,
    pending_increment: u64,
}

impl Default for QpackDecoder {
    fn default() -> Self {
        QpackDecoder::new(64 * 1024, 128)
    }
}

impl QpackDecoder {
    /// Creates a decoder with the given decoded field-list limits and the
    /// default 4096-byte dynamic table.
    pub fn new(max_header_list_size: usize, max_fields: usize) -> Self {
        Self::with_table_capacity(max_header_list_size, max_fields, DEFAULT_MAX_TABLE_CAPACITY)
    }

    /// Creates a decoder with explicit decoded limits and dynamic-table
    /// capacity.
    ///
    /// `max_table_capacity` must match the `SETTINGS_QPACK_MAX_TABLE_CAPACITY`
    /// value advertised to the peer. A value of zero disables dynamic-table
    /// state and rejects every dynamic reference.
    pub fn with_table_capacity(max_header_list_size: usize, max_fields: usize, max_table_capacity: usize) -> Self {
        QpackDecoder {
            max_header_list_size,
            max_fields,
            table: DynamicTable {
                max_capacity: max_table_capacity,
                ..DynamicTable::default()
            },
            known_received_count: 0,
            encoder_buffer: BytesMut::new(),
            instructions: BytesMut::new(),
            pending_increment: 0,
        }
    }

    /// Returns the advertised dynamic table capacity.
    pub fn max_table_capacity(&self) -> usize {
        self.table.max_capacity
    }

    /// Returns the number of entries received on the encoder stream.
    pub fn insert_count(&self) -> u64 {
        self.table.insert_count
    }

    /// Returns the current encoder-known received count.
    pub fn known_received_count(&self) -> u64 {
        self.known_received_count
    }

    /// Feeds bytes from the peer's QPACK encoder stream.
    ///
    /// Instructions may be split across calls. Returns
    /// [`QpackError::EncoderStream`] for an invalid instruction; the caller
    /// must close the connection with `QPACK_ENCODER_STREAM_ERROR`.
    pub fn feed_encoder_stream(&mut self, data: &[u8]) -> Result<(), QpackError> {
        let limit = self.table.max_capacity.max(4096).saturating_add(128);
        self.encoder_buffer.extend_from_slice(data);
        // Parse complete instructions before enforcing the bound so a valid
        // batch of small inserts is not mistaken for one oversized instruction.
        loop {
            let parsed = parse_encoder_instruction(&mut self.table, &self.encoder_buffer)?;
            let Some(parsed) = parsed else {
                break;
            };
            self.encoder_buffer.advance(parsed.consumed);
            self.pending_increment = self.pending_increment.saturating_add(parsed.inserted);
        }
        if self.encoder_buffer.len() > limit {
            return Err(QpackError::EncoderStream("encoder instruction exceeds the table capacity"));
        }
        if self.pending_increment > 0 {
            let increment = self.pending_increment;
            self.pending_increment = 0;
            encode_integer(&mut self.instructions, increment, 6, 0x00);
            self.known_received_count = self.known_received_count.saturating_add(increment);
        }
        if self.instructions.len() > MAX_INSTRUCTIONS {
            return Err(QpackError::EncoderStream("decoder instruction queue overflow"));
        }
        Ok(())
    }

    /// Returns and clears the decoder instructions produced so far.
    pub fn take_instructions(&mut self) -> BytesMut {
        std::mem::replace(&mut self.instructions, BytesMut::new())
    }

    /// Emits Stream Cancellation for a stream that will not be decoded.
    pub fn cancel_stream(&mut self, stream_id: u64) {
        encode_integer(&mut self.instructions, stream_id, 6, 0x40);
    }

    /// Decodes an HTTP/3 response field section.
    pub fn decode_response(&mut self, block: &[u8]) -> Result<(StatusCode, HeaderMap), QpackError> {
        self.decode_response_inner(block, None)
    }

    /// Decodes an HTTP/3 response field section and acknowledges it.
    pub fn decode_response_on(&mut self, stream_id: u64, block: &[u8]) -> Result<(StatusCode, HeaderMap), QpackError> {
        self.decode_response_inner(block, Some(stream_id))
    }

    fn decode_response_inner(
        &mut self,
        block: &[u8],
        stream_id: Option<u64>,
    ) -> Result<(StatusCode, HeaderMap), QpackError> {
        let (fields, required_insert_count) = self.decode_fields(block)?;
        let mut status = None;
        let mut headers = HeaderMap::with_capacity(self.max_fields.min(16));
        let mut seen_regular = false;

        for (name, value) in fields {
            if name.first() == Some(&b':') {
                if seen_regular || name.as_ref() != b":status" {
                    return Err(QpackError::InvalidHeader);
                }
                if status.is_some() {
                    return Err(QpackError::InvalidStatus);
                }
                if value.len() != 3 || !value.iter().all(|byte| byte.is_ascii_digit()) {
                    return Err(QpackError::InvalidStatus);
                }
                let mut code = 0u16;
                for byte in &value {
                    code = code * 10 + (*byte - b'0') as u16;
                }
                status = Some(StatusCode::from_u16(code).map_err(|_| QpackError::InvalidStatus)?);
                continue;
            }

            seen_regular = true;
            validate_header(&name, &value, is_forbidden_response_header)?;
            let name = header_name(name)?;
            let value = HeaderValue::from_maybe_shared(value).map_err(|_| QpackError::InvalidHeader)?;
            headers.try_append(name, value).map_err(|_| QpackError::InvalidHeader)?;
        }

        let status = status.ok_or(QpackError::MissingStatus)?;
        self.acknowledge(stream_id, required_insert_count);
        Ok((status, headers))
    }

    /// Decodes an HTTP/3 trailer field section.
    pub fn decode_trailers(&mut self, block: &[u8]) -> Result<HeaderMap, QpackError> {
        self.decode_trailers_inner(block, None)
    }

    /// Decodes a trailer field section and acknowledges it.
    pub fn decode_trailers_on(&mut self, stream_id: u64, block: &[u8]) -> Result<HeaderMap, QpackError> {
        self.decode_trailers_inner(block, Some(stream_id))
    }

    fn decode_trailers_inner(&mut self, block: &[u8], stream_id: Option<u64>) -> Result<HeaderMap, QpackError> {
        let (fields, required_insert_count) = self.decode_fields(block)?;
        let mut headers = HeaderMap::with_capacity(self.max_fields.min(16));
        for (name, value) in fields {
            if name.first() == Some(&b':') {
                return Err(QpackError::InvalidHeader);
            }
            validate_header(&name, &value, is_forbidden_response_header)?;
            let name = header_name(name)?;
            let value = HeaderValue::from_maybe_shared(value).map_err(|_| QpackError::InvalidHeader)?;
            headers.try_append(name, value).map_err(|_| QpackError::InvalidHeader)?;
        }
        self.acknowledge(stream_id, required_insert_count);
        Ok(headers)
    }

    /// Decodes an HTTP/3 request field section.
    pub fn decode_request(&mut self, block: &[u8]) -> Result<RequestHead, QpackError> {
        self.decode_request_inner(block, None)
    }

    /// Decodes an HTTP/3 request field section and acknowledges it.
    pub fn decode_request_on(&mut self, stream_id: u64, block: &[u8]) -> Result<RequestHead, QpackError> {
        self.decode_request_inner(block, Some(stream_id))
    }

    fn decode_request_inner(&mut self, block: &[u8], stream_id: Option<u64>) -> Result<RequestHead, QpackError> {
        let (fields, required_insert_count) = self.decode_fields(block)?;
        let mut method = None;
        let mut scheme = None;
        let mut authority = None;
        let mut path = None;
        let mut protocol = None;
        let mut headers = HeaderMap::with_capacity(self.max_fields.min(16));
        let mut seen_regular = false;

        for (name, value) in fields {
            if name.first() == Some(&b':') {
                if seen_regular {
                    return Err(QpackError::InvalidHeader);
                }
                let text = std::str::from_utf8(&value)
                    .map_err(|_| QpackError::InvalidHeader)?
                    .to_owned();
                match name.as_ref() {
                    b":method" => {
                        if method.is_some() {
                            return Err(QpackError::InvalidHeader);
                        }
                        method = Some(Method::from_bytes(text.as_bytes()).map_err(|_| QpackError::InvalidHeader)?);
                    }
                    b":scheme" => {
                        validate_scheme(&text)?;
                        if scheme.replace(text).is_some() {
                            return Err(QpackError::InvalidHeader);
                        }
                    }
                    b":authority" => {
                        validate_authority(&text)?;
                        if authority.replace(text).is_some() {
                            return Err(QpackError::InvalidHeader);
                        }
                    }
                    b":path" => {
                        validate_path(&text)?;
                        if path.replace(text).is_some() {
                            return Err(QpackError::InvalidHeader);
                        }
                    }
                    b":protocol" => {
                        validate_protocol(&text)?;
                        if protocol.replace(text).is_some() {
                            return Err(QpackError::InvalidHeader);
                        }
                    }
                    _ => return Err(QpackError::InvalidHeader),
                }
                continue;
            }

            seen_regular = true;
            validate_header(&name, &value, is_forbidden_request_header)?;
            let name = header_name(name)?;
            let value = HeaderValue::from_maybe_shared(value).map_err(|_| QpackError::InvalidHeader)?;
            headers.try_append(name, value).map_err(|_| QpackError::InvalidHeader)?;
        }

        let method = method.ok_or(QpackError::MissingMethod)?;
        let extended_connect = method == Method::CONNECT && protocol.is_some();
        let plain_connect = method == Method::CONNECT && protocol.is_none();
        if plain_connect {
            if scheme.is_some() || path.is_some() || authority.is_none() {
                return Err(QpackError::InvalidHeader);
            }
        } else {
            if scheme.is_none() || path.is_none() {
                return Err(QpackError::InvalidHeader);
            }
            if extended_connect && authority.is_none() {
                return Err(QpackError::InvalidHeader);
            }
        }
        if protocol.is_some() && method != Method::CONNECT {
            return Err(QpackError::InvalidHeader);
        }

        self.acknowledge(stream_id, required_insert_count);
        Ok(RequestHead {
            method,
            scheme,
            authority,
            path: path.unwrap_or_else(|| "/".into()),
            protocol,
            headers,
        })
    }

    fn acknowledge(&mut self, stream_id: Option<u64>, required_insert_count: u64) {
        if required_insert_count == 0 {
            return;
        }
        if let Some(stream_id) = stream_id {
            encode_integer(&mut self.instructions, stream_id, 7, 0x80);
            self.known_received_count = self.known_received_count.max(required_insert_count);
        }
    }

    fn decode_fields(&mut self, block: &[u8]) -> Result<(SmallVec<(Bytes, Bytes), 16>, u64), QpackError> {
        let mut pos = 0usize;
        let (encoded_insert_count, consumed) = decode_integer(block, pos, 8)?;
        pos += consumed;
        let required_insert_count =
            decode_required_insert_count(encoded_insert_count, self.table.insert_count, self.table.max_capacity)?;
        if required_insert_count > self.table.insert_count {
            if self.table.max_capacity == 0 {
                return Err(QpackError::DynamicTableUnsupported);
            }
            return Err(QpackError::Blocked {
                required_insert_count,
            });
        }

        let first = *block.get(pos).ok_or(QpackError::Truncated)?;
        let sign = first & 0x80 != 0;
        let (delta_base, consumed) = decode_integer(block, pos, 7)?;
        pos += consumed;
        let base = if sign {
            if required_insert_count <= delta_base {
                return Err(QpackError::BadPrefix);
            }
            required_insert_count - delta_base - 1
        } else {
            required_insert_count
                .checked_add(delta_base)
                .ok_or(QpackError::BadInteger)?
        };

        let mut size = 0usize;
        let mut fields: SmallVec<(Bytes, Bytes), 16> = SmallVec::new();
        while pos < block.len() {
            let first = block[pos];
            let (name, value, consumed) = if first & 0x80 != 0 {
                let static_table = first & 0x40 != 0;
                let (index, consumed) = decode_integer(block, pos, 6)?;
                if static_table {
                    let (name, value) = static_entry(index)?;
                    (
                        Bytes::from_static(name.as_bytes()),
                        Bytes::from_static(value.as_bytes()),
                        consumed,
                    )
                } else {
                    let entry = self.dynamic_entry(index, base, required_insert_count)?;
                    (entry.name.clone(), entry.value.clone(), consumed)
                }
            } else if first & 0x40 != 0 {
                let static_table = first & 0x10 != 0;
                let (index, consumed) = decode_integer(block, pos, 4)?;
                let name = if static_table {
                    Bytes::from_static(static_entry(index)?.0.as_bytes())
                } else {
                    self.dynamic_entry(index, base, required_insert_count)?.name.clone()
                };
                let (value, value_len) = decode_string_at(block, pos + consumed, self.remaining(size))?;
                (name, value, consumed + value_len)
            } else if first & 0x20 != 0 {
                let (name, name_len) = decode_string_prefixed(block, pos, 3, self.remaining(size))?;
                let (value, value_len) = decode_string_at(block, pos + name_len, self.remaining(size))?;
                (Bytes::from(name), value, name_len + value_len)
            } else if first & 0x10 != 0 {
                // Indexed field line with post-Base index.
                let (index, consumed) = decode_integer(block, pos, 4)?;
                let absolute = base.checked_add(index).ok_or(QpackError::InvalidIndex)?;
                let entry = self.dynamic_entry_absolute(absolute, required_insert_count)?;
                (entry.name.clone(), entry.value.clone(), consumed)
            } else {
                // Literal field line with post-Base name reference.
                let (index, consumed) = decode_integer(block, pos, 3)?;
                let absolute = base.checked_add(index).ok_or(QpackError::InvalidIndex)?;
                let name = self
                    .dynamic_entry_absolute(absolute, required_insert_count)?
                    .name
                    .clone();
                let (value, value_len) = decode_string_at(block, pos + consumed, self.remaining(size))?;
                (name, value, consumed + value_len)
            };

            pos += consumed;
            size = size
                .checked_add(name.len())
                .and_then(|value_size| value_size.checked_add(value.len()))
                .and_then(|value_size| value_size.checked_add(32))
                .ok_or(QpackError::HeaderTooLarge {
                    limit: self.max_header_list_size,
                })?;
            if size > self.max_header_list_size {
                return Err(QpackError::HeaderTooLarge {
                    limit: self.max_header_list_size,
                });
            }
            if fields.len() >= self.max_fields {
                return Err(QpackError::TooManyFields {
                    limit: self.max_fields,
                });
            }
            fields.push((name, value));
        }

        Ok((fields, required_insert_count))
    }

    fn dynamic_entry(&self, index: u64, base: u64, required_insert_count: u64) -> Result<&DynamicEntry, QpackError> {
        let absolute = base.checked_sub(index + 1).ok_or(QpackError::InvalidIndex)?;
        self.dynamic_entry_absolute(absolute, required_insert_count)
    }

    fn dynamic_entry_absolute(&self, absolute: u64, required_insert_count: u64) -> Result<&DynamicEntry, QpackError> {
        if absolute >= required_insert_count {
            return Err(QpackError::InvalidIndex);
        }
        self.table.get_abs(absolute).ok_or(QpackError::InvalidIndex)
    }

    fn remaining(&self, used: usize) -> usize {
        self.max_header_list_size.saturating_sub(used)
    }
}

struct ParsedInstruction {
    consumed: usize,
    inserted: u64,
}

fn parse_encoder_instruction(table: &mut DynamicTable, data: &[u8]) -> Result<Option<ParsedInstruction>, QpackError> {
    let Some(&first) = data.first() else {
        return Ok(None);
    };
    if first & 0x80 != 0 {
        let Some((index, index_len)) = try_decode_integer(data, 0, 6)? else {
            return Ok(None);
        };
        let name = if first & 0x40 != 0 {
            Bytes::from_static(static_entry(index)?.0.as_bytes())
        } else {
            table.get_encoder_relative(index)?.name.clone()
        };
        let Some((value, value_len)) = try_decode_string_at(data, index_len, 7, table.max_capacity.max(32))? else {
            return Ok(None);
        };
        table.insert(name, Bytes::from(value))?;
        Ok(Some(ParsedInstruction {
            consumed: index_len + value_len,
            inserted: 1,
        }))
    } else if first & 0x40 != 0 {
        let Some((name, name_len)) = try_decode_string_at(data, 0, 5, table.max_capacity.max(32))? else {
            return Ok(None);
        };
        let Some((value, value_len)) = try_decode_string_at(data, name_len, 7, table.max_capacity.max(32))? else {
            return Ok(None);
        };
        let name = Bytes::from(name);
        let value = Bytes::from(value);
        table.insert(name, value)?;
        Ok(Some(ParsedInstruction {
            consumed: name_len + value_len,
            inserted: 1,
        }))
    } else if first & 0x20 != 0 {
        let Some((capacity, consumed)) = try_decode_integer(data, 0, 5)? else {
            return Ok(None);
        };
        let capacity = usize::try_from(capacity).map_err(|_| QpackError::EncoderStream("capacity overflow"))?;
        if capacity > table.max_capacity {
            return Err(QpackError::EncoderStream("capacity exceeds the advertised limit"));
        }
        table.set_capacity(capacity);
        Ok(Some(ParsedInstruction {
            consumed,
            inserted: 0,
        }))
    } else {
        let Some((index, consumed)) = try_decode_integer(data, 0, 5)? else {
            return Ok(None);
        };
        let entry = table.get_encoder_relative(index)?.clone();
        table.insert(entry.name, entry.value)?;
        Ok(Some(ParsedInstruction {
            consumed,
            inserted: 1,
        }))
    }
}

fn decode_required_insert_count(
    encoded: u64,
    total_inserts: u64,
    max_table_capacity: usize,
) -> Result<u64, QpackError> {
    if encoded == 0 {
        return Ok(0);
    }
    let max_entries = (max_table_capacity / 32) as u64;
    if max_entries == 0 {
        return Err(QpackError::DynamicTableUnsupported);
    }
    let full_range = max_entries.saturating_mul(2);
    if encoded > full_range {
        return Err(QpackError::BadInteger);
    }
    let max_value = total_inserts.saturating_add(max_entries);
    let max_wrapped = (max_value / full_range) * full_range;
    let mut required = max_wrapped.checked_add(encoded - 1).ok_or(QpackError::BadInteger)?;
    if required > max_value {
        if required <= full_range {
            return Err(QpackError::BadInteger);
        }
        required -= full_range;
    }
    if required == 0 {
        return Err(QpackError::BadInteger);
    }
    Ok(required)
}

fn static_entry(index: u64) -> Result<(&'static str, &'static str), QpackError> {
    let index = usize::try_from(index).map_err(|_| QpackError::BadInteger)?;
    QPACK_STATIC.get(index).copied().ok_or(QpackError::InvalidIndex)
}

fn decode_string_at(data: &[u8], pos: usize, max_output: usize) -> Result<(Bytes, usize), QpackError> {
    let (value, consumed) = decode_string_prefixed(data, pos, 7, max_output)?;
    Ok((Bytes::from(value), consumed))
}

fn decode_string_prefixed(
    data: &[u8],
    pos: usize,
    prefix_bits: u32,
    max_output: usize,
) -> Result<(Vec<u8>, usize), QpackError> {
    let Some((value, consumed)) = try_decode_string_at(data, pos, prefix_bits, max_output)? else {
        return Err(QpackError::Truncated);
    };
    Ok((value, consumed))
}

fn try_decode_string_at(
    data: &[u8],
    pos: usize,
    prefix_bits: u32,
    max_output: usize,
) -> Result<Option<(Vec<u8>, usize)>, QpackError> {
    let Some(&first) = data.get(pos) else {
        return Ok(None);
    };
    let huffman_encoded = first & (1u8 << prefix_bits) != 0;
    let Some((length, prefix_len)) = try_decode_integer(data, pos, prefix_bits)? else {
        return Ok(None);
    };
    let start = pos + prefix_len;
    let length = usize::try_from(length).map_err(|_| QpackError::BadInteger)?;
    if length > max_output {
        return Err(QpackError::HeaderTooLarge {
            limit: max_output,
        });
    }
    let end = start.checked_add(length).ok_or(QpackError::BadInteger)?;
    if end > data.len() {
        return Ok(None);
    }
    let raw = &data[start..end];
    let value = if huffman_encoded {
        huffman::decode(raw, max_output).map_err(|error| match error {
            huffman::HuffmanError::TooLarge => QpackError::HeaderTooLarge {
                limit: max_output,
            },
            huffman::HuffmanError::Invalid => QpackError::Huffman,
        })?
    } else {
        raw.to_vec()
    };
    Ok(Some((value, end - pos)))
}

fn try_decode_integer(data: &[u8], pos: usize, prefix_bits: u32) -> Result<Option<(u64, usize)>, QpackError> {
    let Some(&first) = data.get(pos) else {
        return Ok(None);
    };
    let max = (1u64 << prefix_bits) - 1;
    let value = (first as u64) & max;
    if value < max {
        return Ok(Some((value, 1)));
    }
    let mut value = max;
    let mut shift = 0u32;
    let mut cursor = pos + 1;
    loop {
        let Some(&byte) = data.get(cursor) else {
            return Ok(None);
        };
        cursor += 1;
        if shift > 56 {
            return Err(QpackError::BadInteger);
        }
        value = value
            .checked_add(((byte & 0x7f) as u64) << shift)
            .ok_or(QpackError::BadInteger)?;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    Ok(Some((value, cursor - pos)))
}

fn header_name(name: Bytes) -> Result<HeaderName, QpackError> {
    HeaderName::from_maybe_shared(name).map_err(|_| QpackError::InvalidHeader)
}

fn validate_header(name: &[u8], value: &[u8], forbidden: fn(&[u8], &[u8]) -> bool) -> Result<(), QpackError> {
    if name.is_empty() || name.iter().any(|byte| byte.is_ascii_uppercase()) || !is_valid_name(name) {
        return Err(QpackError::InvalidHeader);
    }
    if forbidden(name, value) {
        return Err(QpackError::InvalidHeader);
    }
    if value.first().is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        || value.last().is_some_and(|byte| matches!(byte, b' ' | b'\t'))
        || HeaderValue::from_bytes(value).is_err()
    {
        return Err(QpackError::InvalidHeader);
    }
    Ok(())
}

fn validate_scheme(text: &str) -> Result<(), QpackError> {
    if text.is_empty() || text.bytes().any(|byte| byte.is_ascii_control() || byte == b' ') {
        return Err(QpackError::InvalidHeader);
    }
    crate::http_types::uri::validate_scheme(text).map_err(|_| QpackError::InvalidHeader)
}

fn validate_authority(text: &str) -> Result<(), QpackError> {
    if text.is_empty()
        || text.contains('@')
        || text
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b' ' || matches!(byte, b'/' | b'?' | b'#'))
    {
        return Err(QpackError::InvalidHeader);
    }
    crate::http_types::uri::validate_authority(text).map_err(|_| QpackError::InvalidHeader)
}

fn validate_path(text: &str) -> Result<(), QpackError> {
    if text.is_empty() || text.bytes().any(|byte| byte.is_ascii_control() || byte == b' ') {
        return Err(QpackError::InvalidHeader);
    }
    if text == "*" {
        return Ok(());
    }
    if !text.starts_with('/') {
        return Err(QpackError::InvalidHeader);
    }
    crate::http_types::uri::validate_path(text).map_err(|_| QpackError::InvalidHeader)
}

fn validate_protocol(text: &str) -> Result<(), QpackError> {
    if text.is_empty()
        || !text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(QpackError::InvalidHeader);
    }
    Ok(())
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
    QPACK_STATIC
        .iter()
        .position(|(n, v)| n.as_bytes() == name && v.as_bytes() == value)
}

fn static_name_match(name: &[u8]) -> Option<usize> {
    QPACK_STATIC.iter().position(|(n, _)| n.as_bytes() == name)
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

fn decode_integer(data: &[u8], pos: usize, prefix_bits: u32) -> Result<(u64, usize), QpackError> {
    let first = *data.get(pos).ok_or(QpackError::Truncated)?;
    let max = (1u64 << prefix_bits) - 1;
    let value = (first as u64) & max;
    if value < max {
        return Ok((value, 1));
    }
    let mut value = max;
    let mut shift = 0u32;
    let mut cursor = pos + 1;
    loop {
        let byte = *data.get(cursor).ok_or(QpackError::Truncated)?;
        cursor += 1;
        if shift > 56 {
            return Err(QpackError::BadInteger);
        }
        value = value
            .checked_add(((byte & 0x7f) as u64) << shift)
            .ok_or(QpackError::BadInteger)?;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    Ok((value, cursor - pos))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bit-exact examples from RFC 9204 Appendix A. These must not be derived
    /// from `QPACK_STATIC` itself: a wrong table would otherwise round-trip
    /// against the same wrong table.
    #[test]
    fn static_table_matches_rfc_9204() {
        assert_eq!(QPACK_STATIC.len(), 99);
        assert_eq!(QPACK_STATIC[0], (":authority", ""));
        assert_eq!(QPACK_STATIC[25], (":status", "200"));
        assert_eq!(QPACK_STATIC[42], ("content-encoding", "br"));
        assert_eq!(QPACK_STATIC[46], ("content-type", "application/json"));
        assert_eq!(QPACK_STATIC[61], ("x-content-type-options", "nosniff"));
        assert_eq!(QPACK_STATIC[64], (":status", "204"));
        assert_eq!(QPACK_STATIC[66], (":status", "302"));
        assert_eq!(QPACK_STATIC[98], ("x-frame-options", "sameorigin"));
    }

    fn indexed_block(indexes: &[u64]) -> Vec<u8> {
        let mut out = bytes::BytesMut::new();
        out.extend_from_slice(&[0, 0]); // Required Insert Count = 0, Base = 0.
        for index in indexes {
            encode_integer(&mut out, *index, 6, 0xC0);
        }
        out.to_vec()
    }

    #[test]
    fn decodes_rfc_static_indexes() {
        let mut decoder = QpackDecoder::default();

        let (status, headers) = decoder.decode_response(&indexed_block(&[25])).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert!(headers.is_empty());

        let (status, headers) = decoder.decode_response(&indexed_block(&[25, 46])).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("content-type").unwrap(), "application/json");

        let (status, headers) = decoder.decode_response(&indexed_block(&[25, 61, 98])).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(headers.get("x-frame-options").unwrap(), "sameorigin");

        let (status, _) = decoder.decode_response(&indexed_block(&[64])).unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, _) = decoder.decode_response(&indexed_block(&[66])).unwrap();
        assert_eq!(status, StatusCode::FOUND);
    }

    #[test]
    fn encodes_rfc_static_indexes() {
        let block = QpackEncoder::new().encode(&[(b"content-type", b"application/json")]);
        assert_eq!(&block[..2], &[0, 0]);
        assert_eq!(block[2], 0xC0 | 46);

        let block = QpackEncoder::new().encode(&[(b"x-content-type-options", b"nosniff")]);
        assert_eq!(block[2], 0xC0 | 61);

        let block = QpackEncoder::new().encode(&[(b":status", b"204")]);
        assert_eq!(&block[2..4], &[0xFF, 0x01]); // index 64 uses a prefix continuation
    }

    fn response(fields: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut encoder = QpackEncoder::new();
        encoder.encode(fields).to_vec()
    }

    #[test]
    fn decodes_static_status() {
        let mut encoder = QpackEncoder::new();
        let block = encoder.encode(&[(b":status", b"200")]);
        let mut decoder = QpackDecoder::default();
        let (status, headers) = decoder.decode_response(&block).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert!(headers.is_empty());
    }

    #[test]
    fn decodes_literal_header() {
        let block = response(&[(b":status", b"200"), (b"content-type", b"text/plain")]);
        let mut decoder = QpackDecoder::default();
        let (status, headers) = decoder.decode_response(&block).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers.get("content-type").unwrap(), "text/plain");
    }

    #[test]
    fn round_trips_request_headers() {
        let block = response(&[
            (b":method", b"POST"),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
            (b":path", b"/upload"),
            (b"user-agent", b"stdx"),
        ]);
        let mut decoder = QpackDecoder::default();
        let head = decoder.decode_request(&block).unwrap();
        assert_eq!(head.method, Method::POST);
        assert_eq!(head.scheme.as_deref(), Some("https"));
        assert_eq!(head.authority.as_deref(), Some("example.com"));
        assert_eq!(head.path, "/upload");
        assert_eq!(head.headers.get("user-agent").unwrap(), "stdx");
    }

    #[test]
    fn rejects_request_without_method() {
        let block = response(&[(b":scheme", b"https"), (b":path", b"/")]);
        let mut decoder = QpackDecoder::default();
        assert!(matches!(decoder.decode_request(&block), Err(QpackError::MissingMethod)));
    }

    #[test]
    fn rejects_dynamic_insert_count() {
        let mut block = response(&[(b":status", b"200")]);
        block[0] = 2;
        let mut decoder = QpackDecoder::default();
        assert!(matches!(
            decoder.decode_response(&block),
            Err(QpackError::DynamicTableUnsupported) | Err(QpackError::Blocked { .. })
        ));
    }

    #[test]
    fn rejects_uppercase_name() {
        let block = response(&[(b":status", b"200"), (b"X-Upper", b"value")]);
        let mut decoder = QpackDecoder::default();
        assert!(decoder.decode_response(&block).is_err());
    }

    #[test]
    fn rejects_oversized_list() {
        let block = response(&[(b":status", b"200"), (b"x-long", &[b'a'; 1024])]);
        let mut decoder = QpackDecoder::new(128, 16);
        assert!(matches!(
            decoder.decode_response(&block),
            Err(QpackError::HeaderTooLarge { .. }) | Err(QpackError::TooManyFields { .. })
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
        let block = QpackEncoder::new().encode(&fields);
        let mut decoder = QpackDecoder::default();
        let ((), counters) = alloc_counter::measure(|| {
            decoder.decode_response(&block).unwrap();
        });
        assert!(
            counters.calls <= 20,
            "QPACK decoded a typical response with {} allocations",
            counters.calls
        );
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
        let block = QpackEncoder::new().encode(&refs);
        let mut decoder = QpackDecoder::new(8 * 1024 * 1024, 40_000);
        assert!(decoder.decode_response(&block).is_err());
    }

    fn encoder_instructions() -> Vec<u8> {
        // RFC 9204 Appendix B.2: capacity 220 and two inserts, followed by
        // B.3's literal-name insert.
        let mut out = vec![0x3f, 0xbd, 0x01];
        out.extend_from_slice(&[0xc0, 0x0f]);
        out.extend_from_slice(b"www.example.com");
        out.extend_from_slice(&[0xc1, 0x0c]);
        out.extend_from_slice(b"/sample/path");
        out
    }

    #[test]
    fn rfc9204_b1_literal_name_reference() {
        let block = [
            0x00, 0x00, 0x51, 0x0b, b'/', b'i', b'n', b'd', b'e', b'x', b'.', b'h', b't', b'm', b'l',
        ];
        let mut decoder = QpackDecoder::default();
        let (fields, required) = decoder.decode_fields(&block).unwrap();
        assert_eq!(required, 0);
        assert_eq!(fields[0].0.as_ref(), b":path");
        assert_eq!(&fields[0].1[..], b"/index.html");
    }

    #[test]
    fn rfc9204_b2_dynamic_table_and_post_base() {
        let mut decoder = QpackDecoder::default();
        decoder.feed_encoder_stream(&encoder_instructions()).unwrap();
        assert_eq!(decoder.insert_count(), 2);
        assert_eq!(&decoder.take_instructions()[..], &[0x02]);

        let block = [0x03, 0x81, 0x10, 0x11];
        let (fields, required) = decoder.decode_fields(&block).unwrap();
        assert_eq!(required, 2);
        assert_eq!(fields[0].0.as_ref(), b":authority");
        assert_eq!(&fields[0].1[..], b"www.example.com");
        assert_eq!(fields[1].0.as_ref(), b":path");
        assert_eq!(&fields[1].1[..], b"/sample/path");
    }

    #[test]
    fn rfc9204_b3_b4_b5_inserts_duplicate_eviction_and_cancel() {
        let mut decoder = QpackDecoder::default();
        decoder.feed_encoder_stream(&encoder_instructions()).unwrap();
        assert_eq!(&decoder.take_instructions()[..], &[0x02]);

        // B.3: insert with a literal name.
        let mut b3 = vec![0x4a];
        b3.extend_from_slice(b"custom-key");
        b3.push(0x0c);
        b3.extend_from_slice(b"custom-value");
        decoder.feed_encoder_stream(&b3).unwrap();
        assert_eq!(decoder.insert_count(), 3);
        assert_eq!(&decoder.take_instructions()[..], &[0x01]);

        // B.4: duplicate relative index 2, then decode a section that uses
        // both a relative and a static index.
        decoder.feed_encoder_stream(&[0x02]).unwrap();
        assert_eq!(decoder.insert_count(), 4);
        assert_eq!(&decoder.take_instructions()[..], &[0x01]);
        let block = [0x05, 0x00, 0x80, 0xc1, 0x81];
        let (fields, required) = decoder.decode_fields(&block).unwrap();
        assert_eq!(required, 4);
        assert_eq!(fields[0].0.as_ref(), b":authority");
        assert_eq!(&fields[0].1[..], b"www.example.com");
        assert_eq!(fields[1].0.as_ref(), b":path");
        assert_eq!(&fields[1].1[..], b"/");
        assert_eq!(fields[2].0.as_ref(), b"custom-key");
        assert_eq!(&fields[2].1[..], b"custom-value");

        decoder.cancel_stream(8);
        assert_eq!(&decoder.take_instructions()[..], &[0x48]);

        // B.5: insert with a dynamic name reference, which evicts entry 0.
        let mut b5 = vec![0x81, 0x0d];
        b5.extend_from_slice(b"custom-value2");
        decoder.feed_encoder_stream(&b5).unwrap();
        assert_eq!(decoder.insert_count(), 5);
        assert_eq!(&decoder.take_instructions()[..], &[0x01]);
        assert!(decoder.table.get_abs(0).is_none());
        assert!(decoder.table.get_abs(4).is_some());
    }

    #[test]
    fn encoder_stream_accepts_split_instructions() {
        let mut decoder = QpackDecoder::default();
        for byte in encoder_instructions() {
            decoder.feed_encoder_stream(&[byte]).unwrap();
        }
        assert_eq!(decoder.insert_count(), 2);
        // Feeding one byte at a time emits an increment per completed insert.
        assert_eq!(&decoder.take_instructions()[..], &[0x01, 0x01]);
    }

    #[test]
    fn section_acknowledgment_is_emitted_for_dynamic_section() {
        let mut decoder = QpackDecoder::default();
        // Set capacity 220, then insert (:status, 200) with a literal name.
        let mut insert = vec![0x3f, 0xbd, 0x01, 0x47];
        insert.extend_from_slice(b":status");
        insert.push(0x03);
        insert.extend_from_slice(b"200");
        decoder.feed_encoder_stream(&insert).unwrap();
        assert_eq!(&decoder.take_instructions()[..], &[0x01]);

        // Required Insert Count = 1, Base = 0, post-base index 0.
        let block = [0x02, 0x80, 0x10];
        let (status, headers) = decoder.decode_response_on(4, &block).unwrap();
        assert_eq!(status, StatusCode::OK);
        assert!(headers.is_empty());
        assert_eq!(&decoder.take_instructions()[..], &[0x84]);
    }

    #[test]
    fn stateless_decoder_rejects_dynamic_state() {
        let mut decoder = QpackDecoder::with_table_capacity(64 * 1024, 128, 0);
        // A capacity update to zero is valid; an insert with zero capacity is not.
        assert!(decoder.feed_encoder_stream(&[0x20]).is_ok());
        assert!(decoder.feed_encoder_stream(&[0x40, 0x01, b'x', 0x01, b'y']).is_err());
        let block = [0x01, 0x00, 0x88];
        assert!(matches!(
            decoder.decode_response(&block),
            Err(QpackError::DynamicTableUnsupported)
        ));
    }

    #[test]
    fn encoder_capacity_limits_are_enforced() {
        let mut decoder = QpackDecoder::with_table_capacity(64 * 1024, 128, 100);
        // Set capacity 220, above the advertised 100.
        assert!(matches!(
            decoder.feed_encoder_stream(&[0x3f, 0xbd, 0x01]),
            Err(QpackError::EncoderStream(_))
        ));

        // Set capacity 31, then try to insert an empty name/value entry
        // (size 32), which does not fit.
        let mut decoder = QpackDecoder::with_table_capacity(64 * 1024, 128, 100);
        assert!(matches!(
            decoder.feed_encoder_stream(&[0x3f, 0x00, 0x40, 0x00, 0x00]),
            Err(QpackError::EncoderStream(_))
        ));
    }

    #[test]
    fn dynamic_reference_above_required_insert_count_is_invalid() {
        let mut decoder = QpackDecoder::default();
        // A field section with RIC 0 but a dynamic reference must fail.
        let block = [0x00, 0x00, 0x80];
        assert!(matches!(decoder.decode_response(&block), Err(QpackError::InvalidIndex)));
    }

    #[test]
    fn required_insert_count_wrap_algorithm() {
        // Capacity 64 => MaxEntries=2, FullRange=4.
        assert_eq!(decode_required_insert_count(0, 10, 64).unwrap(), 0);
        assert_eq!(decode_required_insert_count(2, 10, 64).unwrap(), 9);
        assert_eq!(decode_required_insert_count(3, 10, 64).unwrap(), 10);
        assert_eq!(decode_required_insert_count(4, 10, 64).unwrap(), 11);
        assert!(decode_required_insert_count(5, 10, 64).is_err());
        assert!(decode_required_insert_count(1, 0, 0).is_err());
    }

    #[test]
    fn base_may_differ_from_required_insert_count_without_dynamic_references() {
        let mut decoder = QpackDecoder::default();
        let encoder = vec![0x3f, 0xbd, 0x01, 0x40, 0x00, 0x00];
        decoder.feed_encoder_stream(&encoder).unwrap();
        // RIC=1, Base=0 (sign 1, delta 0), then a static :status: 200. No
        // dynamic reference is present, so the non-zero Base is harmless.
        let block = [0x02, 0x80, 0xD9];
        let (status, _) = decoder.decode_response(&block).unwrap();
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn rejects_status_after_regular_field() {
        let mut decoder = QpackDecoder::default();
        let mut encoder = QpackEncoder::new();
        let block = encoder.encode(&[(b"content-type", b"text/plain"), (b":status", b"200")]);
        assert!(matches!(decoder.decode_response(&block), Err(QpackError::InvalidHeader)));
    }

    #[test]
    fn rejects_crlf_in_path_pseudo_header() {
        let mut encoder = QpackEncoder::new();
        let block = encoder.encode(&[(b":method", b"GET"), (b":scheme", b"https"), (b":path", b"/a\r\nx")]);
        let mut decoder = QpackDecoder::default();
        assert!(matches!(decoder.decode_request(&block), Err(QpackError::InvalidHeader)));
    }

    #[test]
    fn decodes_huffman_literal_values() {
        let encoded = crate::huffman::encode(b"www.example.com");
        let mut block = vec![0x00, 0x00, 0x50, 0x80 | encoded.len() as u8];
        block.extend_from_slice(&encoded);
        let mut decoder = QpackDecoder::default();
        let (fields, required) = decoder.decode_fields(&block).unwrap();
        assert_eq!(required, 0);
        assert_eq!(fields[0].0.as_ref(), b":authority");
        assert_eq!(&fields[0].1[..], b"www.example.com");
    }

    #[test]
    fn post_base_literal_name_reference() {
        let mut decoder = QpackDecoder::default();
        decoder.feed_encoder_stream(&encoder_instructions()).unwrap();
        decoder.take_instructions();
        // RIC=2, Base=0, post-Base literal name reference index 0
        // (:authority), value "x".
        let block = [0x03, 0x81, 0x00, 0x01, b'x'];
        let (fields, required) = decoder.decode_fields(&block).unwrap();
        assert_eq!(required, 2);
        assert_eq!(fields[0].0.as_ref(), b":authority");
        assert_eq!(&fields[0].1[..], b"x");
    }
    #[test]
    fn request_te_trailers_is_allowed() {
        let block = QpackEncoder::new().encode(&[
            (b":method", b"POST"),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
            (b":path", b"/svc"),
            (b"te", b"trailers"),
        ]);
        let mut decoder = QpackDecoder::default();
        decoder.decode_request(&block).unwrap();

        let block = QpackEncoder::new().encode(&[
            (b":method", b"POST"),
            (b":scheme", b"https"),
            (b":authority", b"example.com"),
            (b":path", b"/svc"),
            (b"te", b"gzip"),
        ]);
        let mut decoder = QpackDecoder::default();
        assert!(matches!(decoder.decode_request(&block), Err(QpackError::InvalidHeader)));
    }

    #[test]
    fn plain_connect_decodes_without_path() {
        let block = QpackEncoder::new().encode(&[(b":method", b"CONNECT"), (b":authority", b"example.com:443")]);
        let mut decoder = QpackDecoder::default();
        let head = decoder.decode_request(&block).unwrap();
        assert_eq!(head.method, crate::http_types::Method::CONNECT);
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
            let block = QpackEncoder::new().encode(&fields);
            let mut decoder = QpackDecoder::default();
            assert!(matches!(decoder.decode_request(&block), Err(QpackError::InvalidHeader)));
        }
    }

    #[test]
    fn pseudo_random_inputs_do_not_panic() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut decoder = QpackDecoder::default();
        for _ in 0..20_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (state as usize) & 0xff;
            let mut block = vec![0u8; len];
            for byte in &mut block {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (state >> 32) as u8;
            }
            let _ = decoder.feed_encoder_stream(&block);
            let _ = decoder.decode_response(&block);
            let _ = decoder.decode_trailers(&block);
            let _ = decoder.decode_request(&block);
            let _ = decoder.decode_response_on(4, &block);
            decoder.cancel_stream(4);
            let _ = decoder.take_instructions();
        }
        let mut stateless = QpackDecoder::with_table_capacity(64, 4, 0);
        for _ in 0..2_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (state as usize) & 0x7f;
            let mut block = vec![0u8; len];
            for byte in &mut block {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                *byte = (state >> 32) as u8;
            }
            let _ = stateless.feed_encoder_stream(&block);
            let _ = stateless.decode_response(&block);
        }
    }
}
