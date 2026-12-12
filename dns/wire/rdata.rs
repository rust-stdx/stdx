//! Resource record data.
#![allow(clippy::upper_case_acronyms)]

use std::net::{Ipv4Addr, Ipv6Addr};

use small_collections::SmallVec;

use super::{DecodeError, EncodeError, MAX_LABEL_SIZE, Name, RecordType, message::Decoder};

/// An IPv4 address record.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct A(pub Ipv4Addr);

/// An IPv6 address record.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct AAAA(pub Ipv6Addr);

/// A canonical-name record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CNAME(pub Name);

/// A name-server record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NS(pub Name);

/// A pointer record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PTR(pub Name);

/// A delegation-name record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DNAME(pub Name);

/// A start-of-authority record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SOA {
    /// Primary name server.
    pub mname: Name,
    /// Responsible mailbox.
    pub rname: Name,
    /// Zone serial number.
    pub serial: u32,
    /// Refresh interval.
    pub refresh: u32,
    /// Retry interval.
    pub retry: u32,
    /// Expiry interval.
    pub expire: u32,
    /// Negative-caching TTL.
    pub minimum: u32,
}

/// A mail-exchange record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MX {
    /// Preference value; lower is preferred.
    pub preference: u16,
    /// Mail exchanger name.
    pub exchange: Name,
}

/// A text record.
///
/// Each element is one character-string (at most 255 bytes).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TXT(pub Vec<Vec<u8>>);

/// A service-locator record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SRV {
    /// Priority; lower is preferred.
    pub priority: u16,
    /// Relative weight among equal priorities.
    pub weight: u16,
    /// Service port.
    pub port: u16,
    /// Target host.
    pub target: Name,
}

/// A naming-authority pointer record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NAPTR {
    /// Processing order.
    pub order: u16,
    /// Preference among equal orders.
    pub preference: u16,
    /// Flags.
    pub flags: Vec<u8>,
    /// Service parameters.
    pub services: Vec<u8>,
    /// Regular expression.
    pub regexp: Vec<u8>,
    /// Replacement name.
    pub replacement: Name,
}

/// A certification-authority authorization record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CAA {
    /// Flags.
    pub flags: u8,
    /// Property tag.
    pub tag: Vec<u8>,
    /// Property value.
    pub value: Vec<u8>,
}

/// A TLSA certificate association record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TLSA {
    /// Certificate usage.
    pub usage: u8,
    /// Selector.
    pub selector: u8,
    /// Matching type.
    pub matching: u8,
    /// Certificate association data.
    pub data: Vec<u8>,
}

/// An SSH public key fingerprint record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SSHFP {
    /// Public-key algorithm.
    pub algorithm: u8,
    /// Fingerprint type.
    pub fingerprint_type: u8,
    /// Fingerprint data.
    pub fingerprint: Vec<u8>,
}

/// A delegation-signer record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DS {
    /// Key tag.
    pub key_tag: u16,
    /// Security algorithm.
    pub algorithm: u8,
    /// Digest type.
    pub digest_type: u8,
    /// Digest data.
    pub digest: Vec<u8>,
}

/// A DNSKEY record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DNSKEY {
    /// Key flags.
    pub flags: u16,
    /// Protocol; must be 3 for DNSSEC.
    pub protocol: u8,
    /// Security algorithm.
    pub algorithm: u8,
    /// Public key data.
    pub public_key: Vec<u8>,
}

/// An RRSIG record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RRSIG {
    /// Type of the covered RRset.
    pub type_covered: RecordType,
    /// Security algorithm.
    pub algorithm: u8,
    /// Number of labels in the original owner name.
    pub labels: u8,
    /// Original TTL.
    pub original_ttl: u32,
    /// Signature expiration time.
    pub expiration: u32,
    /// Signature inception time.
    pub inception: u32,
    /// Key tag of the signing key.
    pub key_tag: u16,
    /// Signer's name.
    pub signer_name: Name,
    /// Signature data.
    pub signature: Vec<u8>,
}

/// An NSEC record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NSEC {
    /// Next owner name in canonical order.
    pub next_domain_name: Name,
    /// Type bitmap, in wire format.
    pub type_bit_maps: Vec<u8>,
}

/// An NSEC3 record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NSEC3 {
    /// Hash algorithm.
    pub hash_algorithm: u8,
    /// Flags.
    pub flags: u8,
    /// Additional hash iterations.
    pub iterations: u16,
    /// Salt.
    pub salt: Vec<u8>,
    /// Next hashed owner name.
    pub next_hashed_owner_name: Vec<u8>,
    /// Type bitmap, in wire format.
    pub type_bit_maps: Vec<u8>,
}

/// An NSEC3PARAM record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NSEC3PARAM {
    /// Hash algorithm.
    pub hash_algorithm: u8,
    /// Flags.
    pub flags: u8,
    /// Additional hash iterations.
    pub iterations: u16,
    /// Salt.
    pub salt: Vec<u8>,
}

/// A host-information record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HINFO {
    /// CPU description.
    pub cpu: Vec<u8>,
    /// Operating-system description.
    pub os: Vec<u8>,
}

/// One SVCB/HTTPS service parameter key.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[non_exhaustive]
pub enum SvcParamKey {
    /// Keys that a client must understand (`mandatory`).
    Mandatory,
    /// ALPN identifiers (`alpn`).
    Alpn,
    /// Suppresses the default ALPN set (`no-default-alpn`).
    NoDefaultAlpn,
    /// Alternative port (`port`).
    Port,
    /// IPv4 address hints (`ipv4hint`).
    Ipv4Hint,
    /// Encrypted Client Hello config list (`ech`).
    EchConfigList,
    /// IPv6 address hints (`ipv6hint`).
    Ipv6Hint,
    /// Unrecognized parameter key.
    Unknown(u16),
}

impl SvcParamKey {
    /// Returns the numeric wire value.
    pub fn to_u16(self) -> u16 {
        match self {
            SvcParamKey::Mandatory => 0,
            SvcParamKey::Alpn => 1,
            SvcParamKey::NoDefaultAlpn => 2,
            SvcParamKey::Port => 3,
            SvcParamKey::Ipv4Hint => 4,
            SvcParamKey::EchConfigList => 5,
            SvcParamKey::Ipv6Hint => 6,
            SvcParamKey::Unknown(value) => value,
        }
    }

    /// Builds a key from its numeric wire value.
    pub fn from_u16(value: u16) -> Self {
        match value {
            0 => SvcParamKey::Mandatory,
            1 => SvcParamKey::Alpn,
            2 => SvcParamKey::NoDefaultAlpn,
            3 => SvcParamKey::Port,
            4 => SvcParamKey::Ipv4Hint,
            5 => SvcParamKey::EchConfigList,
            6 => SvcParamKey::Ipv6Hint,
            other => SvcParamKey::Unknown(other),
        }
    }
}

/// A `mandatory` SVCB parameter value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Mandatory(pub Vec<SvcParamKey>);

/// An `alpn` SVCB parameter value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Alpn(pub Vec<String>);

/// An `ipv4hint` SVCB parameter value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IpHint(pub Vec<A>);

/// An `ipv6hint` SVCB parameter value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ipv6Hint(pub Vec<AAAA>);

/// One SVCB parameter value.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SvcParamValue {
    /// Keys that a client must understand.
    Mandatory(Mandatory),
    /// ALPN identifiers.
    Alpn(Alpn),
    /// The default ALPN set is unavailable.
    NoDefaultAlpn,
    /// Alternative port.
    Port(u16),
    /// IPv4 address hints.
    Ipv4Hint(IpHint),
    /// Encrypted Client Hello config list.
    EchConfigList(Vec<u8>),
    /// IPv6 address hints.
    Ipv6Hint(Ipv6Hint),
    /// Unrecognized parameter value.
    Unknown(Vec<u8>),
}

/// An SVCB record (also used for HTTPS records).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SVCB {
    /// Priority. Zero selects AliasMode.
    pub svc_priority: u16,
    /// Target name.
    pub target_name: Name,
    /// Service parameters, in wire order.
    pub svc_params: Vec<(SvcParamKey, SvcParamValue)>,
}

impl SVCB {
    /// Creates an SVCB record.
    pub fn new(svc_priority: u16, target_name: Name, svc_params: Vec<(SvcParamKey, SvcParamValue)>) -> Self {
        SVCB {
            svc_priority,
            target_name,
            svc_params,
        }
    }
}

/// An HTTPS record is an SVCB record with type 65.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HTTPS(pub SVCB);

/// Record data that is not interpreted by this crate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnknownRData {
    /// The record type.
    pub record_type: RecordType,
    /// The raw RDATA.
    pub data: Vec<u8>,
}

/// One record's data.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum RData {
    /// IPv4 address.
    A(A),
    /// IPv6 address.
    AAAA(AAAA),
    /// Name server.
    NS(NS),
    /// Canonical name.
    CNAME(CNAME),
    /// Start of authority.
    SOA(SOA),
    /// Pointer.
    PTR(PTR),
    /// Mail exchange.
    MX(MX),
    /// Text.
    TXT(TXT),
    /// Service locator.
    SRV(SRV),
    /// Naming authority pointer.
    NAPTR(NAPTR),
    /// Certification authority authorization.
    CAA(CAA),
    /// TLSA certificate association.
    TLSA(TLSA),
    /// SSH fingerprint.
    SSHFP(SSHFP),
    /// Delegation signer.
    DS(DS),
    /// DNS key.
    DNSKEY(DNSKEY),
    /// DNSSEC signature.
    RRSIG(RRSIG),
    /// NSEC.
    NSEC(NSEC),
    /// NSEC3.
    NSEC3(NSEC3),
    /// NSEC3 parameters.
    NSEC3PARAM(NSEC3PARAM),
    /// Service binding.
    SVCB(SVCB),
    /// HTTPS service binding.
    HTTPS(SVCB),
    /// Host information.
    HINFO(HINFO),
    /// Delegation name.
    DNAME(DNAME),
    /// Uninterpreted RDATA.
    Unknown(UnknownRData),
}

impl RData {
    /// Returns the record type implied by the data.
    pub fn record_type(&self) -> RecordType {
        match self {
            RData::A(_) => RecordType::A,
            RData::AAAA(_) => RecordType::AAAA,
            RData::NS(_) => RecordType::NS,
            RData::CNAME(_) => RecordType::CNAME,
            RData::SOA(_) => RecordType::SOA,
            RData::PTR(_) => RecordType::PTR,
            RData::MX(_) => RecordType::MX,
            RData::TXT(_) => RecordType::TXT,
            RData::SRV(_) => RecordType::SRV,
            RData::NAPTR(_) => RecordType::NAPTR,
            RData::CAA(_) => RecordType::CAA,
            RData::TLSA(_) => RecordType::TLSA,
            RData::SSHFP(_) => RecordType::SSHFP,
            RData::DS(_) => RecordType::DS,
            RData::DNSKEY(_) => RecordType::DNSKEY,
            RData::RRSIG(_) => RecordType::RRSIG,
            RData::NSEC(_) => RecordType::NSEC,
            RData::NSEC3(_) => RecordType::NSEC3,
            RData::NSEC3PARAM(_) => RecordType::NSEC3PARAM,
            RData::SVCB(_) => RecordType::SVCB,
            RData::HTTPS(_) => RecordType::HTTPS,
            RData::HINFO(_) => RecordType::HINFO,
            RData::DNAME(_) => RecordType::DNAME,
            RData::Unknown(unknown) => unknown.record_type,
        }
    }

    pub(crate) fn decode(
        decoder: &mut Decoder<'_>,
        record_type: RecordType,
        length: usize,
    ) -> Result<Self, DecodeError> {
        let end = decoder.begin_rdata(length)?;
        let data = match record_type {
            RecordType::A => {
                let octets = decoder.read_array::<4>()?;
                RData::A(A(Ipv4Addr::from(octets)))
            }
            RecordType::AAAA => {
                let octets = decoder.read_array::<16>()?;
                RData::AAAA(AAAA(Ipv6Addr::from(octets)))
            }
            RecordType::NS => RData::NS(NS(decoder.read_name(true)?)),
            RecordType::CNAME => RData::CNAME(CNAME(decoder.read_name(true)?)),
            RecordType::PTR => RData::PTR(PTR(decoder.read_name(true)?)),
            RecordType::DNAME => RData::DNAME(DNAME(decoder.read_name(false)?)),
            RecordType::SOA => RData::SOA(SOA {
                mname: decoder.read_name(true)?,
                rname: decoder.read_name(true)?,
                serial: decoder.read_u32()?,
                refresh: decoder.read_u32()?,
                retry: decoder.read_u32()?,
                expire: decoder.read_u32()?,
                minimum: decoder.read_u32()?,
            }),
            RecordType::MX => RData::MX(MX {
                preference: decoder.read_u16()?,
                exchange: decoder.read_name(true)?,
            }),
            RecordType::TXT => {
                let mut strings = Vec::new();
                while decoder.position() < end {
                    let string = decoder.read_char_string()?;
                    strings.push(string.to_vec());
                }
                RData::TXT(TXT(strings))
            }
            RecordType::SRV => RData::SRV(SRV {
                priority: decoder.read_u16()?,
                weight: decoder.read_u16()?,
                port: decoder.read_u16()?,
                target: decoder.read_name(false)?,
            }),
            RecordType::NAPTR => RData::NAPTR(NAPTR {
                order: decoder.read_u16()?,
                preference: decoder.read_u16()?,
                flags: decoder.read_char_string()?.to_vec(),
                services: decoder.read_char_string()?.to_vec(),
                regexp: decoder.read_char_string()?.to_vec(),
                replacement: decoder.read_name(false)?,
            }),
            RecordType::CAA => {
                let flags = decoder.read_u8()?;
                let tag = decoder.read_char_string()?.to_vec();
                let value = decoder.read_rest()?.to_vec();
                RData::CAA(CAA {
                    flags,
                    tag,
                    value,
                })
            }
            RecordType::TLSA => RData::TLSA(TLSA {
                usage: decoder.read_u8()?,
                selector: decoder.read_u8()?,
                matching: decoder.read_u8()?,
                data: decoder.read_rest()?.to_vec(),
            }),
            RecordType::SSHFP => RData::SSHFP(SSHFP {
                algorithm: decoder.read_u8()?,
                fingerprint_type: decoder.read_u8()?,
                fingerprint: decoder.read_rest()?.to_vec(),
            }),
            RecordType::DS | RecordType::CDS => RData::DS(DS {
                key_tag: decoder.read_u16()?,
                algorithm: decoder.read_u8()?,
                digest_type: decoder.read_u8()?,
                digest: decoder.read_rest()?.to_vec(),
            }),
            RecordType::DNSKEY | RecordType::CDNSKEY => RData::DNSKEY(DNSKEY {
                flags: decoder.read_u16()?,
                protocol: decoder.read_u8()?,
                algorithm: decoder.read_u8()?,
                public_key: decoder.read_rest()?.to_vec(),
            }),
            RecordType::RRSIG => RData::RRSIG(RRSIG {
                type_covered: RecordType::from_u16(decoder.read_u16()?),
                algorithm: decoder.read_u8()?,
                labels: decoder.read_u8()?,
                original_ttl: decoder.read_u32()?,
                expiration: decoder.read_u32()?,
                inception: decoder.read_u32()?,
                key_tag: decoder.read_u16()?,
                signer_name: decoder.read_name(false)?,
                signature: decoder.read_rest()?.to_vec(),
            }),
            RecordType::NSEC => RData::NSEC(NSEC {
                next_domain_name: decoder.read_name(false)?,
                type_bit_maps: decoder.read_rest()?.to_vec(),
            }),
            RecordType::NSEC3 => {
                let hash_algorithm = decoder.read_u8()?;
                let flags = decoder.read_u8()?;
                let iterations = decoder.read_u16()?;
                let salt = decoder.read_vec_u8()?;
                let next = decoder.read_vec_u8()?;
                let type_bit_maps = decoder.read_rest()?.to_vec();
                RData::NSEC3(NSEC3 {
                    hash_algorithm,
                    flags,
                    iterations,
                    salt,
                    next_hashed_owner_name: next,
                    type_bit_maps,
                })
            }
            RecordType::NSEC3PARAM => {
                let hash_algorithm = decoder.read_u8()?;
                let flags = decoder.read_u8()?;
                let iterations = decoder.read_u16()?;
                let salt = decoder.read_vec_u8()?;
                RData::NSEC3PARAM(NSEC3PARAM {
                    hash_algorithm,
                    flags,
                    iterations,
                    salt,
                })
            }
            RecordType::SVCB | RecordType::HTTPS => {
                let svcb = decode_svcb(decoder, end)?;
                if record_type == RecordType::SVCB {
                    RData::SVCB(svcb)
                } else {
                    RData::HTTPS(svcb)
                }
            }
            RecordType::HINFO => RData::HINFO(HINFO {
                cpu: decoder.read_char_string()?.to_vec(),
                os: decoder.read_char_string()?.to_vec(),
            }),
            other => RData::Unknown(UnknownRData {
                record_type: other,
                data: decoder.read_rest()?.to_vec(),
            }),
        };
        decoder.end_rdata(end)?;
        Ok(data)
    }

    pub(crate) fn estimated_heap_bytes(&self) -> usize {
        fn vec_bytes<T>(values: &[T]) -> usize {
            std::mem::size_of_val(values)
        }
        match self {
            RData::A(_) | RData::AAAA(_) => 0,
            RData::NS(name) => name.0.heap_bytes(),
            RData::CNAME(name) => name.0.heap_bytes(),
            RData::PTR(name) => name.0.heap_bytes(),
            RData::DNAME(name) => name.0.heap_bytes(),
            RData::SOA(soa) => soa.mname.heap_bytes() + soa.rname.heap_bytes(),
            RData::MX(mx) => mx.exchange.heap_bytes(),
            RData::TXT(txt) => {
                txt.0.capacity() * std::mem::size_of::<Vec<u8>>() + txt.0.iter().map(Vec::capacity).sum::<usize>()
            }
            RData::SRV(srv) => srv.target.heap_bytes(),
            RData::NAPTR(naptr) => {
                naptr.replacement.heap_bytes()
                    + naptr.flags.capacity()
                    + naptr.services.capacity()
                    + naptr.regexp.capacity()
            }
            RData::CAA(caa) => caa.tag.capacity() + caa.value.capacity(),
            RData::TLSA(tlsa) => tlsa.data.capacity(),
            RData::SSHFP(sshfp) => sshfp.fingerprint.capacity(),
            RData::DS(ds) => ds.digest.capacity(),
            RData::DNSKEY(key) => key.public_key.capacity(),
            RData::RRSIG(sig) => sig.signer_name.heap_bytes() + sig.signature.capacity(),
            RData::NSEC(nsec) => nsec.next_domain_name.heap_bytes() + nsec.type_bit_maps.capacity(),
            RData::NSEC3(nsec3) => {
                nsec3.salt.capacity() + nsec3.next_hashed_owner_name.capacity() + nsec3.type_bit_maps.capacity()
            }
            RData::NSEC3PARAM(param) => param.salt.capacity(),
            RData::SVCB(svcb) | RData::HTTPS(svcb) => {
                svcb.target_name.heap_bytes()
                    + vec_bytes(&svcb.svc_params)
                    + svcb
                        .svc_params
                        .iter()
                        .map(|(_, value)| match value {
                            SvcParamValue::Mandatory(mandatory) => vec_bytes(&mandatory.0),
                            SvcParamValue::Alpn(alpn) => {
                                vec_bytes(&alpn.0) + alpn.0.iter().map(|protocol| protocol.capacity()).sum::<usize>()
                            }
                            SvcParamValue::NoDefaultAlpn | SvcParamValue::Port(_) => 0,
                            SvcParamValue::Ipv4Hint(hints) => vec_bytes(&hints.0),
                            SvcParamValue::Ipv6Hint(hints) => vec_bytes(&hints.0),
                            SvcParamValue::EchConfigList(data) | SvcParamValue::Unknown(data) => data.capacity(),
                        })
                        .sum::<usize>()
            }
            RData::HINFO(hinfo) => hinfo.cpu.capacity() + hinfo.os.capacity(),
            RData::Unknown(unknown) => unknown.data.capacity(),
        }
    }

    pub(crate) fn encode(&self, output: &mut Vec<u8>) -> Result<(), EncodeError> {
        match self {
            RData::A(address) => output.extend_from_slice(&address.0.octets()),
            RData::AAAA(address) => output.extend_from_slice(&address.0.octets()),
            RData::NS(name) => name.0.write_wire(output)?,
            RData::CNAME(name) => name.0.write_wire(output)?,
            RData::PTR(name) => name.0.write_wire(output)?,
            RData::DNAME(name) => name.0.write_wire(output)?,
            RData::SOA(soa) => {
                soa.mname.write_wire(output)?;
                soa.rname.write_wire(output)?;
                for value in [soa.serial, soa.refresh, soa.retry, soa.expire, soa.minimum] {
                    output.extend_from_slice(&value.to_be_bytes());
                }
            }
            RData::MX(mx) => {
                output.extend_from_slice(&mx.preference.to_be_bytes());
                mx.exchange.write_wire(output)?;
            }
            RData::TXT(txt) => {
                for string in &txt.0 {
                    if string.len() > MAX_LABEL_SIZE {
                        return Err(EncodeError::InvalidRdata);
                    }
                    output.push(string.len() as u8);
                    output.extend_from_slice(string);
                }
            }
            RData::SRV(srv) => {
                output.extend_from_slice(&srv.priority.to_be_bytes());
                output.extend_from_slice(&srv.weight.to_be_bytes());
                output.extend_from_slice(&srv.port.to_be_bytes());
                srv.target.write_wire(output)?;
            }
            RData::NAPTR(naptr) => {
                output.extend_from_slice(&naptr.order.to_be_bytes());
                output.extend_from_slice(&naptr.preference.to_be_bytes());
                for value in [&naptr.flags, &naptr.services, &naptr.regexp] {
                    write_char_string(output, value)?;
                }
                naptr.replacement.write_wire(output)?;
            }
            RData::CAA(caa) => {
                output.push(caa.flags);
                write_char_string(output, &caa.tag)?;
                output.extend_from_slice(&caa.value);
            }
            RData::TLSA(tlsa) => {
                output.push(tlsa.usage);
                output.push(tlsa.selector);
                output.push(tlsa.matching);
                output.extend_from_slice(&tlsa.data);
            }
            RData::SSHFP(sshfp) => {
                output.push(sshfp.algorithm);
                output.push(sshfp.fingerprint_type);
                output.extend_from_slice(&sshfp.fingerprint);
            }
            RData::DS(ds) => {
                output.extend_from_slice(&ds.key_tag.to_be_bytes());
                output.push(ds.algorithm);
                output.push(ds.digest_type);
                output.extend_from_slice(&ds.digest);
            }
            RData::DNSKEY(key) => {
                output.extend_from_slice(&key.flags.to_be_bytes());
                output.push(key.protocol);
                output.push(key.algorithm);
                output.extend_from_slice(&key.public_key);
            }
            RData::RRSIG(sig) => {
                output.extend_from_slice(&sig.type_covered.to_u16().to_be_bytes());
                output.push(sig.algorithm);
                output.push(sig.labels);
                output.extend_from_slice(&sig.original_ttl.to_be_bytes());
                output.extend_from_slice(&sig.expiration.to_be_bytes());
                output.extend_from_slice(&sig.inception.to_be_bytes());
                output.extend_from_slice(&sig.key_tag.to_be_bytes());
                sig.signer_name.write_wire(output)?;
                output.extend_from_slice(&sig.signature);
            }
            RData::NSEC(nsec) => {
                nsec.next_domain_name.write_wire(output)?;
                output.extend_from_slice(&nsec.type_bit_maps);
            }
            RData::NSEC3(nsec3) => {
                output.push(nsec3.hash_algorithm);
                output.push(nsec3.flags);
                output.extend_from_slice(&nsec3.iterations.to_be_bytes());
                write_length_prefixed(output, &nsec3.salt)?;
                write_length_prefixed(output, &nsec3.next_hashed_owner_name)?;
                output.extend_from_slice(&nsec3.type_bit_maps);
            }
            RData::NSEC3PARAM(param) => {
                output.push(param.hash_algorithm);
                output.push(param.flags);
                output.extend_from_slice(&param.iterations.to_be_bytes());
                write_length_prefixed(output, &param.salt)?;
            }
            RData::SVCB(svcb) => encode_svcb(output, svcb)?,
            RData::HTTPS(svcb) => encode_svcb(output, svcb)?,
            RData::HINFO(hinfo) => {
                write_char_string(output, &hinfo.cpu)?;
                write_char_string(output, &hinfo.os)?;
            }
            RData::Unknown(unknown) => output.extend_from_slice(&unknown.data),
        }
        Ok(())
    }
}

fn decode_svcb(decoder: &mut Decoder<'_>, end: usize) -> Result<SVCB, DecodeError> {
    let svc_priority = decoder.read_u16()?;
    let target_name = decoder.read_name(false)?;
    let mut svc_params = Vec::new();
    let mut previous = None;
    while decoder.position() < end {
        let key = SvcParamKey::from_u16(decoder.read_u16()?);
        let length = decoder.read_u16()? as usize;
        if let Some(previous) = previous
            && key.to_u16() <= previous
        {
            return Err(DecodeError::InvalidRdata("service parameters are not strictly increasing"));
        }
        previous = Some(key.to_u16());
        if svc_params.len() >= 32 {
            return Err(DecodeError::InvalidRdata("too many service parameters"));
        }
        let value = decode_svc_param(decoder, key, length)?;
        svc_params.push((key, value));
    }
    validate_svc_params(&svc_params)?;
    Ok(SVCB {
        svc_priority,
        target_name,
        svc_params,
    })
}

fn decode_svc_param(decoder: &mut Decoder<'_>, key: SvcParamKey, length: usize) -> Result<SvcParamValue, DecodeError> {
    let end = decoder.begin_rdata(length)?;
    let value = match key {
        SvcParamKey::Mandatory => {
            let mut keys = Vec::new();
            while decoder.position() < end {
                keys.push(SvcParamKey::from_u16(decoder.read_u16()?));
            }
            SvcParamValue::Mandatory(Mandatory(keys))
        }
        SvcParamKey::Alpn => {
            let mut protocols = Vec::new();
            while decoder.position() < end {
                let protocol = decoder.read_char_string()?;
                if protocol.is_empty() || protocol.len() > 255 {
                    return Err(DecodeError::InvalidRdata("invalid ALPN identifier"));
                }
                let protocol = std::str::from_utf8(protocol)
                    .map_err(|_| DecodeError::InvalidRdata("ALPN identifier is not UTF-8"))?;
                if protocol.bytes().any(|byte| byte.is_ascii_control()) {
                    return Err(DecodeError::InvalidRdata("ALPN identifier contains a control character"));
                }
                if protocols.len() >= 16 {
                    return Err(DecodeError::InvalidRdata("too many ALPN identifiers"));
                }
                protocols.push(protocol.to_owned());
            }
            if protocols.is_empty() {
                return Err(DecodeError::InvalidRdata("empty ALPN list"));
            }
            SvcParamValue::Alpn(Alpn(protocols))
        }
        SvcParamKey::NoDefaultAlpn => {
            if length != 0 {
                return Err(DecodeError::InvalidRdata("no-default-alpn must be empty"));
            }
            SvcParamValue::NoDefaultAlpn
        }
        SvcParamKey::Port => {
            if length != 2 {
                return Err(DecodeError::InvalidRdata("port must be two bytes"));
            }
            SvcParamValue::Port(decoder.read_u16()?)
        }
        SvcParamKey::Ipv4Hint => {
            if length == 0 || !length.is_multiple_of(4) || length > 64 {
                return Err(DecodeError::InvalidRdata("invalid ipv4hint length"));
            }
            let mut hints = Vec::new();
            while decoder.position() < end {
                hints.push(A(decoder.read_ipv4()?));
            }
            SvcParamValue::Ipv4Hint(IpHint(hints))
        }
        SvcParamKey::Ipv6Hint => {
            if length == 0 || !length.is_multiple_of(16) || length > 256 {
                return Err(DecodeError::InvalidRdata("invalid ipv6hint length"));
            }
            let mut hints = Vec::new();
            while decoder.position() < end {
                hints.push(AAAA(decoder.read_ipv6()?));
            }
            SvcParamValue::Ipv6Hint(Ipv6Hint(hints))
        }
        SvcParamKey::EchConfigList => SvcParamValue::EchConfigList(decoder.read_rest()?.to_vec()),
        SvcParamKey::Unknown(_) => SvcParamValue::Unknown(decoder.read_rest()?.to_vec()),
    };
    decoder.end_rdata(end)?;
    Ok(value)
}

fn validate_svc_params(params: &[(SvcParamKey, SvcParamValue)]) -> Result<(), DecodeError> {
    if params.len() > 32 {
        return Err(DecodeError::InvalidRdata("too many service parameters"));
    }
    let mut previous = None;
    for (key, value) in params {
        if let Some(previous) = previous
            && key.to_u16() <= previous
        {
            return Err(DecodeError::InvalidRdata("service parameters are not strictly increasing"));
        }
        previous = Some(key.to_u16());

        if !matches!(
            (key, value),
            (SvcParamKey::Mandatory, SvcParamValue::Mandatory(_))
                | (SvcParamKey::Alpn, SvcParamValue::Alpn(_))
                | (SvcParamKey::NoDefaultAlpn, SvcParamValue::NoDefaultAlpn)
                | (SvcParamKey::Port, SvcParamValue::Port(_))
                | (SvcParamKey::Ipv4Hint, SvcParamValue::Ipv4Hint(_))
                | (SvcParamKey::EchConfigList, SvcParamValue::EchConfigList(_))
                | (SvcParamKey::Ipv6Hint, SvcParamValue::Ipv6Hint(_))
                | (SvcParamKey::Unknown(_), SvcParamValue::Unknown(_))
        ) {
            return Err(DecodeError::InvalidRdata("service parameter key does not match its value"));
        }

        match value {
            SvcParamValue::Mandatory(mandatory) => {
                if mandatory.0.is_empty() {
                    return Err(DecodeError::InvalidRdata("empty mandatory list"));
                }
                let mut previous = None;
                for key in &mandatory.0 {
                    if *key == SvcParamKey::Mandatory {
                        return Err(DecodeError::InvalidRdata("mandatory list contains mandatory"));
                    }
                    if let Some(previous) = previous
                        && key.to_u16() <= previous
                    {
                        return Err(DecodeError::InvalidRdata("mandatory list is not strictly increasing"));
                    }
                    previous = Some(key.to_u16());
                    if !params.iter().any(|(candidate, _)| candidate == key) {
                        return Err(DecodeError::InvalidRdata("mandatory key is missing"));
                    }
                }
            }
            SvcParamValue::Alpn(alpn) => {
                if alpn.0.is_empty() || alpn.0.len() > 16 {
                    return Err(DecodeError::InvalidRdata("invalid ALPN list length"));
                }
                for protocol in &alpn.0 {
                    if protocol.is_empty() || protocol.len() > 255 {
                        return Err(DecodeError::InvalidRdata("invalid ALPN identifier length"));
                    }
                    if protocol.bytes().any(|byte| byte.is_ascii_control()) {
                        return Err(DecodeError::InvalidRdata("ALPN identifier contains a control character"));
                    }
                }
            }
            SvcParamValue::Ipv4Hint(hints) => {
                if hints.0.is_empty() || hints.0.len() > 16 {
                    return Err(DecodeError::InvalidRdata("invalid ipv4hint length"));
                }
            }
            SvcParamValue::Ipv6Hint(hints) => {
                if hints.0.is_empty() || hints.0.len() > 16 {
                    return Err(DecodeError::InvalidRdata("invalid ipv6hint length"));
                }
            }
            SvcParamValue::NoDefaultAlpn
            | SvcParamValue::Port(_)
            | SvcParamValue::EchConfigList(_)
            | SvcParamValue::Unknown(_) => {}
        }
    }
    if params.iter().any(|(key, _)| *key == SvcParamKey::NoDefaultAlpn)
        && !params.iter().any(|(key, _)| *key == SvcParamKey::Alpn)
    {
        return Err(DecodeError::InvalidRdata("no-default-alpn requires alpn"));
    }
    Ok(())
}

fn encode_svcb(output: &mut Vec<u8>, svcb: &SVCB) -> Result<(), EncodeError> {
    validate_svc_params(&svcb.svc_params).map_err(|_| EncodeError::InvalidRdata)?;
    output.extend_from_slice(&svcb.svc_priority.to_be_bytes());
    svcb.target_name.write_wire(output)?;
    let mut params: SmallVec<&(SvcParamKey, SvcParamValue), 8> = svcb.svc_params.iter().collect();
    params.sort_unstable_by_key(|(key, _)| key.to_u16());
    let mut previous = None;
    for (key, value) in params {
        if let Some(previous) = previous
            && key.to_u16() == previous
        {
            return Err(EncodeError::InvalidRdata);
        }
        previous = Some(key.to_u16());
        output.extend_from_slice(&key.to_u16().to_be_bytes());
        let length_at = output.len();
        output.extend_from_slice(&[0, 0]);
        let start = output.len();
        match value {
            SvcParamValue::Mandatory(mandatory) => {
                for key in &mandatory.0 {
                    output.extend_from_slice(&key.to_u16().to_be_bytes());
                }
            }
            SvcParamValue::Alpn(alpn) => {
                for protocol in &alpn.0 {
                    write_char_string(output, protocol.as_bytes())?;
                }
            }
            SvcParamValue::NoDefaultAlpn => {}
            SvcParamValue::Port(port) => output.extend_from_slice(&port.to_be_bytes()),
            SvcParamValue::Ipv4Hint(hints) => {
                for hint in &hints.0 {
                    output.extend_from_slice(&hint.0.octets());
                }
            }
            SvcParamValue::Ipv6Hint(hints) => {
                for hint in &hints.0 {
                    output.extend_from_slice(&hint.0.octets());
                }
            }
            SvcParamValue::EchConfigList(data) => output.extend_from_slice(data),
            SvcParamValue::Unknown(data) => output.extend_from_slice(data),
        }
        let length = output.len() - start;
        let length = u16::try_from(length).map_err(|_| EncodeError::InvalidRdata)?;
        output[length_at..length_at + 2].copy_from_slice(&length.to_be_bytes());
    }
    Ok(())
}

fn write_char_string(output: &mut Vec<u8>, value: &[u8]) -> Result<(), EncodeError> {
    if value.len() > MAX_LABEL_SIZE {
        return Err(EncodeError::InvalidRdata);
    }
    output.push(value.len() as u8);
    output.extend_from_slice(value);
    Ok(())
}

fn write_length_prefixed(output: &mut Vec<u8>, value: &[u8]) -> Result<(), EncodeError> {
    let length = u8::try_from(value.len()).map_err(|_| EncodeError::InvalidRdata)?;
    output.push(length);
    output.extend_from_slice(value);
    Ok(())
}
