//! Minimal `no_std` DER encoding and decoding for ECDSA signatures and
//! RFC 5915 `ECPrivateKey` values.
//!
//! TLS and X.509 carry ECDSA signatures as the ASN.1 `ECDSA-Sig-Value`
//! structure:
//!
//! ```text
//! ECDSA-Sig-Value ::= SEQUENCE {
//!     r  INTEGER,
//!     s  INTEGER
//! }
//! ```
//!
//! RFC 5915 carries EC private keys as:
//!
//! ```text
//! ECPrivateKey ::= SEQUENCE {
//!     version        INTEGER { ecPrivkeyVer1(1) },
//!     privateKey     OCTET STRING,
//!     parameters [0] ECParameters {{ NamedCurve }} OPTIONAL,
//!     publicKey  [1] BIT STRING OPTIONAL
//! }
//! ```
//!
//! The curve implementations in this crate operate on fixed-width `r || s`
//! signatures and raw private scalars. These helpers convert between those
//! forms and DER without requiring `alloc`.
//!
//! The decoders are strict DER: they reject non-minimal lengths and integers,
//! negative integers, trailing data, and unsupported tags.

use super::der::{DerError, Reader};

const TAG_SEQUENCE: u8 = 0x30;
const TAG_INTEGER: u8 = 0x02;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_OID: u8 = 0x06;
const TAG_CONTEXT_0: u8 = 0xa0;
const TAG_CONTEXT_1: u8 = 0xa1;

/// Errors returned while converting ECDSA signatures or EC private keys to or
/// from DER.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EcdsaError {
    /// The DER input was malformed.
    Der(DerError),
    /// The output buffer was too small for the encoded value.
    BufferTooSmall,
    /// The output length was zero or not an even multiple of two.
    InvalidOutputLength,
    /// An `INTEGER` encoded a negative value.
    Negative,
    /// An `INTEGER` did not fit in the fixed-width output.
    IntegerTooLarge,
    /// An EC private key used a curve or scalar length that this helper does
    /// not expect.
    InvalidKey,
}

impl core::fmt::Display for EcdsaError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            EcdsaError::Der(err) => write!(f, "{err}"),
            EcdsaError::BufferTooSmall => write!(f, "DER output buffer is too small"),
            EcdsaError::InvalidOutputLength => write!(f, "output length must be a non-zero multiple of two"),
            EcdsaError::Negative => write!(f, "ECDSA integer is negative"),
            EcdsaError::IntegerTooLarge => write!(f, "ECDSA integer does not fit in the output"),
            EcdsaError::InvalidKey => write!(f, "invalid EC private key encoding"),
        }
    }
}

impl From<DerError> for EcdsaError {
    fn from(err: DerError) -> Self {
        EcdsaError::Der(err)
    }
}

impl core::error::Error for EcdsaError {}

/// Number of bytes needed to encode `len` in DER long form.
const fn length_len(len: usize) -> usize {
    if len < 0x80 {
        1
    } else if len <= 0xff {
        2
    } else if len <= 0xffff {
        3
    } else if len <= 0xff_ffff {
        4
    } else {
        5
    }
}

fn write_length(out: &mut [u8], pos: &mut usize, len: usize) -> Result<(), EcdsaError> {
    if len < 0x80 {
        *out.get_mut(*pos).ok_or(EcdsaError::BufferTooSmall)? = len as u8;
        *pos += 1;
        return Ok(());
    }

    let bytes = len.to_be_bytes();
    let first = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len() - 1);
    let significant = &bytes[first..];
    if significant.len() > 4 {
        return Err(EcdsaError::BufferTooSmall);
    }
    *out.get_mut(*pos).ok_or(EcdsaError::BufferTooSmall)? = 0x80 | significant.len() as u8;
    *pos += 1;
    for byte in significant {
        *out.get_mut(*pos).ok_or(EcdsaError::BufferTooSmall)? = *byte;
        *pos += 1;
    }
    Ok(())
}

fn trim_integer(value: &[u8]) -> (&[u8], bool) {
    let mut start = 0;
    while start + 1 < value.len() && value[start] == 0 {
        start += 1;
    }
    let value = if value.is_empty() { &[0u8] } else { &value[start..] };
    let pad = value[0] & 0x80 != 0;
    (value, pad)
}

fn integer_encoded_len(value: &[u8]) -> usize {
    let (value, pad) = trim_integer(value);
    1 + length_len(value.len() + pad as usize) + value.len() + pad as usize
}

fn write_integer(out: &mut [u8], pos: &mut usize, value: &[u8]) -> Result<(), EcdsaError> {
    let (value, pad) = trim_integer(value);
    *out.get_mut(*pos).ok_or(EcdsaError::BufferTooSmall)? = TAG_INTEGER;
    *pos += 1;
    write_length(out, pos, value.len() + pad as usize)?;
    if pad {
        *out.get_mut(*pos).ok_or(EcdsaError::BufferTooSmall)? = 0x00;
        *pos += 1;
    }
    for byte in value {
        *out.get_mut(*pos).ok_or(EcdsaError::BufferTooSmall)? = *byte;
        *pos += 1;
    }
    Ok(())
}

/// Encodes the ECDSA values `r` and `s` (each big-endian, optionally with
/// leading zero bytes) as an `ECDSA-Sig-Value` DER structure in `out`.
///
/// Returns the number of bytes written, or [`EcdsaError::BufferTooSmall`] when
/// `out` cannot hold the encoding.
pub fn encode_signature_der_into(r: &[u8], s: &[u8], out: &mut [u8]) -> Result<usize, EcdsaError> {
    let body_len = integer_encoded_len(r) + integer_encoded_len(s);
    let total = 1 + length_len(body_len) + body_len;
    if out.len() < total {
        return Err(EcdsaError::BufferTooSmall);
    }

    let mut pos = 0;
    out[pos] = TAG_SEQUENCE;
    pos += 1;
    write_length(out, &mut pos, body_len)?;
    write_integer(out, &mut pos, r)?;
    write_integer(out, &mut pos, s)?;
    debug_assert_eq!(pos, total);
    Ok(pos)
}

fn write_fixed(value: &[u8], out: &mut [u8]) -> Result<(), EcdsaError> {
    // DER integers are signed: a leading 0x00 is padding added to keep a
    // positive value's high bit clear. Strip it before checking the sign.
    let (negative, value) = match value {
        [0x00, rest @ ..] => (false, rest),
        [first, ..] => (first & 0x80 != 0, value),
        [] => (false, value),
    };
    if negative {
        return Err(EcdsaError::Negative);
    }
    if value.is_empty() {
        // Encodes zero; leave the output as all zeros.
        return Ok(());
    }
    if value.len() > out.len() {
        return Err(EcdsaError::IntegerTooLarge);
    }
    let start = out.len() - value.len();
    out[start..].copy_from_slice(value);
    Ok(())
}

/// Decodes an `ECDSA-Sig-Value` DER structure into `raw_out`.
///
/// `raw_out` receives `r || s`, each zero-padded to half of its length. It
/// must be non-empty and even.
///
/// Returns [`EcdsaError`] when the DER is malformed, when an integer is
/// negative or too large for its half of the output, or when the lengths are
/// inconsistent.
pub fn decode_signature_der(der: &[u8], raw_out: &mut [u8]) -> Result<(), EcdsaError> {
    if raw_out.is_empty() || !raw_out.len().is_multiple_of(2) {
        return Err(EcdsaError::InvalidOutputLength);
    }

    let mut outer = Reader::new(der);
    let mut seq = outer.read_sequence()?;
    outer.finish()?;

    let r = seq.read_integer()?;
    let s = seq.read_integer()?;
    seq.finish()?;

    let (r_out, s_out) = raw_out.split_at_mut(raw_out.len() / 2);
    r_out.fill(0);
    s_out.fill(0);
    write_fixed(r, r_out)?;
    write_fixed(s, s_out)?;
    Ok(())
}

/// Decodes an `ECDSA-Sig-Value` DER structure into a fixed-width P-256
/// `r || s` signature.
pub fn decode_p256_signature_der(der: &[u8]) -> Result<[u8; 64], EcdsaError> {
    let mut raw = [0u8; 64];
    decode_signature_der(der, &mut raw)?;
    Ok(raw)
}

/// Decodes an `ECDSA-Sig-Value` DER structure into a fixed-width P-384
/// `r || s` signature.
pub fn decode_p384_signature_der(der: &[u8]) -> Result<[u8; 96], EcdsaError> {
    let mut raw = [0u8; 96];
    decode_signature_der(der, &mut raw)?;
    Ok(raw)
}

/// Decodes an `ECDSA-Sig-Value` DER structure into a fixed-width P-521
/// `r || s` signature.
pub fn decode_p521_signature_der(der: &[u8]) -> Result<[u8; 132], EcdsaError> {
    let mut raw = [0u8; 132];
    decode_signature_der(der, &mut raw)?;
    Ok(raw)
}

/// Encodes an RFC 5915 `ECPrivateKey` with `version = 1`, a named curve in the
/// `[0] parameters` field and no `[1] publicKey` field.
///
/// `curve_oid` is the DER content of the `NamedCurve` OID (without the tag and
/// length). Returns the number of bytes written.
pub fn encode_ec_private_key_der(scalar: &[u8], curve_oid: &[u8], out: &mut [u8]) -> Result<usize, EcdsaError> {
    let octet_len = 1 + length_len(scalar.len()) + scalar.len();
    let oid_tlv_len = 1 + length_len(curve_oid.len()) + curve_oid.len();
    let params_len = 1 + length_len(oid_tlv_len) + oid_tlv_len;
    let body_len = 3 + octet_len + params_len;
    let total = 1 + length_len(body_len) + body_len;
    if out.len() < total {
        return Err(EcdsaError::BufferTooSmall);
    }

    let mut pos = 0;
    out[pos] = TAG_SEQUENCE;
    pos += 1;
    write_length(out, &mut pos, body_len)?;

    // version INTEGER { ecPrivkeyVer1(1) }
    out[pos..pos + 3].copy_from_slice(&[TAG_INTEGER, 0x01, 0x01]);
    pos += 3;

    // privateKey OCTET STRING
    out[pos] = TAG_OCTET_STRING;
    pos += 1;
    write_length(out, &mut pos, scalar.len())?;
    out[pos..pos + scalar.len()].copy_from_slice(scalar);
    pos += scalar.len();

    // parameters [0] EXPLICIT NamedCurve OID
    out[pos] = TAG_CONTEXT_0;
    pos += 1;
    write_length(out, &mut pos, oid_tlv_len)?;
    out[pos] = TAG_OID;
    pos += 1;
    write_length(out, &mut pos, curve_oid.len())?;
    out[pos..pos + curve_oid.len()].copy_from_slice(curve_oid);
    pos += curve_oid.len();

    debug_assert_eq!(pos, total);
    Ok(pos)
}

/// Decodes an RFC 5915 `ECPrivateKey` into its private scalar.
///
/// The `[0] parameters` named curve must be present and equal to
/// `expected_curve_oid`; the `[1] publicKey` field is rejected. `scalar_out`
/// must have exactly the length of the encoded scalar.
///
/// Returns [`EcdsaError`] when the structure is malformed, uses a different
/// curve, includes a public key, or has a scalar of an unexpected length.
pub fn decode_ec_private_key_der(
    der: &[u8],
    expected_curve_oid: &[u8],
    scalar_out: &mut [u8],
) -> Result<(), EcdsaError> {
    let mut outer = Reader::new(der);
    let mut seq = outer.read_sequence()?;
    outer.finish()?;

    let version = seq.read_integer()?;
    if version != [0x01] {
        return Err(EcdsaError::InvalidKey);
    }

    let scalar = seq.read_octet_string()?;
    if scalar.len() != scalar_out.len() {
        return Err(EcdsaError::InvalidKey);
    }

    let mut curve_seen = false;
    while !seq.is_empty() {
        match seq.peek_tag()? {
            TAG_CONTEXT_0 => {
                if curve_seen {
                    return Err(EcdsaError::InvalidKey);
                }
                let mut params = seq.read_explicit(TAG_CONTEXT_0)?;
                let oid = params.read_oid()?;
                params.finish()?;
                if oid != expected_curve_oid {
                    return Err(EcdsaError::InvalidKey);
                }
                curve_seen = true;
            }
            TAG_CONTEXT_1 => return Err(EcdsaError::InvalidKey),
            _ => return Err(EcdsaError::Der(DerError::UnexpectedTag)),
        }
    }

    if !curve_seen {
        return Err(EcdsaError::InvalidKey);
    }

    scalar_out.copy_from_slice(scalar);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_small_values() {
        let mut out = [0u8; 16];
        let len = encode_signature_der_into(&[0x01], &[0x01], &mut out).unwrap();
        assert_eq!(&out[..len], [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01]);
    }

    #[test]
    fn encodes_with_sign_padding() {
        let mut out = [0u8; 16];
        let len = encode_signature_der_into(&[0x80], &[0x7f], &mut out).unwrap();
        assert_eq!(&out[..len], [0x30, 0x07, 0x02, 0x02, 0x00, 0x80, 0x02, 0x01, 0x7f]);
    }

    #[test]
    fn trims_leading_zeros() {
        let mut out = [0u8; 16];
        let len = encode_signature_der_into(&[0x00, 0x00, 0x01], &[0x00, 0x02], &mut out).unwrap();
        assert_eq!(&out[..len], [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x02]);
    }

    #[test]
    fn encodes_zero() {
        let mut out = [0u8; 16];
        let len = encode_signature_der_into(&[0x00], &[0x00], &mut out).unwrap();
        assert_eq!(&out[..len], [0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x00]);
    }

    #[test]
    fn encodes_empty_integers_as_zero() {
        let mut out = [0u8; 16];
        let len = encode_signature_der_into(&[], &[], &mut out).unwrap();
        assert_eq!(&out[..len], [0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x00]);

        let len = encode_signature_der_into(&[], &[0x01], &mut out).unwrap();
        assert_eq!(&out[..len], [0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01]);
    }

    #[test]
    fn round_trip_p256() {
        let mut raw = [0u8; 64];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = i as u8;
        }
        raw[0] = 0xff;
        raw[32] = 0xf0;

        let mut der = [0u8; 80];
        let len = encode_signature_der_into(&raw[..32], &raw[32..], &mut der).unwrap();
        let decoded = decode_p256_signature_der(&der[..len]).unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn round_trip_p384() {
        let mut raw = [0u8; 96];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i * 7) as u8;
        }
        raw[0] = 0x80;
        raw[48] = 0xff;

        let mut der = [0u8; 112];
        let len = encode_signature_der_into(&raw[..48], &raw[48..], &mut der).unwrap();
        let decoded = decode_p384_signature_der(&der[..len]).unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn round_trip_p521() {
        let mut raw = [0u8; 132];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = (i * 11) as u8;
        }
        raw[0] = 0x80;
        raw[66] = 0xff;

        let mut der = [0u8; 144];
        let len = encode_signature_der_into(&raw[..66], &raw[66..], &mut der).unwrap();
        let decoded = decode_p521_signature_der(&der[..len]).unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn encode_rejects_small_buffer() {
        let mut out = [0u8; 4];
        assert_eq!(
            encode_signature_der_into(&[0x01], &[0x01], &mut out),
            Err(EcdsaError::BufferTooSmall)
        );
    }

    #[test]
    fn decode_rejects_trailing_data() {
        let mut out = [0u8; 8];
        let len = encode_signature_der_into(&[0x01], &[0x01], &mut out).unwrap();
        let mut der = [0u8; 9];
        der[..len].copy_from_slice(&out[..len]);
        der[len] = 0xff;
        assert!(matches!(
            decode_signature_der(&der[..len + 1], &mut [0u8; 64]),
            Err(EcdsaError::Der(DerError::TrailingData))
        ));
    }

    #[test]
    fn decode_rejects_negative_integer() {
        let der = [0x30, 0x06, 0x02, 0x01, 0x80, 0x02, 0x01, 0x01];
        assert_eq!(decode_signature_der(&der, &mut [0u8; 64]), Err(EcdsaError::Negative));
    }

    #[test]
    fn decodes_positively_padded_integer() {
        let der = [0x30, 0x07, 0x02, 0x02, 0x00, 0x80, 0x02, 0x01, 0x01];
        let mut raw = [0u8; 64];
        decode_signature_der(&der, &mut raw).unwrap();
        assert_eq!(raw[31], 0x80);
        assert_eq!(raw[63], 0x01);
    }

    #[test]
    fn decode_rejects_oversized_integer() {
        let value = [0x01u8; 33];
        let mut out = [0u8; 80];
        let len = encode_signature_der_into(&value, &[0x01], &mut out).unwrap();
        assert_eq!(
            decode_signature_der(&out[..len], &mut [0u8; 64]),
            Err(EcdsaError::IntegerTooLarge)
        );
    }

    #[test]
    fn decode_rejects_bad_output_length() {
        let der = [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01];
        assert_eq!(decode_signature_der(&der, &mut [0u8; 63]), Err(EcdsaError::InvalidOutputLength));
    }

    const SECP384R1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
    const SECP521R1: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x23];

    #[test]
    fn ec_private_key_round_trip_p384() {
        let scalar = [0x11u8; 48];
        let mut der = [0u8; 64];
        let len = encode_ec_private_key_der(&scalar, SECP384R1, &mut der).unwrap();
        assert_eq!(len, 64);
        let mut decoded = [0u8; 48];
        decode_ec_private_key_der(&der[..len], SECP384R1, &mut decoded).unwrap();
        assert_eq!(decoded, scalar);
    }

    #[test]
    fn ec_private_key_round_trip_p521() {
        let scalar = [0x22u8; 66];
        let mut der = [0u8; 82];
        let len = encode_ec_private_key_der(&scalar, SECP521R1, &mut der).unwrap();
        assert_eq!(len, 82);
        let mut decoded = [0u8; 66];
        decode_ec_private_key_der(&der[..len], SECP521R1, &mut decoded).unwrap();
        assert_eq!(decoded, scalar);
    }

    #[test]
    fn ec_private_key_rejects_wrong_curve() {
        let scalar = [0x11u8; 48];
        let mut der = [0u8; 64];
        let len = encode_ec_private_key_der(&scalar, SECP384R1, &mut der).unwrap();
        let mut decoded = [0u8; 48];
        assert_eq!(
            decode_ec_private_key_der(&der[..len], SECP521R1, &mut decoded),
            Err(EcdsaError::InvalidKey)
        );
    }

    #[test]
    fn ec_private_key_rejects_public_key_field() {
        // A valid P-384 key followed by a [1] EXPLICIT public key field.
        let scalar = [0x11u8; 48];
        let mut der = [0u8; 64];
        let len = encode_ec_private_key_der(&scalar, SECP384R1, &mut der).unwrap();
        let mut extended = [0u8; 96];
        extended[0] = 0x30;
        extended[1] = der[1] + 6;
        extended[2..len].copy_from_slice(&der[2..len]);
        extended[len..len + 6].copy_from_slice(&[0xa1, 0x04, 0x03, 0x02, 0x00, 0x00]);
        let mut decoded = [0u8; 48];
        assert_eq!(
            decode_ec_private_key_der(&extended[..len + 6], SECP384R1, &mut decoded),
            Err(EcdsaError::InvalidKey)
        );
    }

    #[test]
    fn ec_private_key_rejects_wrong_scalar_length() {
        let scalar = [0x11u8; 48];
        let mut der = [0u8; 64];
        let len = encode_ec_private_key_der(&scalar, SECP384R1, &mut der).unwrap();
        let mut decoded = [0u8; 66];
        assert_eq!(
            decode_ec_private_key_der(&der[..len], SECP384R1, &mut decoded),
            Err(EcdsaError::InvalidKey)
        );
    }
}
