//! DNS messages, headers, EDNS, and the wire decoder.

use std::fmt;

use small_collections::SmallVec;

use super::{
    DNSClass, DecodeBudget, DecodeError, EncodeError, MAX_MESSAGE_SIZE, MAX_QUESTIONS, MAX_RECORDS, Name, RData,
    Record, RecordType,
};

/// Whether a message is a query or a response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageType {
    /// A query.
    Query,
    /// A response.
    Response,
}

/// A DNS operation code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum OpCode {
    /// Standard query.
    Query,
    /// Inverse query.
    IQuery,
    /// Server status request.
    Status,
    /// Notify.
    Notify,
    /// Dynamic update.
    Update,
    /// Unrecognized opcode.
    Unknown(u8),
}

impl OpCode {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => OpCode::Query,
            1 => OpCode::IQuery,
            2 => OpCode::Status,
            4 => OpCode::Notify,
            5 => OpCode::Update,
            other => OpCode::Unknown(other),
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            OpCode::Query => 0,
            OpCode::IQuery => 1,
            OpCode::Status => 2,
            OpCode::Notify => 4,
            OpCode::Update => 5,
            OpCode::Unknown(value) => value,
        }
    }
}

/// A DNS response code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ResponseCode {
    /// No error.
    NoError,
    /// Format error.
    FormErr,
    /// Server failure.
    ServFail,
    /// Name does not exist.
    NXDomain,
    /// Not implemented.
    NotImp,
    /// Query refused.
    Refused,
    /// Name exists when it should not.
    YXDomain,
    /// RRset exists when it should not.
    YXRRSet,
    /// RRset does not exist.
    NXRRSet,
    /// Not authoritative.
    NotAuth,
    /// Not in zone.
    NotZone,
    /// Bad EDNS version.
    BADVERS,
    /// Bad key.
    BADKEY,
    /// Bad time.
    BADTIME,
    /// Bad mode.
    BADMODE,
    /// Bad name.
    BADNAME,
    /// Bad algorithm.
    BADALG,
    /// Bad truncation.
    BADTRUNC,
    /// Bad cookie.
    BADCOOKIE,
    /// Unrecognized response code.
    Unknown(u16),
}

impl ResponseCode {
    /// Builds a response code from its numeric value.
    pub fn from_u16(value: u16) -> Self {
        match value {
            0 => ResponseCode::NoError,
            1 => ResponseCode::FormErr,
            2 => ResponseCode::ServFail,
            3 => ResponseCode::NXDomain,
            4 => ResponseCode::NotImp,
            5 => ResponseCode::Refused,
            6 => ResponseCode::YXDomain,
            7 => ResponseCode::YXRRSet,
            8 => ResponseCode::NXRRSet,
            9 => ResponseCode::NotAuth,
            10 => ResponseCode::NotZone,
            16 => ResponseCode::BADVERS,
            17 => ResponseCode::BADKEY,
            18 => ResponseCode::BADTIME,
            19 => ResponseCode::BADMODE,
            20 => ResponseCode::BADNAME,
            21 => ResponseCode::BADALG,
            22 => ResponseCode::BADTRUNC,
            23 => ResponseCode::BADCOOKIE,
            other => ResponseCode::Unknown(other),
        }
    }
}

impl From<ResponseCode> for u16 {
    fn from(code: ResponseCode) -> Self {
        match code {
            ResponseCode::NoError => 0,
            ResponseCode::FormErr => 1,
            ResponseCode::ServFail => 2,
            ResponseCode::NXDomain => 3,
            ResponseCode::NotImp => 4,
            ResponseCode::Refused => 5,
            ResponseCode::YXDomain => 6,
            ResponseCode::YXRRSet => 7,
            ResponseCode::NXRRSet => 8,
            ResponseCode::NotAuth => 9,
            ResponseCode::NotZone => 10,
            ResponseCode::BADVERS => 16,
            ResponseCode::BADKEY => 17,
            ResponseCode::BADTIME => 18,
            ResponseCode::BADMODE => 19,
            ResponseCode::BADNAME => 20,
            ResponseCode::BADALG => 21,
            ResponseCode::BADTRUNC => 22,
            ResponseCode::BADCOOKIE => 23,
            ResponseCode::Unknown(value) => value,
        }
    }
}

impl fmt::Display for ResponseCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResponseCode::NoError => f.write_str("NOERROR"),
            ResponseCode::FormErr => f.write_str("FORMERR"),
            ResponseCode::ServFail => f.write_str("SERVFAIL"),
            ResponseCode::NXDomain => f.write_str("NXDOMAIN"),
            ResponseCode::NotImp => f.write_str("NOTIMP"),
            ResponseCode::Refused => f.write_str("REFUSED"),
            ResponseCode::YXDomain => f.write_str("YXDOMAIN"),
            ResponseCode::YXRRSet => f.write_str("YXRRSET"),
            ResponseCode::NXRRSet => f.write_str("NXRRSET"),
            ResponseCode::NotAuth => f.write_str("NOTAUTH"),
            ResponseCode::NotZone => f.write_str("NOTZONE"),
            ResponseCode::BADVERS => f.write_str("BADVERS"),
            ResponseCode::BADKEY => f.write_str("BADKEY"),
            ResponseCode::BADTIME => f.write_str("BADTIME"),
            ResponseCode::BADMODE => f.write_str("BADMODE"),
            ResponseCode::BADNAME => f.write_str("BADNAME"),
            ResponseCode::BADALG => f.write_str("BADALG"),
            ResponseCode::BADTRUNC => f.write_str("BADTRUNC"),
            ResponseCode::BADCOOKIE => f.write_str("BADCOOKIE"),
            ResponseCode::Unknown(value) => write!(f, "RCODE{value}"),
        }
    }
}

/// The header-level metadata of a DNS message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MessageMetadata {
    /// Transaction identifier.
    pub id: u16,
    /// Query or response.
    pub message_type: MessageType,
    /// Operation code.
    pub op_code: OpCode,
    /// Authoritative answer.
    pub authoritative: bool,
    /// Message was truncated.
    pub truncation: bool,
    /// Recursion desired.
    pub recursion_desired: bool,
    /// Recursion available.
    pub recursion_available: bool,
    /// Authenticated data.
    pub authentic_data: bool,
    /// Checking disabled.
    pub checking_disabled: bool,
    /// Response code, including the EDNS extended bits.
    pub response_code: ResponseCode,
}

impl Default for MessageMetadata {
    fn default() -> Self {
        MessageMetadata {
            id: 0,
            message_type: MessageType::Query,
            op_code: OpCode::Query,
            authoritative: false,
            truncation: false,
            recursion_desired: false,
            recursion_available: false,
            authentic_data: false,
            checking_disabled: false,
            response_code: ResponseCode::NoError,
        }
    }
}

/// One question in a DNS message.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct Query {
    /// The queried name.
    pub name: Name,
    /// The queried record type.
    pub query_type: RecordType,
    /// The queried class.
    pub query_class: DNSClass,
}

impl Query {
    /// Creates an IN-class query.
    #[allow(clippy::self_named_constructors)]
    pub fn query(name: Name, query_type: RecordType) -> Self {
        Query {
            name,
            query_type,
            query_class: DNSClass::IN,
        }
    }
}

/// One EDNS option.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EdnsOption {
    /// Option code.
    pub code: u16,
    /// Option data.
    pub data: Vec<u8>,
}

/// EDNS(0) metadata from an OPT pseudo-record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Edns {
    /// Advertised UDP payload size.
    pub max_payload: u16,
    /// EDNS version.
    pub version: u8,
    /// DNSSEC OK flag.
    pub dnssec_ok: bool,
    /// High eight bits of the extended response code.
    ///
    /// This is populated when decoding. When encoding, the high bits are
    /// derived from [`Message::metadata`] instead.
    pub rcode_high: u8,
    /// Options carried by the record.
    pub options: Vec<EdnsOption>,
}

impl Default for Edns {
    fn default() -> Self {
        Edns {
            max_payload: 1232,
            version: 0,
            dnssec_ok: false,
            rcode_high: 0,
            options: Vec::new(),
        }
    }
}

impl Edns {
    /// Creates an EDNS record with the default payload size.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the advertised UDP payload size.
    pub fn set_max_payload(&mut self, max_payload: u16) {
        self.max_payload = max_payload;
    }

    /// Sets the DNSSEC OK flag.
    pub fn set_dnssec_ok(&mut self, dnssec_ok: bool) {
        self.dnssec_ok = dnssec_ok;
    }
}

/// A DNS message.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Message {
    /// Header metadata.
    pub metadata: MessageMetadata,
    /// Question section.
    pub queries: Vec<Query>,
    /// Answer section.
    pub answers: Vec<Record>,
    /// Authority section.
    pub authorities: Vec<Record>,
    /// Additional section, excluding the EDNS OPT record.
    pub additionals: Vec<Record>,
    /// EDNS OPT metadata, when present.
    pub edns: Option<Edns>,
}

impl Message {
    /// Creates an empty query message with identifier zero.
    pub fn query() -> Self {
        Message::default()
    }

    /// Creates an empty response message.
    pub fn response(id: u16, op_code: OpCode) -> Self {
        Message {
            metadata: MessageMetadata {
                id,
                message_type: MessageType::Response,
                op_code,
                ..MessageMetadata::default()
            },
            ..Message::default()
        }
    }

    /// Adds a question.
    pub fn add_query(&mut self, query: Query) {
        self.queries.push(query);
    }

    /// Adds an answer.
    pub fn add_answer(&mut self, record: Record) {
        self.answers.push(record);
    }

    /// Adds an authority record.
    pub fn add_authority(&mut self, record: Record) {
        self.authorities.push(record);
    }

    /// Adds an additional record.
    pub fn add_additional(&mut self, record: Record) {
        self.additionals.push(record);
    }

    /// Installs EDNS metadata.
    pub fn set_edns(&mut self, edns: Edns) {
        self.edns = Some(edns);
    }

    /// Parses one DNS message.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError`] for malformed input. The decoder never
    /// allocates from header counts and rejects trailing bytes.
    pub fn from_vec(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() > MAX_MESSAGE_SIZE {
            return Err(DecodeError::MessageTooLarge);
        }
        if bytes.len() < 12 {
            return Err(DecodeError::HeaderTooShort);
        }
        let mut decoder = Decoder::new(bytes);
        let id = decoder.read_u16()?;
        let flags = decoder.read_u16()?;
        let question_count = decoder.read_u16()? as usize;
        let answer_count = decoder.read_u16()? as usize;
        let authority_count = decoder.read_u16()? as usize;
        let additional_count = decoder.read_u16()? as usize;

        if question_count > MAX_QUESTIONS {
            return Err(DecodeError::TooManyRecords);
        }
        let record_count = answer_count
            .saturating_add(authority_count)
            .saturating_add(additional_count);
        if record_count > MAX_RECORDS {
            return Err(DecodeError::TooManyRecords);
        }

        let metadata = MessageMetadata {
            id,
            message_type: if flags & 0x8000 != 0 {
                MessageType::Response
            } else {
                MessageType::Query
            },
            op_code: OpCode::from_u8(((flags >> 11) & 0x0F) as u8),
            authoritative: flags & 0x0400 != 0,
            truncation: flags & 0x0200 != 0,
            recursion_desired: flags & 0x0100 != 0,
            recursion_available: flags & 0x0080 != 0,
            authentic_data: flags & 0x0020 != 0,
            checking_disabled: flags & 0x0010 != 0,
            response_code: ResponseCode::from_u16(flags & 0x000F),
        };

        // Do not preallocate from the untrusted counts. The vectors grow as
        // records are actually decoded from the buffer.
        let mut queries = Vec::new();
        for _ in 0..question_count {
            decoder.record()?;
            let name = decoder.read_name(true)?;
            let query_type = RecordType::from_u16(decoder.read_u16()?);
            let query_class = DNSClass::from_u16(decoder.read_u16()?);
            queries.push(Query {
                name,
                query_type,
                query_class,
            });
        }

        let mut answers = Vec::new();
        let mut authorities = Vec::new();
        let mut additionals = Vec::new();
        let mut edns = None;

        for _ in 0..answer_count {
            decoder.record()?;
            let record = decode_record(&mut decoder)?;
            if record.record_type() == RecordType::OPT {
                return Err(DecodeError::InvalidEdns);
            }
            answers.push(record);
        }
        for _ in 0..authority_count {
            decoder.record()?;
            let record = decode_record(&mut decoder)?;
            if record.record_type() == RecordType::OPT {
                return Err(DecodeError::InvalidEdns);
            }
            authorities.push(record);
        }
        for _ in 0..additional_count {
            decoder.record()?;
            let record = decode_record(&mut decoder)?;
            if record.record_type() == RecordType::OPT {
                if edns.is_some() {
                    return Err(DecodeError::MultipleEdns);
                }
                edns = Some(edns_from_record(&record)?);
            } else {
                additionals.push(record);
            }
        }

        if decoder.position() != bytes.len() {
            return Err(DecodeError::TrailingBytes);
        }

        let mut metadata = metadata;
        if let Some(edns) = &edns {
            let high = u16::from(edns.rcode_high) << 4;
            metadata.response_code = ResponseCode::from_u16(high | (u16::from(metadata.response_code) & 0x0F));
        }

        Ok(Message {
            metadata,
            queries,
            answers,
            authorities,
            additionals,
            edns,
        })
    }

    /// Encodes this message into wire format.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] when the message would exceed the DNS size
    /// limit or contains data that cannot be encoded.
    pub fn to_vec(&self) -> Result<Vec<u8>, EncodeError> {
        let mut output = Vec::with_capacity(512);
        output.extend_from_slice(&[0u8; 12]);

        for query in &self.queries {
            query.name.write_wire(&mut output)?;
            output.extend_from_slice(&query.query_type.to_u16().to_be_bytes());
            output.extend_from_slice(&query.query_class.to_u16().to_be_bytes());
        }
        for record in &self.answers {
            encode_record(&mut output, record)?;
        }
        for record in &self.authorities {
            encode_record(&mut output, record)?;
        }
        for record in &self.additionals {
            encode_record(&mut output, record)?;
        }
        let additional_count = self.additionals.len() + usize::from(self.edns.is_some());
        if let Some(edns) = &self.edns {
            encode_edns(&mut output, edns, self.metadata.response_code)?;
        }

        if output.len() > MAX_MESSAGE_SIZE {
            return Err(EncodeError::MessageTooLarge);
        }
        let question_count = u16::try_from(self.queries.len()).map_err(|_| EncodeError::MessageTooLarge)?;
        let answer_count = u16::try_from(self.answers.len()).map_err(|_| EncodeError::MessageTooLarge)?;
        let authority_count = u16::try_from(self.authorities.len()).map_err(|_| EncodeError::MessageTooLarge)?;
        let additional_count = u16::try_from(additional_count).map_err(|_| EncodeError::MessageTooLarge)?;

        let mut flags = 0u16;
        if self.metadata.message_type == MessageType::Response {
            flags |= 0x8000;
        }
        flags |= u16::from(self.metadata.op_code.to_u8() & 0x0F) << 11;
        if self.metadata.authoritative {
            flags |= 0x0400;
        }
        if self.metadata.truncation {
            flags |= 0x0200;
        }
        if self.metadata.recursion_desired {
            flags |= 0x0100;
        }
        if self.metadata.recursion_available {
            flags |= 0x0080;
        }
        if self.metadata.authentic_data {
            flags |= 0x0020;
        }
        if self.metadata.checking_disabled {
            flags |= 0x0010;
        }
        flags |= u16::from(self.metadata.response_code) & 0x000F;

        output[0..2].copy_from_slice(&self.metadata.id.to_be_bytes());
        output[2..4].copy_from_slice(&flags.to_be_bytes());
        output[4..6].copy_from_slice(&question_count.to_be_bytes());
        output[6..8].copy_from_slice(&answer_count.to_be_bytes());
        output[8..10].copy_from_slice(&authority_count.to_be_bytes());
        output[10..12].copy_from_slice(&additional_count.to_be_bytes());
        Ok(output)
    }

    /// Estimates the heap memory retained by this message.
    ///
    /// The estimate is used only to bound cache entries; it does not allocate
    /// and does not serialize the message.
    pub fn estimated_heap_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Message>();
        bytes += self.queries.capacity() * std::mem::size_of::<Query>();
        for query in &self.queries {
            bytes += query.name.heap_bytes();
        }
        for section in [&self.answers, &self.authorities, &self.additionals] {
            bytes += section.capacity() * std::mem::size_of::<Record>();
            for record in section {
                bytes += record.name.heap_bytes();
                bytes += record.data.estimated_heap_bytes();
            }
        }
        if let Some(edns) = &self.edns {
            bytes += edns.options.capacity() * std::mem::size_of::<EdnsOption>();
            bytes += edns.options.iter().map(|option| option.data.capacity()).sum::<usize>();
        }
        bytes
    }
}

fn decode_record(decoder: &mut Decoder<'_>) -> Result<Record, DecodeError> {
    let name = decoder.read_name(true)?;
    let record_type = RecordType::from_u16(decoder.read_u16()?);
    let dns_class = DNSClass::from_u16(decoder.read_u16()?);
    let ttl = decoder.read_u32()?;
    let length = decoder.read_u16()? as usize;
    let data = RData::decode(decoder, record_type, length)?;
    Ok(Record {
        name,
        dns_class,
        ttl,
        record_type,
        data,
    })
}

fn encode_record(output: &mut Vec<u8>, record: &Record) -> Result<(), EncodeError> {
    record.name.write_wire(output)?;
    output.extend_from_slice(&record.record_type.to_u16().to_be_bytes());
    output.extend_from_slice(&record.dns_class.to_u16().to_be_bytes());
    output.extend_from_slice(&record.ttl.to_be_bytes());
    let length_at = output.len();
    output.extend_from_slice(&[0, 0]);
    let start = output.len();
    record.data.encode(output)?;
    let length = output.len() - start;
    let length = u16::try_from(length).map_err(|_| EncodeError::MessageTooLarge)?;
    output[length_at..length_at + 2].copy_from_slice(&length.to_be_bytes());
    Ok(())
}

fn edns_from_record(record: &Record) -> Result<Edns, DecodeError> {
    if !record.name.is_root() {
        return Err(DecodeError::InvalidEdns);
    }
    let RData::Unknown(unknown) = &record.data else {
        return Err(DecodeError::InvalidEdns);
    };
    let flags = record.ttl as u16;
    let mut decoder = Decoder::new(&unknown.data);
    let mut options = Vec::new();
    while decoder.position() < unknown.data.len() {
        if options.len() >= 32 {
            return Err(DecodeError::InvalidEdns);
        }
        let code = decoder.read_u16()?;
        let length = decoder.read_u16()? as usize;
        let data = decoder.read_bytes(length)?.to_vec();
        options.push(EdnsOption {
            code,
            data,
        });
    }
    Ok(Edns {
        max_payload: record.dns_class.to_u16(),
        version: ((record.ttl >> 16) & 0xFF) as u8,
        rcode_high: ((record.ttl >> 24) & 0xFF) as u8,
        dnssec_ok: flags & 0x8000 != 0,
        options,
    })
}

fn encode_edns(output: &mut Vec<u8>, edns: &Edns, response_code: ResponseCode) -> Result<(), EncodeError> {
    output.push(0);
    output.extend_from_slice(&RecordType::OPT.to_u16().to_be_bytes());
    output.extend_from_slice(&edns.max_payload.to_be_bytes());
    let rcode_high = (u16::from(response_code) >> 4) as u8;
    let ttl = (u32::from(rcode_high) << 24) | (u32::from(edns.version) << 16) | if edns.dnssec_ok { 0x8000 } else { 0 };
    output.extend_from_slice(&ttl.to_be_bytes());
    let length_at = output.len();
    output.extend_from_slice(&[0, 0]);
    let start = output.len();
    for option in &edns.options {
        output.extend_from_slice(&option.code.to_be_bytes());
        let length = u16::try_from(option.data.len()).map_err(|_| EncodeError::InvalidRdata)?;
        output.extend_from_slice(&length.to_be_bytes());
        output.extend_from_slice(&option.data);
    }
    let length = output.len() - start;
    let length = u16::try_from(length).map_err(|_| EncodeError::MessageTooLarge)?;
    output[length_at..length_at + 2].copy_from_slice(&length.to_be_bytes());
    Ok(())
}

/// A bounded reader over a DNS message.
pub(crate) struct Decoder<'a> {
    buffer: &'a [u8],
    position: usize,
    ends: SmallVec<usize, 4>,
    budget: DecodeBudget,
}

impl<'a> Decoder<'a> {
    fn new(buffer: &'a [u8]) -> Self {
        Decoder {
            buffer,
            position: 0,
            ends: SmallVec::new(),
            budget: DecodeBudget::new(),
        }
    }

    #[cfg(test)]
    fn at(buffer: &'a [u8], position: usize) -> Self {
        let mut decoder = Self::new(buffer);
        decoder.position = position;
        decoder
    }

    pub(crate) fn position(&self) -> usize {
        self.position
    }

    fn current_end(&self) -> usize {
        self.ends.last().copied().unwrap_or(self.buffer.len())
    }

    pub(crate) fn record(&mut self) -> Result<(), DecodeError> {
        self.budget.record()
    }

    pub(crate) fn begin_rdata(&mut self, length: usize) -> Result<usize, DecodeError> {
        let end = self.position.checked_add(length).ok_or(DecodeError::UnexpectedEnd)?;
        if end > self.current_end() {
            return Err(DecodeError::UnexpectedEnd);
        }
        self.ends.push(end);
        Ok(end)
    }

    pub(crate) fn end_rdata(&mut self, end: usize) -> Result<(), DecodeError> {
        if self.position != end {
            return Err(DecodeError::RdataLengthMismatch);
        }
        if self.ends.pop() != Some(end) {
            return Err(DecodeError::RdataLengthMismatch);
        }
        Ok(())
    }

    pub(crate) fn read_u8(&mut self) -> Result<u8, DecodeError> {
        if self.position >= self.current_end() {
            return Err(DecodeError::UnexpectedEnd);
        }
        let byte = *self.buffer.get(self.position).ok_or(DecodeError::UnexpectedEnd)?;
        self.position += 1;
        Ok(byte)
    }

    pub(crate) fn read_u16(&mut self) -> Result<u16, DecodeError> {
        let bytes = self.read_array::<2>()?;
        Ok(u16::from_be_bytes(bytes))
    }

    pub(crate) fn read_u32(&mut self) -> Result<u32, DecodeError> {
        let bytes = self.read_array::<4>()?;
        Ok(u32::from_be_bytes(bytes))
    }

    pub(crate) fn read_array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let bytes = self.read_bytes(N)?;
        let mut array = [0u8; N];
        array.copy_from_slice(bytes);
        Ok(array)
    }

    pub(crate) fn read_bytes(&mut self, length: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.position.checked_add(length).ok_or(DecodeError::UnexpectedEnd)?;
        if end > self.current_end() {
            return Err(DecodeError::UnexpectedEnd);
        }
        let bytes = &self.buffer[self.position..end];
        self.position = end;
        Ok(bytes)
    }

    pub(crate) fn read_rest(&mut self) -> Result<&'a [u8], DecodeError> {
        let end = self.current_end().min(self.buffer.len());
        if self.position > end {
            return Err(DecodeError::UnexpectedEnd);
        }
        let bytes = &self.buffer[self.position..end];
        self.position = end;
        Ok(bytes)
    }

    pub(crate) fn read_char_string(&mut self) -> Result<&'a [u8], DecodeError> {
        let length = self.read_u8()? as usize;
        self.read_bytes(length)
    }

    pub(crate) fn read_vec_u8(&mut self) -> Result<Vec<u8>, DecodeError> {
        self.read_char_string().map(|bytes| bytes.to_vec())
    }

    pub(crate) fn read_ipv4(&mut self) -> Result<std::net::Ipv4Addr, DecodeError> {
        Ok(std::net::Ipv4Addr::from(self.read_array::<4>()?))
    }

    pub(crate) fn read_ipv6(&mut self) -> Result<std::net::Ipv6Addr, DecodeError> {
        Ok(std::net::Ipv6Addr::from(self.read_array::<16>()?))
    }

    pub(crate) fn read_name(&mut self, allow_compression: bool) -> Result<Name, DecodeError> {
        let start = self.position;
        let mut current = start;
        let mut resume = None;
        let mut limit = start;
        let mut wire: SmallVec<u8, 24> = SmallVec::new();
        let mut hops = 0u32;

        loop {
            let length = *self.buffer.get(current).ok_or(DecodeError::UnexpectedEnd)?;
            if length == 0 {
                current += 1;
                self.position = resume.unwrap_or(current);
                if wire.len() + 1 > super::MAX_NAME_SIZE {
                    return Err(DecodeError::NameTooLong);
                }
                return Name::from_wire(&wire);
            }
            match length & 0xC0 {
                0xC0 => {
                    if !allow_compression {
                        return Err(DecodeError::CompressionNotAllowed);
                    }
                    let second = *self.buffer.get(current + 1).ok_or(DecodeError::UnexpectedEnd)?;
                    let pointer = (usize::from(length & 0x3F) << 8) | usize::from(second);
                    if pointer >= limit {
                        return Err(DecodeError::PointerNotBackward);
                    }
                    hops += 1;
                    if hops > super::MAX_POINTER_HOPS {
                        return Err(DecodeError::TooManyPointers);
                    }
                    self.budget.jump()?;
                    limit = pointer;
                    resume.get_or_insert(current + 2);
                    current = pointer;
                }
                0x00 => {
                    let length = usize::from(length);
                    let end = current + 1 + length;
                    let bound = if resume.is_some() {
                        self.buffer.len()
                    } else {
                        self.current_end()
                    };
                    if end > bound {
                        return Err(DecodeError::UnexpectedEnd);
                    }
                    if wire.len() + 1 + length + 1 > super::MAX_NAME_SIZE {
                        return Err(DecodeError::NameTooLong);
                    }
                    wire.push(length as u8);
                    wire.extend_from_slice(&self.buffer[current + 1..end]);
                    current = end;
                }
                other => return Err(DecodeError::ReservedLabelType(other)),
            }
        }
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::wire::{
        A, AAAA, Alpn, CNAME, DNSKEY, MX, NSEC3, RData, RRSIG, SOA, SRV, SVCB, SvcParamKey, SvcParamValue, TXT,
    };

    fn query_message() -> Vec<u8> {
        let mut message = Message::query();
        message.metadata.id = 7;
        message.add_query(Query::query(Name::from_ascii("example.test.").unwrap(), RecordType::A));
        message.to_vec().unwrap()
    }

    #[test]
    fn round_trips_supported_records() {
        let name = Name::from_ascii("example.test.").unwrap();
        let mut message = Message::response(42, OpCode::Query);
        message.metadata.recursion_available = true;
        message.add_query(Query::query(name.clone(), RecordType::ANY));
        message.add_answer(Record::from_rdata(name.clone(), 30, RData::A(A(std::net::Ipv4Addr::LOCALHOST))));
        message.add_answer(Record::from_rdata(
            name.clone(),
            30,
            RData::AAAA(AAAA(std::net::Ipv6Addr::LOCALHOST)),
        ));
        message.add_answer(Record::from_rdata(
            name.clone(),
            30,
            RData::CNAME(CNAME(Name::from_ascii("alias.test.").unwrap())),
        ));
        message.add_answer(Record::from_rdata(
            name.clone(),
            30,
            RData::MX(MX {
                preference: 10,
                exchange: Name::from_ascii("mail.test.").unwrap(),
            }),
        ));
        message.add_answer(Record::from_rdata(name.clone(), 30, RData::TXT(TXT(vec![b"hello".to_vec()]))));
        message.add_answer(Record::from_rdata(
            name.clone(),
            30,
            RData::SRV(SRV {
                priority: 1,
                weight: 2,
                port: 443,
                target: Name::from_ascii("svc.test.").unwrap(),
            }),
        ));
        message.add_answer(Record::from_rdata(
            name.clone(),
            30,
            RData::HTTPS(SVCB::new(
                1,
                Name::from_ascii("svc.test.").unwrap(),
                vec![
                    (SvcParamKey::Alpn, SvcParamValue::Alpn(Alpn(vec!["h2".to_owned()]))),
                    (SvcParamKey::Port, SvcParamValue::Port(8443)),
                ],
            )),
        ));
        message.add_authority(Record::from_rdata(
            name.clone(),
            30,
            RData::SOA(SOA {
                mname: Name::from_ascii("ns.test.").unwrap(),
                rname: Name::from_ascii("hostmaster.test.").unwrap(),
                serial: 1,
                refresh: 2,
                retry: 3,
                expire: 4,
                minimum: 5,
            }),
        ));
        message.add_additional(Record::from_rdata(
            name.clone(),
            30,
            RData::DNSKEY(DNSKEY {
                flags: 257,
                protocol: 3,
                algorithm: 8,
                public_key: vec![1, 2, 3],
            }),
        ));
        message.add_additional(Record::from_rdata(
            name.clone(),
            30,
            RData::RRSIG(RRSIG {
                type_covered: RecordType::A,
                algorithm: 8,
                labels: 2,
                original_ttl: 30,
                expiration: 2_000_000_000,
                inception: 1_900_000_000,
                key_tag: 20326,
                signer_name: Name::from_ascii("test.").unwrap(),
                signature: vec![9; 16],
            }),
        ));
        message.add_additional(Record::from_rdata(
            name.clone(),
            30,
            RData::NSEC3(NSEC3 {
                hash_algorithm: 1,
                flags: 0,
                iterations: 0,
                salt: Vec::new(),
                next_hashed_owner_name: vec![1, 2, 3],
                type_bit_maps: vec![0, 1, 0x40],
            }),
        ));
        let bytes = message.to_vec().unwrap();
        let parsed = Message::from_vec(&bytes).unwrap();
        assert_eq!(parsed, message);
    }

    #[test]
    fn rejects_pointer_loops_and_forward_pointers() {
        let mut bytes = vec![0u8; 12];
        bytes[4..6].copy_from_slice(&1u16.to_be_bytes());
        bytes.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1]);
        assert_eq!(Message::from_vec(&bytes), Err(DecodeError::PointerNotBackward));

        let mut bytes = vec![0u8; 12];
        bytes[4..6].copy_from_slice(&1u16.to_be_bytes());
        bytes.extend_from_slice(&[0xC0, 0x20, 0, 1, 0, 1]);
        assert_eq!(Message::from_vec(&bytes), Err(DecodeError::PointerNotBackward));
    }

    #[test]
    fn rejects_reserved_label_types_and_long_labels() {
        let mut bytes = vec![0u8; 12];
        bytes[4..6].copy_from_slice(&1u16.to_be_bytes());
        bytes.extend_from_slice(&[0x40, 0, 1, 0, 1]);
        assert!(matches!(Message::from_vec(&bytes), Err(DecodeError::ReservedLabelType(0x40))));

        let mut bytes = vec![0u8; 12];
        bytes[4..6].copy_from_slice(&1u16.to_be_bytes());
        bytes.push(64);
        bytes.extend_from_slice(&[b'a'; 64]);
        bytes.extend_from_slice(&[0, 0, 1, 0, 1]);
        assert_eq!(Message::from_vec(&bytes), Err(DecodeError::ReservedLabelType(0x40)));
    }

    #[test]
    fn rejects_trailing_bytes() {
        let mut bytes = query_message();
        bytes.push(0);
        assert_eq!(Message::from_vec(&bytes), Err(DecodeError::TrailingBytes));
    }

    fn opt_record(owner: Name) -> Record {
        Record {
            name: owner,
            dns_class: crate::wire::DNSClass::Unknown(1232),
            ttl: 0,
            record_type: RecordType::OPT,
            data: RData::Unknown(crate::wire::UnknownRData {
                record_type: RecordType::OPT,
                data: Vec::new(),
            }),
        }
    }

    #[test]
    fn rejects_opt_in_non_additional_sections() {
        let mut message = Message::response(1, OpCode::Query);
        message.add_answer(opt_record(Name::root()));
        assert_eq!(Message::from_vec(&message.to_vec().unwrap()), Err(DecodeError::InvalidEdns));

        let mut message = Message::response(1, OpCode::Query);
        message.add_authority(opt_record(Name::root()));
        assert_eq!(Message::from_vec(&message.to_vec().unwrap()), Err(DecodeError::InvalidEdns));
    }

    #[test]
    fn rejects_duplicate_and_non_root_opt_records() {
        let mut message = Message::response(1, OpCode::Query);
        message.add_additional(opt_record(Name::root()));
        message.add_additional(opt_record(Name::root()));
        assert_eq!(Message::from_vec(&message.to_vec().unwrap()), Err(DecodeError::MultipleEdns));

        let mut message = Message::response(1, OpCode::Query);
        message.add_additional(opt_record(Name::from_ascii("example.test.").unwrap()));
        assert_eq!(Message::from_vec(&message.to_vec().unwrap()), Err(DecodeError::InvalidEdns));
    }

    #[test]
    fn rejects_malformed_edns_option_lengths() {
        let mut message = Message::response(1, OpCode::Query);
        let mut record = opt_record(Name::root());
        record.data = RData::Unknown(crate::wire::UnknownRData {
            record_type: RecordType::OPT,
            data: vec![0, 10, 0, 4, 1, 2],
        });
        message.add_additional(record);
        assert_eq!(Message::from_vec(&message.to_vec().unwrap()), Err(DecodeError::UnexpectedEnd));
    }

    #[test]
    fn rejects_huge_counts_without_allocating_them() {
        let mut bytes = vec![0u8; 12];
        bytes[4..6].copy_from_slice(&1u16.to_be_bytes());
        bytes[6..8].copy_from_slice(&u16::MAX.to_be_bytes());
        bytes[8..10].copy_from_slice(&u16::MAX.to_be_bytes());
        bytes[10..12].copy_from_slice(&u16::MAX.to_be_bytes());
        assert_eq!(Message::from_vec(&bytes), Err(DecodeError::TooManyRecords));
    }

    fn push_name(output: &mut Vec<u8>, name: &str) {
        output.extend_from_slice(Name::from_ascii(name).unwrap().labels_wire());
        output.push(0);
    }

    fn svcb_message(rdata: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; 12];
        bytes[0..2].copy_from_slice(&1u16.to_be_bytes());
        bytes[2..4].copy_from_slice(&0x8000u16.to_be_bytes());
        bytes[4..6].copy_from_slice(&1u16.to_be_bytes());
        bytes[6..8].copy_from_slice(&1u16.to_be_bytes());
        push_name(&mut bytes, "example.test.");
        bytes.extend_from_slice(&64u16.to_be_bytes());
        bytes.extend_from_slice(&1u16.to_be_bytes());
        push_name(&mut bytes, "example.test.");
        bytes.extend_from_slice(&64u16.to_be_bytes());
        bytes.extend_from_slice(&1u16.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        bytes.extend_from_slice(rdata);
        bytes
    }

    #[test]
    fn rejects_out_of_order_svcb_parameters() {
        let mut rdata = vec![0, 1];
        push_name(&mut rdata, "svc.test.");
        // Port (3) before Alpn (1) violates RFC 9460 ordering.
        rdata.extend_from_slice(&[0, 3, 0, 2, 0, 1, 0, 1, 0, 3, b'h', b'2']);
        assert_eq!(
            Message::from_vec(&svcb_message(&rdata)),
            Err(DecodeError::InvalidRdata("service parameters are not strictly increasing"))
        );
    }

    #[test]
    fn rejects_compressed_svcb_target() {
        let mut rdata = vec![0, 1, 0xC0, 0x0C];
        rdata.extend_from_slice(&[0, 3, 0, 2, 0, 1]);
        assert_eq!(
            Message::from_vec(&svcb_message(&rdata)),
            Err(DecodeError::CompressionNotAllowed)
        );
    }

    fn svcb_message_with(params: Vec<(SvcParamKey, SvcParamValue)>) -> Result<Vec<u8>, EncodeError> {
        let mut message = Message::response(1, OpCode::Query);
        message.add_answer(Record::from_rdata(
            Name::from_ascii("example.test.").unwrap(),
            30,
            RData::SVCB(SVCB::new(1, Name::from_ascii("svc.test.").unwrap(), params)),
        ));
        message.to_vec()
    }

    #[test]
    fn rejects_invalid_svcb_values_on_encode() {
        let invalid = [
            (SvcParamKey::Alpn, SvcParamValue::Alpn(Alpn(Vec::new()))),
            (SvcParamKey::Alpn, SvcParamValue::Alpn(Alpn(vec![String::new()]))),
            (SvcParamKey::Alpn, SvcParamValue::Alpn(Alpn(vec!["x".repeat(256)]))),
            (
                SvcParamKey::Alpn,
                SvcParamValue::Alpn(Alpn((0..17).map(|_| "h2".to_owned()).collect())),
            ),
            (SvcParamKey::Ipv4Hint, SvcParamValue::Ipv4Hint(crate::wire::IpHint(Vec::new()))),
            (
                SvcParamKey::Ipv6Hint,
                SvcParamValue::Ipv6Hint(crate::wire::Ipv6Hint(Vec::new())),
            ),
            (
                SvcParamKey::Mandatory,
                SvcParamValue::Mandatory(crate::wire::Mandatory(Vec::new())),
            ),
        ];
        for (key, value) in invalid {
            assert_eq!(svcb_message_with(vec![(key, value)]), Err(EncodeError::InvalidRdata));
        }
        let valid =
            svcb_message_with(vec![(SvcParamKey::Alpn, SvcParamValue::Alpn(Alpn(vec!["h2".to_owned()])))]).unwrap();
        assert!(valid.len() > 12);
    }

    #[test]
    fn rejects_mismatched_or_duplicate_svcb_keys_on_encode() {
        let cases = [
            vec![(SvcParamKey::Port, SvcParamValue::Alpn(Alpn(vec!["h2".to_owned()])))],
            vec![
                (SvcParamKey::Port, SvcParamValue::Port(1)),
                (SvcParamKey::Port, SvcParamValue::Port(2)),
            ],
            vec![(SvcParamKey::NoDefaultAlpn, SvcParamValue::NoDefaultAlpn)],
            vec![(
                SvcParamKey::Mandatory,
                SvcParamValue::Mandatory(crate::wire::Mandatory(vec![SvcParamKey::Port])),
            )],
        ];
        for params in cases {
            let mut message = Message::response(1, OpCode::Query);
            message.add_answer(Record::from_rdata(
                Name::from_ascii("example.test.").unwrap(),
                30,
                RData::SVCB(SVCB::new(1, Name::from_ascii("svc.test.").unwrap(), params)),
            ));
            assert_eq!(message.to_vec(), Err(EncodeError::InvalidRdata));
        }
    }

    #[test]
    fn rejects_excessive_pointer_chains() {
        let mut bytes = vec![0u8]; // root at offset 0
        let mut previous = 0usize;
        for _ in 0..33 {
            let current = bytes.len();
            let pointer = 0xC000u16 | previous as u16;
            bytes.extend_from_slice(&pointer.to_be_bytes());
            previous = current;
        }
        let mut decoder = Decoder::at(&bytes, previous);
        assert_eq!(decoder.read_name(true), Err(DecodeError::TooManyPointers));
    }

    #[test]
    fn pointer_budget_is_enforced() {
        let mut decoder = Decoder::at(&[0], 0);
        for _ in 0..16_384 {
            decoder.budget.jump().unwrap();
        }
        assert_eq!(decoder.budget.jump(), Err(DecodeError::PointerBudgetExhausted));
    }

    #[test]
    fn rejects_invalid_svcb_values_on_decode() {
        let cases: &[&[u8]] = &[
            // Empty ALPN list.
            &[0, 1, 0, 1, 0, 0],
            // Zero-length ALPN identifier.
            &[0, 1, 0, 1, 0, 1, 0],
            // Empty ipv4hint.
            &[0, 1, 0, 4, 0, 0],
            // ipv4hint length not a multiple of four.
            &[0, 1, 0, 4, 0, 6, 1, 2, 3, 4, 5, 6],
            // mandatory list containing mandatory itself.
            &[0, 1, 0, 0, 0, 2, 0, 0],
        ];
        for (index, params) in cases.iter().enumerate() {
            let mut rdata = vec![0, 1];
            push_name(&mut rdata, "svc.test.");
            rdata.extend_from_slice(params);
            assert!(Message::from_vec(&svcb_message(&rdata)).is_err(), "case {index} was accepted");
        }
    }

    #[test]
    fn rejects_duplicate_svcb_parameters() {
        let mut message = Message::response(1, OpCode::Query);
        message.add_answer(Record::from_rdata(
            Name::from_ascii("example.test.").unwrap(),
            30,
            RData::SVCB(SVCB::new(
                1,
                Name::from_ascii("svc.test.").unwrap(),
                vec![
                    (SvcParamKey::Port, SvcParamValue::Port(1)),
                    (SvcParamKey::Port, SvcParamValue::Port(2)),
                ],
            )),
        ));
        assert_eq!(message.to_vec(), Err(EncodeError::InvalidRdata));
    }
}
