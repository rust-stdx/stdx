//! Known-answer and behavioral tests for the ECDSA composite ML-DSA schemes.
//!
//! The vectors are the `id-MLDSA87-ECDSA-P384-SHA512` and
//! `id-MLDSA87-ECDSA-P521-SHA512` cases and the top-level `m`/`ctx` values from
//! RFC 10073 Appendix E.

use base64::{Alphabet, decode};
use json::Decode;

use super::*;
use crate::{
    Hasher,
    mldsa::mldsa87::{ML_DSA_87_PUBLIC_KEY_SIZE, ML_DSA_87_SIGNATURE_SIZE},
    sha2::Sha512,
};

fn base64_decode(value: &str) -> Vec<u8> {
    decode(value, Alphabet::Standard).expect("test vector is valid base64")
}

fn to_array<const N: usize>(bytes: Vec<u8>) -> [u8; N] {
    bytes
        .try_into()
        .unwrap_or_else(|bytes: Vec<u8>| panic!("expected {N} bytes, got {}", bytes.len()))
}

fn reference_message_representative(label: &[u8], message: &[u8], ctx: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"CompositeAlgorithmSignatures2025");
    out.extend_from_slice(label);
    out.push(ctx.len() as u8);
    out.extend_from_slice(ctx);
    out.extend_from_slice(Sha512::hash(message).as_ref());
    out
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-87 + ECDSA P-384 + SHA-512
////////////////////////////////////////////////////////////////////////////////////////////////////

mod ml_dsa87_ecdsa_p384_sha512 {
    use super::*;
    use crate::{
        encoding::{
            ecdsa_der,
            pkcs8::{
                decode_mldsa87_ecdsa_p384_sha512_pkcs8_der, encode_mldsa87_ecdsa_p384_sha512_pkcs8_der,
                is_mldsa87_ecdsa_p384_sha512_pkcs8_der,
            },
        },
        p384,
    };

    const VECTORS: &str = include_str!("../../testdata/mldsa/composite_mldsa87_ecdsa_p384_sha512.json");

    #[derive(Decode)]
    struct Vectors {
        m: String,
        ctx: String,
        tests: Vec<TestCase>,
    }

    #[derive(Decode)]
    struct TestCase {
        #[json(rename = "tcId")]
        tc_id: String,
        pk: String,
        sk: String,
        #[json(rename = "sk_pkcs8")]
        sk_pkcs8: String,
        s: String,
        #[json(rename = "sWithContext")]
        s_with_context: String,
    }

    struct Kat {
        tc_id: String,
        message: Vec<u8>,
        ctx: Vec<u8>,
        public_key: [u8; MlDsa87EcdsaP384Sha512PublicKey::SIZE],
        private_key: [u8; MlDsa87EcdsaP384Sha512SecretKey::SIZE],
        private_key_pkcs8: Vec<u8>,
        signature: Vec<u8>,
        signature_with_context: Vec<u8>,
    }

    fn load_kat() -> Kat {
        let vectors: Vectors = json::from_str(VECTORS).expect("test vectors are valid JSON");
        assert_eq!(vectors.tests.len(), 1, "the vector file must contain exactly one test case");
        let test = &vectors.tests[0];

        Kat {
            tc_id: test.tc_id.clone(),
            message: base64_decode(&vectors.m),
            ctx: base64_decode(&vectors.ctx),
            public_key: to_array(base64_decode(&test.pk)),
            private_key: to_array(base64_decode(&test.sk)),
            private_key_pkcs8: base64_decode(&test.sk_pkcs8),
            signature: base64_decode(&test.s),
            signature_with_context: base64_decode(&test.s_with_context),
        }
    }

    #[test]
    fn kat_has_expected_identifiers_and_sizes() {
        let kat = load_kat();
        assert_eq!(kat.tc_id, "id-MLDSA87-ECDSA-P384-SHA512");
        assert_eq!(kat.public_key.len(), MlDsa87EcdsaP384Sha512PublicKey::SIZE);
        assert_eq!(kat.private_key.len(), MlDsa87EcdsaP384Sha512SecretKey::SIZE);
        assert_eq!(MlDsa87EcdsaP384Sha512PublicKey::SIZE, 2689);
        assert_eq!(MlDsa87EcdsaP384Sha512SecretKey::SIZE, 96);
        assert_eq!(MlDsa87EcdsaP384Sha512Signature::MAX_SIZE, 4731);
        assert_eq!(MlDsa87EcdsaP384Sha512MessageRepresentative::MAX_SIZE, 385);
        assert_eq!(
            MlDsa87EcdsaP384Sha512MessageRepresentative::LABEL,
            b"COMPSIG-MLDSA87-ECDSA-P384-SHA512"
        );
        assert_eq!(kat.signature.len(), 4730);
        assert_eq!(kat.signature_with_context.len(), 4730);
        assert_eq!(kat.private_key_pkcs8.len(), 115);
    }

    #[test]
    fn kat_key_expansion_matches_public_key() {
        let kat = load_kat();
        let key = MlDsa87EcdsaP384Sha512SecretKey::new(&kat.private_key).unwrap();
        assert_eq!(key.to_bytes(), kat.private_key);
        assert_eq!(key.public_key().to_bytes(), kat.public_key);

        let rebuilt = MlDsa87EcdsaP384Sha512SecretKey::new(&key.to_bytes()).unwrap();
        assert_eq!(rebuilt.public_key().to_bytes(), kat.public_key);
    }

    #[test]
    fn kat_verify_empty_context() {
        let kat = load_kat();
        let public_key = MlDsa87EcdsaP384Sha512PublicKey::from_bytes(&kat.public_key);
        let signature = MlDsa87EcdsaP384Sha512Signature::from_bytes(&kat.signature).unwrap();
        public_key
            .verify(&kat.message, &signature, b"")
            .expect("known-answer signature must verify with an empty context");
        assert!(
            public_key.verify(&kat.message, &signature, &kat.ctx).is_err(),
            "the empty-context signature must not verify under the vector context"
        );
    }

    #[test]
    fn kat_verify_with_context() {
        let kat = load_kat();
        let public_key = MlDsa87EcdsaP384Sha512PublicKey::from_bytes(&kat.public_key);
        let signature = MlDsa87EcdsaP384Sha512Signature::from_bytes(&kat.signature_with_context).unwrap();
        public_key
            .verify(&kat.message, &signature, &kat.ctx)
            .expect("known-answer signature must verify with the vector context");
        assert!(
            public_key.verify(&kat.message, &signature, b"").is_err(),
            "the context-bound signature must not verify with an empty context"
        );
    }

    #[test]
    fn kat_sign_roundtrip() {
        let kat = load_kat();
        let key = MlDsa87EcdsaP384Sha512SecretKey::new(&kat.private_key).unwrap();
        let public_key = key.public_key();

        let signature = key.sign_derand(&kat.message, &kat.ctx, &[0u8; 32]).unwrap();
        public_key.verify(&kat.message, &signature, &kat.ctx).unwrap();

        let empty_ctx_signature = key.sign_derand(&kat.message, b"", &[0u8; 32]).unwrap();
        public_key.verify(&kat.message, &empty_ctx_signature, b"").unwrap();
    }

    #[test]
    fn kat_component_breakdown() {
        let kat = load_kat();
        let m_prime =
            reference_message_representative(MlDsa87EcdsaP384Sha512MessageRepresentative::LABEL, &kat.message, b"");
        assert_eq!(
            MlDsa87EcdsaP384Sha512MessageRepresentative::from_message(&kat.message, b"")
                .unwrap()
                .as_bytes(),
            &m_prime[..]
        );

        let mldsa_public_key: &[u8; ML_DSA_87_PUBLIC_KEY_SIZE] =
            kat.public_key[..ML_DSA_87_PUBLIC_KEY_SIZE].try_into().unwrap();
        let ecdsa_public_key = &kat.public_key[ML_DSA_87_PUBLIC_KEY_SIZE..];
        let mldsa_signature: &[u8; ML_DSA_87_SIGNATURE_SIZE] =
            kat.signature[..ML_DSA_87_SIGNATURE_SIZE].try_into().unwrap();
        let ecdsa_signature = &kat.signature[ML_DSA_87_SIGNATURE_SIZE..];

        MlDsa87PublicKey::from_bytes(mldsa_public_key)
            .verify(&m_prime, mldsa_signature, MlDsa87EcdsaP384Sha512MessageRepresentative::LABEL)
            .expect("ML-DSA component must verify with the label as context");
        assert!(
            MlDsa87PublicKey::from_bytes(mldsa_public_key)
                .verify(&m_prime, mldsa_signature, b"")
                .is_err(),
            "the ML-DSA component must be bound to the composite label"
        );

        let raw = ecdsa_der::decode_p384_signature_der(ecdsa_signature).unwrap();
        p384::PublicKey::from_bytes(ecdsa_public_key)
            .unwrap()
            .verify(&m_prime, &raw)
            .expect("ECDSA component must verify (the vector is high-s, so permissive verification is required)");
    }

    #[test]
    fn kat_pkcs8_roundtrip() {
        let kat = load_kat();
        assert_eq!(kat.private_key_pkcs8.len(), 115);

        let decoded = decode_mldsa87_ecdsa_p384_sha512_pkcs8_der(&kat.private_key_pkcs8).unwrap();
        assert_eq!(decoded.to_bytes(), kat.private_key);

        let encoded = encode_mldsa87_ecdsa_p384_sha512_pkcs8_der(&decoded);
        assert_eq!(&encoded[..], &kat.private_key_pkcs8[..]);
        assert!(is_mldsa87_ecdsa_p384_sha512_pkcs8_der(&encoded));
        assert!(!is_mldsa87_ecdsa_p521_sha512_pkcs8_der_for_test(&encoded));
    }

    fn is_mldsa87_ecdsa_p521_sha512_pkcs8_der_for_test(der: &[u8]) -> bool {
        crate::encoding::pkcs8::is_mldsa87_ecdsa_p521_sha512_pkcs8_der(der)
    }

    #[test]
    fn message_representative_golden_values() {
        let (m_prime, len) = {
            let representative =
                MlDsa87EcdsaP384Sha512MessageRepresentative::from_message(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], b"")
                    .unwrap();
            (representative.as_bytes().to_vec(), representative.as_bytes().len())
        };
        assert_eq!(len, 130);
        assert_eq!(
            hex::encode(&m_prime),
            concat!(
                "436f6d706f73697465416c676f726974686d5369676e61747572657332303235",
                "434f4d505349472d4d4c44534138372d45434453412d503338342d534841353132",
                "00",
                "0f89ee1fcb7b0a4f7809d1267a029719004c5a5e5ec323a7c3523a20974f9a3f2",
                "02f56fadba4cd9e8d654ab9f2e96dc5c795ea176fa20ede8d854c342f903533",
            )
        );
    }

    #[test]
    fn context_bounds() {
        let key = MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&[7u8; 32], &[1u8; 48]).unwrap();
        let public_key = key.public_key();

        for ctx_len in [0usize, 1, 255] {
            let ctx = vec![0x5au8; ctx_len];
            let signature = key.sign_derand(b"message", &ctx, &[0u8; 32]).unwrap();
            public_key.verify(b"message", &signature, &ctx).unwrap();
        }

        let too_long = vec![0u8; MlDsa87EcdsaP384Sha512PublicKey::CONTEXT_MAX_LEN + 1];
        assert_eq!(
            key.sign_derand(b"message", &too_long, &[0u8; 32]).unwrap_err(),
            MlDsa87EcdsaError::ContextTooLong
        );
        assert_eq!(
            MlDsa87EcdsaP384Sha512MessageRepresentative::from_message(b"message", &too_long).unwrap_err(),
            MlDsa87EcdsaError::ContextTooLong
        );
    }

    #[test]
    fn signature_is_bound_to_context() {
        let kat = load_kat();
        let public_key = MlDsa87EcdsaP384Sha512PublicKey::from_bytes(&kat.public_key);
        let mut other_ctx = kat.ctx.clone();
        other_ctx[0] ^= 1;
        let signature = MlDsa87EcdsaP384Sha512Signature::from_bytes(&kat.signature_with_context).unwrap();
        assert_eq!(
            public_key.verify(&kat.message, &signature, &other_ctx),
            Err(MlDsa87EcdsaError::InvalidSignature)
        );
    }

    #[test]
    fn tamper_signature_sampled() {
        let kat = load_kat();
        let public_key = MlDsa87EcdsaP384Sha512PublicKey::from_bytes(&kat.public_key);

        let mut positions = vec![
            0usize,
            1,
            ML_DSA_87_SIGNATURE_SIZE - 1,
            ML_DSA_87_SIGNATURE_SIZE,
            kat.signature.len() - 1,
        ];
        positions.extend((0..kat.signature.len()).step_by(257));
        positions.sort_unstable();
        positions.dedup();

        for position in positions {
            let mut tampered = kat.signature.clone();
            tampered[position] ^= 1;
            match MlDsa87EcdsaP384Sha512Signature::from_bytes(&tampered) {
                Ok(signature) => assert!(
                    public_key.verify(&kat.message, &signature, b"").is_err(),
                    "tampered signature byte {position} must fail"
                ),
                Err(err) => assert_eq!(err, MlDsa87EcdsaError::InvalidSignature),
            }
        }
    }

    #[test]
    fn malformed_public_key_is_rejected() {
        let kat = load_kat();
        for bad in [[0u8; 97], [0xffu8; 97]] {
            let mut public_key_bytes = kat.public_key;
            public_key_bytes[ML_DSA_87_PUBLIC_KEY_SIZE..].copy_from_slice(&bad);
            let public_key = MlDsa87EcdsaP384Sha512PublicKey::from_bytes(&public_key_bytes);
            let signature = MlDsa87EcdsaP384Sha512Signature::from_bytes(&kat.signature).unwrap();
            assert_eq!(
                public_key.verify(&kat.message, &signature, b""),
                Err(MlDsa87EcdsaError::InvalidPublicKey)
            );
        }

        // A compressed point must be rejected even though the curve primitive
        // accepts compressed encodings.
        let mut public_key_bytes = kat.public_key;
        public_key_bytes[ML_DSA_87_PUBLIC_KEY_SIZE] = 0x02;
        let public_key = MlDsa87EcdsaP384Sha512PublicKey::from_bytes(&public_key_bytes);
        let signature = MlDsa87EcdsaP384Sha512Signature::from_bytes(&kat.signature).unwrap();
        assert_eq!(
            public_key.verify(&kat.message, &signature, b""),
            Err(MlDsa87EcdsaError::InvalidPublicKey)
        );
    }

    #[test]
    fn key_encodings_are_checked() {
        let kat = load_kat();

        // The private key must keep the RFC 5915 header, curve OID and trailer.
        let mut private_key = kat.private_key;
        private_key[32] = 0x31;
        assert_eq!(
            MlDsa87EcdsaP384Sha512SecretKey::new(&private_key).err(),
            Some(MlDsa87EcdsaError::InvalidPrivateKey)
        );

        let mut private_key = kat.private_key;
        private_key[32] = 0x30;
        private_key[32 + 1] = 0x3e;
        private_key[32 + 2] = 0x02;
        private_key[32 + 3] = 0x01;
        private_key[32 + 4] = 0x02; // wrong version
        assert_eq!(
            MlDsa87EcdsaP384Sha512SecretKey::new(&private_key).err(),
            Some(MlDsa87EcdsaError::InvalidPrivateKey)
        );

        assert_eq!(
            MlDsa87EcdsaP384Sha512SecretKey::try_from(&kat.private_key[..kat.private_key.len() - 1]).err(),
            Some(MlDsa87EcdsaError::InvalidPrivateKey)
        );
        assert_eq!(
            MlDsa87EcdsaP384Sha512PublicKey::try_from(&kat.public_key[..kat.public_key.len() - 1]).err(),
            Some(MlDsa87EcdsaError::InvalidPublicKey)
        );
        assert_eq!(
            MlDsa87EcdsaP384Sha512Signature::from_bytes(&kat.signature[..ML_DSA_87_SIGNATURE_SIZE - 1]).err(),
            Some(MlDsa87EcdsaError::InvalidSignature)
        );
        assert_eq!(
            MlDsa87EcdsaP384Sha512Signature::from_bytes(&[0u8; 4732]).err(),
            Some(MlDsa87EcdsaError::InvalidSignature)
        );
    }

    #[test]
    fn signature_encoding_is_variable() {
        let key = MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&[3u8; 32], &[1u8; 48]).unwrap();
        let public_key = key.public_key();
        for message in [b"a".as_slice(), b"a longer message".as_slice(), b"".as_slice()] {
            let signature = key.sign_derand(message, b"", &[0u8; 32]).unwrap();
            assert!(signature.len() > ML_DSA_87_SIGNATURE_SIZE);
            assert!(signature.len() <= MlDsa87EcdsaP384Sha512Signature::MAX_SIZE);
            let reparsed = MlDsa87EcdsaP384Sha512Signature::from_bytes(signature.as_bytes()).unwrap();
            assert_eq!(reparsed.as_bytes(), signature.as_bytes());
            public_key.verify(message, &signature, b"").unwrap();
        }
    }

    #[test]
    fn external_component_signing_roundtrip() {
        let key = MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&[4u8; 32], &[1u8; 48]).unwrap();
        let public_key = key.public_key();
        let message = b"external components";
        let representative = MlDsa87EcdsaP384Sha512MessageRepresentative::from_message(message, b"ctx").unwrap();
        let mldsa = key.sign_mldsa_component(&representative, &[0u8; 32]).unwrap();
        let (ecdsa, len) = key.sign_ecdsa_component(&representative).unwrap();
        let signature = MlDsa87EcdsaP384Sha512Signature::from_parts(&mldsa, &ecdsa[..len]).unwrap();
        public_key.verify(message, &signature, b"ctx").unwrap();
    }

    #[test]
    #[cfg(feature = "zeroize")]
    fn secret_key_zeroize_clears_key_material() {
        use zeroize::Zeroize;

        let mut key = MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&[5u8; 32], &[1u8; 48]).unwrap();
        assert_ne!(key.mldsa.seed(), &[0u8; 32]);
        assert_ne!(key.ecdsa.to_bytes(), [0u8; 48]);
        key.zeroize();
        assert_eq!(key.mldsa.seed(), &[0u8; 32]);
        assert_eq!(key.ecdsa.to_bytes(), [0u8; 48]);
    }

    #[test]
    fn signature_parts_roundtrip() {
        let kat = load_kat();
        let signature = MlDsa87EcdsaP384Sha512Signature::from_bytes(&kat.signature).unwrap();
        let (mldsa, ecdsa) = signature.to_parts();
        let rebuilt = MlDsa87EcdsaP384Sha512Signature::from_parts(mldsa, ecdsa).unwrap();
        assert_eq!(rebuilt, signature);
    }

    #[test]
    fn prehashed_paths_agree() {
        let key = MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&[9u8; 32], &[1u8; 48]).unwrap();
        let public_key = key.public_key();
        let message = b"a message that is streamed";
        let mut prehash = [0u8; 64];
        prehash.copy_from_slice(Sha512::hash(message).as_ref());
        let signature = key.sign_prehashed_derand(&prehash, b"ctx", &[0u8; 32]).unwrap();
        public_key.verify_prehashed(&prehash, &signature, b"ctx").unwrap();
        public_key.verify(message, &signature, b"ctx").unwrap();
    }

    #[test]
    #[cfg(feature = "random")]
    fn generate_and_randomized_sign() {
        let key = MlDsa87EcdsaP384Sha512SecretKey::generate().unwrap();
        let public_key = key.public_key();
        let signature = key.sign(b"generated key", b"ctx").unwrap();
        public_key.verify(b"generated key", &signature, b"ctx").unwrap();

        let other_signature = key.sign(b"generated key", b"ctx").unwrap();
        assert_ne!(signature, other_signature, "hedged ML-DSA signatures should differ");
    }

    #[test]
    fn error_display() {
        assert_eq!(
            MlDsa87EcdsaError::ContextTooLong.to_string(),
            "context length exceeds 255 bytes"
        );
        assert_eq!(MlDsa87EcdsaError::InvalidPrivateKey.to_string(), "private key is not valid");
        assert_eq!(MlDsa87EcdsaError::InvalidPublicKey.to_string(), "public key is not valid");
        assert_eq!(MlDsa87EcdsaError::InvalidSignature.to_string(), "signature is not valid");
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-87 + ECDSA P-521 + SHA-512
////////////////////////////////////////////////////////////////////////////////////////////////////

mod ml_dsa87_ecdsa_p521_sha512 {
    use super::*;
    use crate::{
        encoding::{
            ecdsa_der,
            pkcs8::{
                decode_mldsa87_ecdsa_p521_sha512_pkcs8_der, encode_mldsa87_ecdsa_p521_sha512_pkcs8_der,
                is_mldsa87_ecdsa_p521_sha512_pkcs8_der,
            },
        },
        p521,
    };

    const VECTORS: &str = include_str!("../../testdata/mldsa/composite_mldsa87_ecdsa_p521_sha512.json");

    #[derive(Decode)]
    struct Vectors {
        m: String,
        ctx: String,
        tests: Vec<TestCase>,
    }

    #[derive(Decode)]
    struct TestCase {
        #[json(rename = "tcId")]
        tc_id: String,
        pk: String,
        sk: String,
        #[json(rename = "sk_pkcs8")]
        sk_pkcs8: String,
        s: String,
        #[json(rename = "sWithContext")]
        s_with_context: String,
    }

    struct Kat {
        tc_id: String,
        message: Vec<u8>,
        ctx: Vec<u8>,
        public_key: [u8; MlDsa87EcdsaP521Sha512PublicKey::SIZE],
        private_key: [u8; MlDsa87EcdsaP521Sha512SecretKey::SIZE],
        private_key_pkcs8: Vec<u8>,
        signature: Vec<u8>,
        signature_with_context: Vec<u8>,
    }

    fn load_kat() -> Kat {
        let vectors: Vectors = json::from_str(VECTORS).expect("test vectors are valid JSON");
        assert_eq!(vectors.tests.len(), 1, "the vector file must contain exactly one test case");
        let test = &vectors.tests[0];

        Kat {
            tc_id: test.tc_id.clone(),
            message: base64_decode(&vectors.m),
            ctx: base64_decode(&vectors.ctx),
            public_key: to_array(base64_decode(&test.pk)),
            private_key: to_array(base64_decode(&test.sk)),
            private_key_pkcs8: base64_decode(&test.sk_pkcs8),
            signature: base64_decode(&test.s),
            signature_with_context: base64_decode(&test.s_with_context),
        }
    }

    #[test]
    fn kat_has_expected_identifiers_and_sizes() {
        let kat = load_kat();
        assert_eq!(kat.tc_id, "id-MLDSA87-ECDSA-P521-SHA512");
        assert_eq!(kat.public_key.len(), MlDsa87EcdsaP521Sha512PublicKey::SIZE);
        assert_eq!(kat.private_key.len(), MlDsa87EcdsaP521Sha512SecretKey::SIZE);
        assert_eq!(MlDsa87EcdsaP521Sha512PublicKey::SIZE, 2725);
        assert_eq!(MlDsa87EcdsaP521Sha512SecretKey::SIZE, 114);
        assert_eq!(MlDsa87EcdsaP521Sha512Signature::MAX_SIZE, 4766);
        assert_eq!(MlDsa87EcdsaP521Sha512MessageRepresentative::MAX_SIZE, 385);
        assert_eq!(
            MlDsa87EcdsaP521Sha512MessageRepresentative::LABEL,
            b"COMPSIG-MLDSA87-ECDSA-P521-SHA512"
        );
        assert_eq!(kat.signature.len(), 4765);
        assert_eq!(kat.signature_with_context.len(), 4764);
        assert_eq!(kat.private_key_pkcs8.len(), 134);
    }

    #[test]
    fn kat_key_expansion_matches_public_key() {
        let kat = load_kat();
        let key = MlDsa87EcdsaP521Sha512SecretKey::new(&kat.private_key).unwrap();
        assert_eq!(key.to_bytes(), kat.private_key);
        assert_eq!(key.public_key().to_bytes(), kat.public_key);

        let rebuilt = MlDsa87EcdsaP521Sha512SecretKey::new(&key.to_bytes()).unwrap();
        assert_eq!(rebuilt.public_key().to_bytes(), kat.public_key);
    }

    #[test]
    fn kat_verify_empty_context() {
        let kat = load_kat();
        let public_key = MlDsa87EcdsaP521Sha512PublicKey::from_bytes(&kat.public_key);
        let signature = MlDsa87EcdsaP521Sha512Signature::from_bytes(&kat.signature).unwrap();
        public_key
            .verify(&kat.message, &signature, b"")
            .expect("known-answer signature must verify with an empty context");
        assert!(
            public_key.verify(&kat.message, &signature, &kat.ctx).is_err(),
            "the empty-context signature must not verify under the vector context"
        );
    }

    #[test]
    fn kat_verify_with_context() {
        let kat = load_kat();
        let public_key = MlDsa87EcdsaP521Sha512PublicKey::from_bytes(&kat.public_key);
        let signature = MlDsa87EcdsaP521Sha512Signature::from_bytes(&kat.signature_with_context).unwrap();
        public_key
            .verify(&kat.message, &signature, &kat.ctx)
            .expect("known-answer signature must verify with the vector context");
        assert!(
            public_key.verify(&kat.message, &signature, b"").is_err(),
            "the context-bound signature must not verify with an empty context"
        );
    }

    #[test]
    fn kat_sign_roundtrip() {
        let kat = load_kat();
        let key = MlDsa87EcdsaP521Sha512SecretKey::new(&kat.private_key).unwrap();
        let public_key = key.public_key();

        let signature = key.sign_derand(&kat.message, &kat.ctx, &[0u8; 32]).unwrap();
        public_key.verify(&kat.message, &signature, &kat.ctx).unwrap();

        let empty_ctx_signature = key.sign_derand(&kat.message, b"", &[0u8; 32]).unwrap();
        public_key.verify(&kat.message, &empty_ctx_signature, b"").unwrap();
    }

    #[test]
    fn kat_component_breakdown() {
        let kat = load_kat();
        let m_prime =
            reference_message_representative(MlDsa87EcdsaP521Sha512MessageRepresentative::LABEL, &kat.message, b"");
        assert_eq!(
            MlDsa87EcdsaP521Sha512MessageRepresentative::from_message(&kat.message, b"")
                .unwrap()
                .as_bytes(),
            &m_prime[..]
        );

        let mldsa_public_key: &[u8; ML_DSA_87_PUBLIC_KEY_SIZE] =
            kat.public_key[..ML_DSA_87_PUBLIC_KEY_SIZE].try_into().unwrap();
        let ecdsa_public_key = &kat.public_key[ML_DSA_87_PUBLIC_KEY_SIZE..];
        let mldsa_signature: &[u8; ML_DSA_87_SIGNATURE_SIZE] =
            kat.signature[..ML_DSA_87_SIGNATURE_SIZE].try_into().unwrap();
        let ecdsa_signature = &kat.signature[ML_DSA_87_SIGNATURE_SIZE..];

        MlDsa87PublicKey::from_bytes(mldsa_public_key)
            .verify(&m_prime, mldsa_signature, MlDsa87EcdsaP521Sha512MessageRepresentative::LABEL)
            .expect("ML-DSA component must verify with the label as context");
        assert!(
            MlDsa87PublicKey::from_bytes(mldsa_public_key)
                .verify(&m_prime, mldsa_signature, b"")
                .is_err(),
            "the ML-DSA component must be bound to the composite label"
        );

        let raw = ecdsa_der::decode_p521_signature_der(ecdsa_signature).unwrap();
        p521::PublicKey::from_bytes(ecdsa_public_key)
            .unwrap()
            .verify(&m_prime, &raw)
            .expect("ECDSA component must verify (the vector is high-s, so permissive verification is required)");
    }

    #[test]
    fn kat_pkcs8_roundtrip() {
        let kat = load_kat();
        assert_eq!(kat.private_key_pkcs8.len(), 134);

        let decoded = decode_mldsa87_ecdsa_p521_sha512_pkcs8_der(&kat.private_key_pkcs8).unwrap();
        assert_eq!(decoded.to_bytes(), kat.private_key);

        let encoded = encode_mldsa87_ecdsa_p521_sha512_pkcs8_der(&decoded);
        assert_eq!(&encoded[..], &kat.private_key_pkcs8[..]);
        assert!(is_mldsa87_ecdsa_p521_sha512_pkcs8_der(&encoded));
        assert!(!is_mldsa87_ecdsa_p384_sha512_pkcs8_der_for_test(&encoded));
    }

    fn is_mldsa87_ecdsa_p384_sha512_pkcs8_der_for_test(der: &[u8]) -> bool {
        crate::encoding::pkcs8::is_mldsa87_ecdsa_p384_sha512_pkcs8_der(der)
    }

    #[test]
    fn message_representative_golden_values() {
        let representative =
            MlDsa87EcdsaP521Sha512MessageRepresentative::from_message(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9], b"").unwrap();
        assert_eq!(representative.as_bytes().len(), 130);
        assert_eq!(
            hex::encode(representative.as_bytes()),
            concat!(
                "436f6d706f73697465416c676f726974686d5369676e61747572657332303235",
                "434f4d505349472d4d4c44534138372d45434453412d503532312d534841353132",
                "00",
                "0f89ee1fcb7b0a4f7809d1267a029719004c5a5e5ec323a7c3523a20974f9a3f2",
                "02f56fadba4cd9e8d654ab9f2e96dc5c795ea176fa20ede8d854c342f903533",
            )
        );
    }

    #[test]
    fn context_bounds() {
        let key = MlDsa87EcdsaP521Sha512SecretKey::from_seeds(&[7u8; 32], &[1u8; 66]).unwrap();
        let public_key = key.public_key();

        for ctx_len in [0usize, 1, 255] {
            let ctx = vec![0x5au8; ctx_len];
            let signature = key.sign_derand(b"message", &ctx, &[0u8; 32]).unwrap();
            public_key.verify(b"message", &signature, &ctx).unwrap();
        }

        let too_long = vec![0u8; MlDsa87EcdsaP521Sha512PublicKey::CONTEXT_MAX_LEN + 1];
        assert_eq!(
            key.sign_derand(b"message", &too_long, &[0u8; 32]).unwrap_err(),
            MlDsa87EcdsaError::ContextTooLong
        );
        assert_eq!(
            MlDsa87EcdsaP521Sha512MessageRepresentative::from_message(b"message", &too_long).unwrap_err(),
            MlDsa87EcdsaError::ContextTooLong
        );
    }

    #[test]
    fn signature_is_bound_to_context() {
        let kat = load_kat();
        let public_key = MlDsa87EcdsaP521Sha512PublicKey::from_bytes(&kat.public_key);
        let mut other_ctx = kat.ctx.clone();
        other_ctx[0] ^= 1;
        let signature = MlDsa87EcdsaP521Sha512Signature::from_bytes(&kat.signature_with_context).unwrap();
        assert_eq!(
            public_key.verify(&kat.message, &signature, &other_ctx),
            Err(MlDsa87EcdsaError::InvalidSignature)
        );
    }

    #[test]
    fn tamper_signature_sampled() {
        let kat = load_kat();
        let public_key = MlDsa87EcdsaP521Sha512PublicKey::from_bytes(&kat.public_key);

        let mut positions = vec![
            0usize,
            1,
            ML_DSA_87_SIGNATURE_SIZE - 1,
            ML_DSA_87_SIGNATURE_SIZE,
            kat.signature.len() - 1,
        ];
        positions.extend((0..kat.signature.len()).step_by(257));
        positions.sort_unstable();
        positions.dedup();

        for position in positions {
            let mut tampered = kat.signature.clone();
            tampered[position] ^= 1;
            match MlDsa87EcdsaP521Sha512Signature::from_bytes(&tampered) {
                Ok(signature) => assert!(
                    public_key.verify(&kat.message, &signature, b"").is_err(),
                    "tampered signature byte {position} must fail"
                ),
                Err(err) => assert_eq!(err, MlDsa87EcdsaError::InvalidSignature),
            }
        }
    }

    #[test]
    fn malformed_public_key_is_rejected() {
        let kat = load_kat();
        for bad in [[0u8; 133], [0xffu8; 133]] {
            let mut public_key_bytes = kat.public_key;
            public_key_bytes[ML_DSA_87_PUBLIC_KEY_SIZE..].copy_from_slice(&bad);
            let public_key = MlDsa87EcdsaP521Sha512PublicKey::from_bytes(&public_key_bytes);
            let signature = MlDsa87EcdsaP521Sha512Signature::from_bytes(&kat.signature).unwrap();
            assert_eq!(
                public_key.verify(&kat.message, &signature, b""),
                Err(MlDsa87EcdsaError::InvalidPublicKey)
            );
        }

        let mut public_key_bytes = kat.public_key;
        public_key_bytes[ML_DSA_87_PUBLIC_KEY_SIZE] = 0x02;
        let public_key = MlDsa87EcdsaP521Sha512PublicKey::from_bytes(&public_key_bytes);
        let signature = MlDsa87EcdsaP521Sha512Signature::from_bytes(&kat.signature).unwrap();
        assert_eq!(
            public_key.verify(&kat.message, &signature, b""),
            Err(MlDsa87EcdsaError::InvalidPublicKey)
        );
    }

    #[test]
    fn key_encodings_are_checked() {
        let kat = load_kat();

        let mut private_key = kat.private_key;
        private_key[32] = 0x31;
        assert_eq!(
            MlDsa87EcdsaP521Sha512SecretKey::new(&private_key).err(),
            Some(MlDsa87EcdsaError::InvalidPrivateKey)
        );

        let mut private_key = kat.private_key;
        private_key[32 + 4] = 0x02; // wrong version
        assert_eq!(
            MlDsa87EcdsaP521Sha512SecretKey::new(&private_key).err(),
            Some(MlDsa87EcdsaError::InvalidPrivateKey)
        );

        assert_eq!(
            MlDsa87EcdsaP521Sha512SecretKey::try_from(&kat.private_key[..kat.private_key.len() - 1]).err(),
            Some(MlDsa87EcdsaError::InvalidPrivateKey)
        );
        assert_eq!(
            MlDsa87EcdsaP521Sha512PublicKey::try_from(&kat.public_key[..kat.public_key.len() - 1]).err(),
            Some(MlDsa87EcdsaError::InvalidPublicKey)
        );
        assert_eq!(
            MlDsa87EcdsaP521Sha512Signature::from_bytes(&kat.signature[..ML_DSA_87_SIGNATURE_SIZE - 1]).err(),
            Some(MlDsa87EcdsaError::InvalidSignature)
        );
        assert_eq!(
            MlDsa87EcdsaP521Sha512Signature::from_bytes(&[0u8; 4767]).err(),
            Some(MlDsa87EcdsaError::InvalidSignature)
        );
    }

    #[test]
    fn signature_encoding_is_variable() {
        let key = MlDsa87EcdsaP521Sha512SecretKey::from_seeds(&[3u8; 32], &[1u8; 66]).unwrap();
        let public_key = key.public_key();
        for message in [b"a".as_slice(), b"a longer message".as_slice(), b"".as_slice()] {
            let signature = key.sign_derand(message, b"", &[0u8; 32]).unwrap();
            assert!(signature.len() > ML_DSA_87_SIGNATURE_SIZE);
            assert!(signature.len() <= MlDsa87EcdsaP521Sha512Signature::MAX_SIZE);
            let reparsed = MlDsa87EcdsaP521Sha512Signature::from_bytes(signature.as_bytes()).unwrap();
            assert_eq!(reparsed.as_bytes(), signature.as_bytes());
            public_key.verify(message, &signature, b"").unwrap();
        }
    }

    #[test]
    fn external_component_signing_roundtrip() {
        let key = MlDsa87EcdsaP521Sha512SecretKey::from_seeds(&[4u8; 32], &[1u8; 66]).unwrap();
        let public_key = key.public_key();
        let message = b"external components";
        let representative = MlDsa87EcdsaP521Sha512MessageRepresentative::from_message(message, b"ctx").unwrap();
        let mldsa = key.sign_mldsa_component(&representative, &[0u8; 32]).unwrap();
        let (ecdsa, len) = key.sign_ecdsa_component(&representative).unwrap();
        let signature = MlDsa87EcdsaP521Sha512Signature::from_parts(&mldsa, &ecdsa[..len]).unwrap();
        public_key.verify(message, &signature, b"ctx").unwrap();
    }

    #[test]
    #[cfg(feature = "zeroize")]
    fn secret_key_zeroize_clears_key_material() {
        use zeroize::Zeroize;

        let mut key = MlDsa87EcdsaP521Sha512SecretKey::from_seeds(&[5u8; 32], &[1u8; 66]).unwrap();
        assert_ne!(key.mldsa.seed(), &[0u8; 32]);
        assert_ne!(key.ecdsa.to_bytes(), [0u8; 66]);
        key.zeroize();
        assert_eq!(key.mldsa.seed(), &[0u8; 32]);
        assert_eq!(key.ecdsa.to_bytes(), [0u8; 66]);
    }

    #[test]
    fn signature_parts_roundtrip() {
        let kat = load_kat();
        let signature = MlDsa87EcdsaP521Sha512Signature::from_bytes(&kat.signature).unwrap();
        let (mldsa, ecdsa) = signature.to_parts();
        let rebuilt = MlDsa87EcdsaP521Sha512Signature::from_parts(mldsa, ecdsa).unwrap();
        assert_eq!(rebuilt, signature);
    }

    #[test]
    fn prehashed_paths_agree() {
        let key = MlDsa87EcdsaP521Sha512SecretKey::from_seeds(&[9u8; 32], &[1u8; 66]).unwrap();
        let public_key = key.public_key();
        let message = b"a message that is streamed";
        let mut prehash = [0u8; 64];
        prehash.copy_from_slice(Sha512::hash(message).as_ref());
        let signature = key.sign_prehashed_derand(&prehash, b"ctx", &[0u8; 32]).unwrap();
        public_key.verify_prehashed(&prehash, &signature, b"ctx").unwrap();
        public_key.verify(message, &signature, b"ctx").unwrap();
    }

    #[test]
    #[cfg(feature = "random")]
    fn generate_and_randomized_sign() {
        let key = MlDsa87EcdsaP521Sha512SecretKey::generate().unwrap();
        let public_key = key.public_key();
        let signature = key.sign(b"generated key", b"ctx").unwrap();
        public_key.verify(b"generated key", &signature, b"ctx").unwrap();

        let other_signature = key.sign(b"generated key", b"ctx").unwrap();
        assert_ne!(signature, other_signature, "hedged ML-DSA signatures should differ");
    }

    #[test]
    fn error_display() {
        assert_eq!(
            MlDsa87EcdsaError::ContextTooLong.to_string(),
            "context length exceeds 255 bytes"
        );
        assert_eq!(MlDsa87EcdsaError::InvalidPrivateKey.to_string(), "private key is not valid");
        assert_eq!(MlDsa87EcdsaError::InvalidPublicKey.to_string(), "public key is not valid");
        assert_eq!(MlDsa87EcdsaError::InvalidSignature.to_string(), "signature is not valid");
    }
}
