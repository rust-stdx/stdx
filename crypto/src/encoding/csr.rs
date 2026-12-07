//! X.509 certificate signing request (CSR) encoding.
//!
//! Only the P-384 ECDSA case used by the ACME client is implemented. The
//! generated request has an empty subject, carries the requested DNS names and
//! IP addresses in a `subjectAltName` extension, and is signed with ECDSA
//! using SHA-384.
//!
//! The encoding is deterministic for a given key and message because
//! [`p384::SecretKey::sign`](crate::p384::SecretKey::sign) uses RFC 6979
//! nonces.
//!
//! # Errors
//!
//! [`encode_p384_csr_der`] returns [`CsrError`] when no DNS names are supplied
//! or when a name is empty, longer than 255 bytes, or contains non-ASCII
//! bytes. The function never panics on user-provided names.

use alloc::vec::Vec;
use core::net::IpAddr;

use super::{
    ecdsa::encode_signature_der,
    pkcs8::{OID_EC_PUBLIC_KEY, OID_SECP384R1},
};
use crate::p384;

const OID_ECDSA_WITH_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
const OID_EXTENSION_REQUEST: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x0e];
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];

const TAG_SEQUENCE: u8 = 0x30;
const TAG_SET: u8 = 0x31;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_OID: u8 = 0x06;
const TAG_INTEGER: u8 = 0x02;
const TAG_CONTEXT_0: u8 = 0xa0;
const TAG_DNS_NAME: u8 = 0x82;
const TAG_IP_ADDRESS: u8 = 0x87;

/// A name to place in the CSR's `subjectAltName` extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubjectAltName<'a> {
    /// A DNS name, which may be a wildcard such as `*.example.com`.
    Dns(&'a str),
    /// An IPv4 or IPv6 address.
    Ip(IpAddr),
}

/// Errors produced while building a CSR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsrError {
    /// At least one DNS name is required.
    NoNames,
    /// A DNS name is empty, too long, or contains non-ASCII bytes.
    InvalidDnsName,
    /// The ECDSA signature operation failed.
    Signing,
}

impl core::fmt::Display for CsrError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoNames => f.write_str("at least one DNS name is required"),
            Self::InvalidDnsName => f.write_str("invalid DNS name in certificate signing request"),
            Self::Signing => f.write_str("failed to sign certificate signing request"),
        }
    }
}

impl core::error::Error for CsrError {}

fn push_length(out: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        out.push(len as u8);
        return;
    }

    let bytes = len.to_be_bytes();
    let first = bytes.iter().position(|byte| *byte != 0).unwrap_or(bytes.len() - 1);
    let significant = &bytes[first..];
    out.push(0x80 | significant.len() as u8);
    out.extend_from_slice(significant);
}

fn push_tlv(tag: u8, contents: &[u8], out: &mut Vec<u8>) {
    out.push(tag);
    push_length(out, contents.len());
    out.extend_from_slice(contents);
}

fn tlv(tag: u8, contents: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(contents.len() + 6);
    push_tlv(tag, contents, &mut out);
    out
}

fn sequence(contents: &[u8]) -> Vec<u8> {
    tlv(TAG_SEQUENCE, contents)
}

fn oid(value: &[u8]) -> Vec<u8> {
    tlv(TAG_OID, value)
}

fn integer_zero() -> Vec<u8> {
    tlv(TAG_INTEGER, &[0x00])
}

fn octet_string(value: &[u8]) -> Vec<u8> {
    tlv(TAG_OCTET_STRING, value)
}

fn bit_string(value: &[u8]) -> Vec<u8> {
    let mut contents = Vec::with_capacity(value.len() + 1);
    contents.push(0x00);
    contents.extend_from_slice(value);
    tlv(TAG_BIT_STRING, &contents)
}

fn validate_dns_name(name: &str) -> Result<(), CsrError> {
    if name.is_empty() || name.len() > 255 || !name.is_ascii() || name.bytes().any(|byte| byte == 0) {
        return Err(CsrError::InvalidDnsName);
    }
    Ok(())
}

fn subject_public_key_info(key: &p384::SecretKey) -> Vec<u8> {
    let mut algorithm = oid(OID_EC_PUBLIC_KEY);
    algorithm.extend_from_slice(&oid(OID_SECP384R1));

    let mut contents = sequence(&algorithm);
    contents.extend_from_slice(&bit_string(&key.public_key().to_bytes()));
    sequence(&contents)
}

fn subject_alt_name_extension(names: &[SubjectAltName<'_>]) -> Vec<u8> {
    let mut general_names = Vec::new();
    for name in names {
        match name {
            SubjectAltName::Dns(name) => general_names.extend_from_slice(&tlv(TAG_DNS_NAME, name.as_bytes())),
            SubjectAltName::Ip(address) => match address {
                IpAddr::V4(address) => general_names.extend_from_slice(&tlv(TAG_IP_ADDRESS, &address.octets())),
                IpAddr::V6(address) => general_names.extend_from_slice(&tlv(TAG_IP_ADDRESS, &address.octets())),
            },
        }
    }

    let extensions = sequence(&general_names);
    let mut extension = oid(OID_SUBJECT_ALT_NAME);
    extension.extend_from_slice(&octet_string(&extensions));
    let extension = sequence(&extension);

    sequence(&extension)
}

fn certification_request_info(key: &p384::SecretKey, names: &[SubjectAltName<'_>]) -> Vec<u8> {
    let mut attributes = Vec::new();
    attributes.extend_from_slice(&oid(OID_EXTENSION_REQUEST));

    let mut values = Vec::new();
    values.extend_from_slice(&subject_alt_name_extension(names));
    attributes.extend_from_slice(&tlv(TAG_SET, &values));

    let mut contents = integer_zero();
    contents.extend_from_slice(&sequence(&[]));
    contents.extend_from_slice(&subject_public_key_info(key));
    contents.extend_from_slice(&tlv(TAG_CONTEXT_0, &sequence(&attributes)));
    sequence(&contents)
}

/// Encodes a P-384 CSR containing DNS names in its subjectAltName extension.
///
/// This is a convenience wrapper around [`encode_p384_csr_with_sans`].
///
/// # Errors
///
/// Returns [`CsrError::NoNames`] when `dns_names` is empty and
/// [`CsrError::InvalidDnsName`] when a name is empty, longer than 255 bytes,
/// non-ASCII, or contains a NUL byte.
pub fn encode_p384_csr_der(key: &p384::SecretKey, dns_names: &[&str]) -> Result<Vec<u8>, CsrError> {
    let names: Vec<SubjectAltName<'_>> = dns_names.iter().map(|name| SubjectAltName::Dns(name)).collect();
    encode_p384_csr_with_sans(key, &names)
}

/// Encodes a P-384 CSR containing the given DNS names and IP addresses in its
/// subjectAltName extension.
///
/// The certificate request has an empty subject and is signed with
/// ECDSA-P384-SHA384. Names are emitted exactly as supplied, so wildcard names
/// such as `*.example.com` are supported.
///
/// # Errors
///
/// Returns [`CsrError::NoNames`] when `names` is empty and
/// [`CsrError::InvalidDnsName`] when a DNS name is empty, longer than 255
/// bytes, non-ASCII, or contains a NUL byte.
pub fn encode_p384_csr_with_sans(key: &p384::SecretKey, names: &[SubjectAltName<'_>]) -> Result<Vec<u8>, CsrError> {
    if names.is_empty() {
        return Err(CsrError::NoNames);
    }
    for name in names {
        if let SubjectAltName::Dns(name) = name {
            validate_dns_name(name)?;
        }
    }

    let info = certification_request_info(key, names);
    let signature = key.sign(&info).map_err(|_| CsrError::Signing)?;
    let (r, s) = signature.split_at(p384::SIGNATURE_SIZE / 2);
    let signature = encode_signature_der(r, s);

    let mut contents = info;
    contents.extend_from_slice(&sequence(&oid(OID_ECDSA_WITH_SHA384)));
    contents.extend_from_slice(&bit_string(&signature));
    Ok(sequence(&contents))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::{Reader, ecdsa::decode_p384_signature_der};

    fn test_key() -> p384::SecretKey {
        let scalar = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11,
            0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x20, 0x21, 0x22, 0x23,
            0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x2f,
        ];
        p384::SecretKey::from_bytes(&scalar).unwrap()
    }

    #[test]
    fn rejects_invalid_names() {
        let key = test_key();
        assert_eq!(encode_p384_csr_der(&key, &[]), Err(CsrError::NoNames));
        assert_eq!(encode_p384_csr_der(&key, &[""]), Err(CsrError::InvalidDnsName));
        assert_eq!(encode_p384_csr_der(&key, &["exämple.com"]), Err(CsrError::InvalidDnsName));
    }

    #[test]
    fn encodes_and_verifies_csr() {
        let key = test_key();
        let names = ["example.com", "*.example.com"];
        let sans = [SubjectAltName::Dns(names[0]), SubjectAltName::Dns(names[1])];
        let der = encode_p384_csr_der(&key, &names).unwrap();
        let info = certification_request_info(&key, &sans);

        let mut outer = Reader::new(&der);
        let mut csr = outer.read_sequence().unwrap();
        outer.finish().unwrap();

        let _encoded_info = csr.read_sequence().unwrap();

        let mut algorithm = csr.read_sequence().unwrap();
        assert_eq!(algorithm.read_oid().unwrap(), OID_ECDSA_WITH_SHA384);
        algorithm.finish().unwrap();

        let signature = csr.read_bit_string().unwrap();
        csr.finish().unwrap();
        let signature = decode_p384_signature_der(signature).unwrap();
        key.public_key().verify(&info, &signature).unwrap();
    }

    #[test]
    fn encodes_dns_names_in_san() {
        let key = test_key();
        let der = encode_p384_csr_der(&key, &["example.com", "*.example.com"]).unwrap();
        let needle = b"\x82\x0bexample.com";
        assert!(der.windows(needle.len()).any(|window| window == needle));
        let wildcard = b"\x82\x0d*.example.com";
        assert!(der.windows(wildcard.len()).any(|window| window == wildcard));
    }
}
