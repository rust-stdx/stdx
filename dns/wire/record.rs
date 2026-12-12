//! Resource records and record types.

use std::fmt;

use super::{Name, RData};

/// A DNS resource record type.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum RecordType {
    /// IPv4 address (RFC 1035).
    A,
    /// IPv6 address (RFC 3596).
    AAAA,
    /// All cached records.
    ANY,
    /// Certification Authority Authorization (RFC 6844).
    CAA,
    /// Child DS (RFC 7344).
    CDS,
    /// Child DNSKEY (RFC 7344).
    CDNSKEY,
    /// Certificate (RFC 4398).
    CERT,
    /// Canonical name (RFC 1035).
    CNAME,
    /// Delegation name (RFC 6672).
    DNAME,
    /// DNS key (RFC 4034).
    DNSKEY,
    /// Delegation signer (RFC 4034).
    DS,
    /// Host information (RFC 1035).
    HINFO,
    /// Service binding (RFC 9460).
    HTTPS,
    /// Mail exchange (RFC 1035).
    MX,
    /// Naming authority pointer (RFC 3403).
    NAPTR,
    /// Name server (RFC 1035).
    NS,
    /// Next secure record (RFC 4034).
    NSEC,
    /// NSEC version 3 (RFC 5155).
    NSEC3,
    /// NSEC3 parameters (RFC 5155).
    NSEC3PARAM,
    /// EDNS option pseudo-record (RFC 6891).
    OPT,
    /// Pointer (RFC 1035).
    PTR,
    /// DNSSEC signature (RFC 4034).
    RRSIG,
    /// Signature (RFC 2535).
    SIG,
    /// Start of authority (RFC 1035).
    SOA,
    /// Service locator (RFC 2782).
    SRV,
    /// SSH public key fingerprint (RFC 4255).
    SSHFP,
    /// Service binding (RFC 9460).
    SVCB,
    /// TLSA certificate association (RFC 6698).
    TLSA,
    /// Transaction signature (RFC 8945).
    TSIG,
    /// Text (RFC 1035).
    TXT,
    /// Unrecognized record type.
    Unknown(u16),
}

impl RecordType {
    /// Returns the numeric wire value.
    pub fn to_u16(self) -> u16 {
        match self {
            RecordType::A => 1,
            RecordType::AAAA => 28,
            RecordType::NS => 2,
            RecordType::CNAME => 5,
            RecordType::SOA => 6,
            RecordType::PTR => 12,
            RecordType::HINFO => 13,
            RecordType::MX => 15,
            RecordType::TXT => 16,
            RecordType::RRSIG => 46,
            RecordType::SIG => 24,
            RecordType::NSEC => 47,
            RecordType::DNSKEY => 48,
            RecordType::DNAME => 39,
            RecordType::NSEC3 => 50,
            RecordType::NSEC3PARAM => 51,
            RecordType::TLSA => 52,
            RecordType::SSHFP => 44,
            RecordType::SVCB => 64,
            RecordType::HTTPS => 65,
            RecordType::DS => 43,
            RecordType::CDS => 59,
            RecordType::CDNSKEY => 60,
            RecordType::OPT => 41,
            RecordType::CAA => 257,
            RecordType::NAPTR => 35,
            RecordType::SRV => 33,
            RecordType::CERT => 37,
            RecordType::TSIG => 250,
            RecordType::ANY => 255,
            RecordType::Unknown(value) => value,
        }
    }

    /// Builds a record type from its numeric wire value.
    pub fn from_u16(value: u16) -> Self {
        match value {
            1 => RecordType::A,
            28 => RecordType::AAAA,
            2 => RecordType::NS,
            5 => RecordType::CNAME,
            6 => RecordType::SOA,
            12 => RecordType::PTR,
            13 => RecordType::HINFO,
            15 => RecordType::MX,
            16 => RecordType::TXT,
            24 => RecordType::SIG,
            33 => RecordType::SRV,
            35 => RecordType::NAPTR,
            37 => RecordType::CERT,
            39 => RecordType::DNAME,
            41 => RecordType::OPT,
            43 => RecordType::DS,
            44 => RecordType::SSHFP,
            46 => RecordType::RRSIG,
            47 => RecordType::NSEC,
            48 => RecordType::DNSKEY,
            50 => RecordType::NSEC3,
            51 => RecordType::NSEC3PARAM,
            52 => RecordType::TLSA,
            59 => RecordType::CDS,
            60 => RecordType::CDNSKEY,
            64 => RecordType::SVCB,
            65 => RecordType::HTTPS,
            250 => RecordType::TSIG,
            255 => RecordType::ANY,
            257 => RecordType::CAA,
            other => RecordType::Unknown(other),
        }
    }

    /// Returns whether this is an address record.
    pub fn is_ip_addr(self) -> bool {
        matches!(self, RecordType::A | RecordType::AAAA)
    }

    /// Returns whether this is a CNAME record.
    pub fn is_cname(self) -> bool {
        self == RecordType::CNAME
    }
}

impl fmt::Display for RecordType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecordType::A => f.write_str("A"),
            RecordType::AAAA => f.write_str("AAAA"),
            RecordType::ANY => f.write_str("ANY"),
            RecordType::CAA => f.write_str("CAA"),
            RecordType::CDS => f.write_str("CDS"),
            RecordType::CDNSKEY => f.write_str("CDNSKEY"),
            RecordType::CERT => f.write_str("CERT"),
            RecordType::CNAME => f.write_str("CNAME"),
            RecordType::DNAME => f.write_str("DNAME"),
            RecordType::DNSKEY => f.write_str("DNSKEY"),
            RecordType::DS => f.write_str("DS"),
            RecordType::HINFO => f.write_str("HINFO"),
            RecordType::HTTPS => f.write_str("HTTPS"),
            RecordType::MX => f.write_str("MX"),
            RecordType::NAPTR => f.write_str("NAPTR"),
            RecordType::NS => f.write_str("NS"),
            RecordType::NSEC => f.write_str("NSEC"),
            RecordType::NSEC3 => f.write_str("NSEC3"),
            RecordType::NSEC3PARAM => f.write_str("NSEC3PARAM"),
            RecordType::OPT => f.write_str("OPT"),
            RecordType::PTR => f.write_str("PTR"),
            RecordType::RRSIG => f.write_str("RRSIG"),
            RecordType::SIG => f.write_str("SIG"),
            RecordType::SOA => f.write_str("SOA"),
            RecordType::SRV => f.write_str("SRV"),
            RecordType::SSHFP => f.write_str("SSHFP"),
            RecordType::SVCB => f.write_str("SVCB"),
            RecordType::TLSA => f.write_str("TLSA"),
            RecordType::TSIG => f.write_str("TSIG"),
            RecordType::TXT => f.write_str("TXT"),
            RecordType::Unknown(value) => write!(f, "TYPE{value}"),
        }
    }
}

impl core::str::FromStr for RecordType {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        let upper = value.to_ascii_uppercase();
        let record_type = match upper.as_str() {
            "A" => RecordType::A,
            "AAAA" => RecordType::AAAA,
            "ANY" => RecordType::ANY,
            "CAA" => RecordType::CAA,
            "CDS" => RecordType::CDS,
            "CDNSKEY" => RecordType::CDNSKEY,
            "CERT" => RecordType::CERT,
            "CNAME" => RecordType::CNAME,
            "DNAME" => RecordType::DNAME,
            "DNSKEY" => RecordType::DNSKEY,
            "DS" => RecordType::DS,
            "HINFO" => RecordType::HINFO,
            "HTTPS" => RecordType::HTTPS,
            "MX" => RecordType::MX,
            "NAPTR" => RecordType::NAPTR,
            "NS" => RecordType::NS,
            "NSEC" => RecordType::NSEC,
            "NSEC3" => RecordType::NSEC3,
            "NSEC3PARAM" => RecordType::NSEC3PARAM,
            "OPT" => RecordType::OPT,
            "PTR" => RecordType::PTR,
            "RRSIG" => RecordType::RRSIG,
            "SIG" => RecordType::SIG,
            "SOA" => RecordType::SOA,
            "SRV" => RecordType::SRV,
            "SSHFP" => RecordType::SSHFP,
            "SVCB" => RecordType::SVCB,
            "TLSA" => RecordType::TLSA,
            "TSIG" => RecordType::TSIG,
            "TXT" => RecordType::TXT,
            _ => {
                let number = upper
                    .strip_prefix("TYPE")
                    .and_then(|number| number.parse::<u16>().ok())
                    .ok_or(())?;
                RecordType::from_u16(number)
            }
        };
        Ok(record_type)
    }
}

/// A DNS class.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum DNSClass {
    /// Internet class.
    IN,
    /// Chaos class.
    CH,
    /// Hesiod class.
    HS,
    /// No class.
    NONE,
    /// Any class.
    ANY,
    /// Unrecognized class.
    Unknown(u16),
}

impl DNSClass {
    /// Returns the numeric wire value.
    pub fn to_u16(self) -> u16 {
        match self {
            DNSClass::IN => 1,
            DNSClass::CH => 3,
            DNSClass::HS => 4,
            DNSClass::NONE => 254,
            DNSClass::ANY => 255,
            DNSClass::Unknown(value) => value,
        }
    }

    /// Builds a class from its numeric wire value.
    pub fn from_u16(value: u16) -> Self {
        match value {
            1 => DNSClass::IN,
            3 => DNSClass::CH,
            4 => DNSClass::HS,
            254 => DNSClass::NONE,
            255 => DNSClass::ANY,
            other => DNSClass::Unknown(other),
        }
    }
}

impl fmt::Display for DNSClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DNSClass::IN => f.write_str("IN"),
            DNSClass::CH => f.write_str("CH"),
            DNSClass::HS => f.write_str("HS"),
            DNSClass::NONE => f.write_str("NONE"),
            DNSClass::ANY => f.write_str("ANY"),
            DNSClass::Unknown(value) => write!(f, "CLASS{value}"),
        }
    }
}

/// One DNS resource record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Record {
    /// The owner name.
    pub name: Name,
    /// The record class.
    pub dns_class: DNSClass,
    /// The time to live in seconds.
    pub ttl: u32,
    /// The record type from the message header.
    ///
    /// This can differ from the type implied by [`Record::data`] for aliases
    /// such as `CDS` that share an RDATA format with another type. Use
    /// [`Record::record_type`] when re-encoding or matching a record; it is
    /// the authoritative type.
    pub record_type: RecordType,
    /// The record data.
    pub data: RData,
}

impl Record {
    /// Creates a record in the IN class.
    pub fn from_rdata(name: Name, ttl: u32, data: RData) -> Self {
        Record {
            name,
            dns_class: DNSClass::IN,
            ttl,
            record_type: data.record_type(),
            data,
        }
    }

    /// Returns the record type from the message header.
    pub fn record_type(&self) -> RecordType {
        self.record_type
    }
}
