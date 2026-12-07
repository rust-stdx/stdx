//! DER encoding and decoding of ECDSA signatures.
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
//! The curve implementations in this crate operate on the fixed-width
//! `r || s` form instead (`[u8; 64]` for P-256, `[u8; 96]` for P-384, and
//! `[u8; 132]` for P-521). These helpers convert between the two.
//!
//! The allocation-free primitives live in [`super::ecdsa_der`]; this module
//! keeps the historical `Vec`-returning convenience API and re-exports the
//! fixed-width decoders.

use alloc::vec::Vec;

use super::ecdsa_der::encode_signature_der_into;
pub use super::ecdsa_der::{
    EcdsaError, decode_ec_private_key_der, decode_p256_signature_der, decode_p384_signature_der,
    decode_p521_signature_der, decode_signature_der, encode_ec_private_key_der,
};

/// Encodes the ECDSA values `r` and `s` (each big-endian, optionally with
/// leading zero bytes) as an `ECDSA-Sig-Value` DER structure.
pub fn encode_signature_der(r: &[u8], s: &[u8]) -> Vec<u8> {
    // Each INTEGER adds at most a tag, a length, a sign-pad byte and the value
    // bytes; the SEQUENCE adds a tag and a length. Sixteen spare bytes are
    // enough for every length encoding this helper can produce.
    let mut out = alloc::vec![0u8; r.len() + s.len() + 16];
    let len = encode_signature_der_into(r, s, &mut out).expect("the intermediate buffer is large enough");
    out.truncate(len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_small_values() {
        let der = encode_signature_der(&[0x01], &[0x01]);
        assert_eq!(der, [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01]);
    }

    #[test]
    fn encodes_with_sign_padding() {
        let r = [0x80];
        let s = [0x7f];
        let der = encode_signature_der(&r, &s);
        assert_eq!(der, [0x30, 0x07, 0x02, 0x02, 0x00, 0x80, 0x02, 0x01, 0x7f]);
    }

    #[test]
    fn trims_leading_zeros() {
        let r = [0x00, 0x00, 0x01];
        let s = [0x00, 0x02];
        let der = encode_signature_der(&r, &s);
        assert_eq!(der, [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x02]);
    }

    #[test]
    fn encodes_zero() {
        let der = encode_signature_der(&[0x00], &[0x00]);
        assert_eq!(der, [0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x00]);
    }

    #[test]
    fn encodes_empty_integers_as_zero() {
        let der = encode_signature_der(&[], &[]);
        assert_eq!(der, [0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x00]);

        let der = encode_signature_der(&[], &[0x01]);
        assert_eq!(der, [0x30, 0x06, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01]);
    }

    #[test]
    fn round_trip_p256() {
        let mut raw = [0u8; 64];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = i as u8;
        }
        // Give r and s a high bit so DER adds padding.
        raw[0] = 0xff;
        raw[32] = 0xf0;

        let der = encode_signature_der(&raw[..32], &raw[32..]);
        let decoded = decode_p256_signature_der(&der).unwrap();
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

        let der = encode_signature_der(&raw[..48], &raw[48..]);
        let decoded = decode_p384_signature_der(&der).unwrap();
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

        let der = encode_signature_der(&raw[..66], &raw[66..]);
        let decoded = decode_p521_signature_der(&der).unwrap();
        assert_eq!(decoded, raw);
    }

    #[test]
    fn decode_rejects_trailing_data() {
        let mut der = encode_signature_der(&[0x01], &[0x01]);
        der.push(0xff);
        assert!(matches!(
            decode_signature_der(&der, &mut [0u8; 64]),
            Err(EcdsaError::Der(super::super::der::DerError::TrailingData))
        ));
    }

    #[test]
    fn decode_rejects_negative_integer() {
        // INTEGER with the high bit set and no sign padding byte.
        let der = [0x30, 0x06, 0x02, 0x01, 0x80, 0x02, 0x01, 0x01];
        assert_eq!(decode_signature_der(&der, &mut [0u8; 64]), Err(EcdsaError::Negative));
    }

    #[test]
    fn decodes_positively_padded_integer() {
        // r = 0x80 padded as 00 80, s = 1.
        let der = [0x30, 0x07, 0x02, 0x02, 0x00, 0x80, 0x02, 0x01, 0x01];
        let mut raw = [0u8; 64];
        decode_signature_der(&der, &mut raw).unwrap();
        assert_eq!(raw[31], 0x80);
        assert_eq!(raw[63], 0x01);
    }

    #[test]
    fn decode_rejects_oversized_integer() {
        let value = [0x01u8; 33];
        let der = encode_signature_der(&value, &[0x01]);
        assert_eq!(decode_signature_der(&der, &mut [0u8; 64]), Err(EcdsaError::IntegerTooLarge));
    }

    #[test]
    fn decode_rejects_bad_output_length() {
        let der = encode_signature_der(&[0x01], &[0x01]);
        assert_eq!(decode_signature_der(&der, &mut [0u8; 63]), Err(EcdsaError::InvalidOutputLength));
    }
}
