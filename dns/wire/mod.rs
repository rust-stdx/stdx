//! DNS wire format: names, records, messages, and EDNS.
//!
//! The decoder treats every length and offset in a message as untrusted. It
//! never allocates from header counts, only follows compression pointers that
//! point strictly backwards, and bounds the total amount of decoding work.
//!
//! Encoding writes uncompressed messages. Name compression is optional in DNS
//! (RFC 1035 section 4.1.4), and a query message only contains one name.
//!
//! Decoder limits include 4,096 records per message, 255 bytes per name,
//! 63 bytes per label, 32 compression-pointer hops per name, and a per-message
//! pointer budget. Records whose types are not interpreted are preserved as
//! opaque RDATA so they can be re-encoded losslessly.

mod message;
mod name;
mod rdata;
mod record;

pub use message::{Edns, EdnsOption, Message, MessageMetadata, MessageType, OpCode, Query, ResponseCode};
pub use name::{Name, NameError};
pub use rdata::{
    A, AAAA, Alpn, CAA, CNAME, DNSKEY, DS, HINFO, HTTPS, IpHint, Ipv6Hint, MX, Mandatory, NAPTR, NS, NSEC, NSEC3,
    NSEC3PARAM, PTR, RData, RRSIG, SOA, SRV, SSHFP, SVCB, SvcParamKey, SvcParamValue, TLSA, TXT, UnknownRData,
};
pub use record::{DNSClass, Record, RecordType};

/// Maximum size of a DNS message, including the header.
pub(crate) const MAX_MESSAGE_SIZE: usize = 65_535;

/// Maximum number of bytes in a domain name, including length octets and the
/// terminating root label.
pub(crate) const MAX_NAME_SIZE: usize = 255;

/// Maximum number of bytes in one label.
pub(crate) const MAX_LABEL_SIZE: usize = 63;

/// Maximum number of questions accepted from one message.
pub(crate) const MAX_QUESTIONS: usize = 8;

/// Maximum number of resource records accepted from one message.
///
/// A maximum-size message cannot contain more than about 5,900 records, and a
/// legitimate client response has no reason to approach this limit.
pub(crate) const MAX_RECORDS: usize = 4_096;

/// Maximum number of compression pointers followed for one name.
pub(crate) const MAX_POINTER_HOPS: u32 = 32;

/// Maximum number of compression pointer hops for one message.
///
/// This bounds the total decompression work even when a message contains many
/// names that share a long pointer chain.
const MAX_POINTER_JUMPS: u32 = 16_384;

/// Maximum number of records examined while decoding one message.
const MAX_DECODE_RECORDS: u32 = 4_096;

/// An error produced while decoding a DNS message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DecodeError {
    /// The buffer ended before a field could be read.
    UnexpectedEnd,
    /// A label was longer than 63 bytes.
    LabelTooLong,
    /// A domain name was longer than 255 wire bytes.
    NameTooLong,
    /// A label used one of the reserved extended label types (`0x40`/`0x80`).
    ReservedLabelType(u8),
    /// A compression pointer did not point strictly backwards.
    PointerNotBackward,
    /// A compression pointer chain exceeded its bound.
    TooManyPointers,
    /// A message used more compression pointers than its budget allows.
    PointerBudgetExhausted,
    /// A message contained more questions or records than the decoder allows.
    TooManyRecords,
    /// A record's declared RDATA length did not match its contents.
    RdataLengthMismatch,
    /// RDATA was invalid for its record type.
    InvalidRdata(&'static str),
    /// A name in RDATA used compression where the record type forbids it.
    CompressionNotAllowed,
    /// The EDNS OPT record was malformed or appeared in the wrong place.
    InvalidEdns,
    /// Bytes remained after the sections declared in the header.
    TrailingBytes,
    /// The message header was shorter than 12 bytes.
    HeaderTooShort,
    /// A message contained more than one EDNS OPT record.
    MultipleEdns,
    /// The message was larger than 65,535 bytes.
    MessageTooLarge,
}

impl core::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            DecodeError::UnexpectedEnd => f.write_str("unexpected end of DNS message"),
            DecodeError::LabelTooLong => f.write_str("DNS label is longer than 63 bytes"),
            DecodeError::NameTooLong => f.write_str("DNS name is longer than 255 bytes"),
            DecodeError::ReservedLabelType(kind) => write!(f, "reserved DNS label type {kind:#04x}"),
            DecodeError::PointerNotBackward => f.write_str("DNS compression pointer does not point backwards"),
            DecodeError::TooManyPointers => f.write_str("too many DNS compression pointers"),
            DecodeError::PointerBudgetExhausted => f.write_str("DNS compression pointer budget exhausted"),
            DecodeError::TooManyRecords => f.write_str("too many DNS questions or records"),
            DecodeError::RdataLengthMismatch => f.write_str("DNS record data length does not match its contents"),
            DecodeError::InvalidRdata(reason) => write!(f, "invalid DNS record data: {reason}"),
            DecodeError::CompressionNotAllowed => f.write_str("compressed name is not allowed in this record"),
            DecodeError::InvalidEdns => f.write_str("malformed EDNS OPT record"),
            DecodeError::TrailingBytes => f.write_str("trailing bytes after DNS message"),
            DecodeError::HeaderTooShort => f.write_str("DNS message header is shorter than 12 bytes"),
            DecodeError::MultipleEdns => f.write_str("DNS message contains more than one EDNS OPT record"),
            DecodeError::MessageTooLarge => f.write_str("DNS message exceeds 65,535 bytes"),
        }
    }
}

impl core::error::Error for DecodeError {}

/// An error produced while encoding a DNS message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EncodeError {
    /// The encoded message would exceed 65,535 bytes.
    MessageTooLarge,
    /// A label was longer than 63 bytes.
    LabelTooLong,
    /// A name was longer than 255 wire bytes.
    NameTooLong,
    /// The record data is not valid for its type.
    InvalidRdata,
}

impl core::fmt::Display for EncodeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EncodeError::MessageTooLarge => f.write_str("encodable DNS message exceeds 65,535 bytes"),
            EncodeError::LabelTooLong => f.write_str("DNS label is longer than 63 bytes"),
            EncodeError::NameTooLong => f.write_str("DNS name is longer than 255 bytes"),
            EncodeError::InvalidRdata => f.write_str("DNS record data is not valid for its type"),
        }
    }
}

impl core::error::Error for EncodeError {}

/// Decoding state shared by one message.
pub(crate) struct DecodeBudget {
    jumps: u32,
    records: u32,
}

impl DecodeBudget {
    fn new() -> Self {
        DecodeBudget {
            jumps: 0,
            records: 0,
        }
    }

    fn jump(&mut self) -> Result<(), DecodeError> {
        self.jumps = self.jumps.saturating_add(1);
        if self.jumps > MAX_POINTER_JUMPS {
            return Err(DecodeError::PointerBudgetExhausted);
        }
        Ok(())
    }

    fn record(&mut self) -> Result<(), DecodeError> {
        self.records = self.records.saturating_add(1);
        if self.records > MAX_DECODE_RECORDS {
            return Err(DecodeError::TooManyRecords);
        }
        Ok(())
    }
}
