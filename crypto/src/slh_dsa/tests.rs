use super::*;

#[derive(cbor::Decode)]
struct VectorFile {
    format: u8,
    #[allow(dead_code)]
    source: String,
    #[allow(dead_code)]
    commit: String,
    keygen: Vec<KeyGenRecord>,
    siggen: Vec<SigGenRecord>,
    sigver: Vec<SigVerRecord>,
}

#[derive(cbor::Decode)]
#[cbor(array)]
struct KeyGenRecord {
    tc_id: u64,
    parameter_set: String,
    #[cbor(bytes)]
    sk_seed: Vec<u8>,
    #[cbor(bytes)]
    sk_prf: Vec<u8>,
    #[cbor(bytes)]
    pk_seed: Vec<u8>,
    #[cbor(bytes)]
    sk: Vec<u8>,
    #[cbor(bytes)]
    pk: Vec<u8>,
}

#[derive(cbor::Decode)]
#[cbor(array)]
struct SigGenRecord {
    tc_id: u64,
    parameter_set: String,
    deterministic: bool,
    interface: u8,
    #[cbor(bytes)]
    message: Vec<u8>,
    #[cbor(bytes)]
    context: Vec<u8>,
    #[cbor(bytes)]
    opt_rand: Vec<u8>,
    #[cbor(bytes)]
    sk: Vec<u8>,
    #[cbor(bytes)]
    pk: Vec<u8>,
    #[cbor(bytes)]
    signature: Vec<u8>,
}

#[derive(cbor::Decode)]
#[cbor(array)]
struct SigVerRecord {
    tc_id: u64,
    parameter_set: String,
    interface: u8,
    #[cbor(bytes)]
    message: Vec<u8>,
    #[cbor(bytes)]
    context: Vec<u8>,
    #[cbor(bytes)]
    pk: Vec<u8>,
    #[cbor(bytes)]
    signature: Vec<u8>,
    expected: bool,
    reason: String,
}

fn vectors() -> VectorFile {
    let file: VectorFile = cbor::from_slice(include_bytes!("../../testdata/slh_dsa/acvp_pure_v1.cbor")).unwrap();
    assert_eq!(file.format, 1);
    return file;
}

macro_rules! keygen_case {
    ($rec:expr, $ty:ty, $n:expr, $seed_size:expr) => {{
        let mut seed = [0u8; $seed_size];
        seed[..$n].copy_from_slice(&$rec.sk_seed);
        seed[$n..2 * $n].copy_from_slice(&$rec.sk_prf);
        seed[2 * $n..].copy_from_slice(&$rec.pk_seed);
        let key = <$ty>::new(&seed);
        let sk = key.to_bytes();
        let pk = key.public_key().to_bytes();
        assert_eq!(sk.as_slice(), $rec.sk, "keygen sk tcId={}", $rec.tc_id);
        assert_eq!(pk.as_slice(), $rec.pk, "keygen pk tcId={}", $rec.tc_id);
    }};
}

macro_rules! siggen_case {
    ($rec:expr, $ty:ty, $n:expr, $sk_size:expr, $sig_size:expr, $m:expr, $hp:expr, $d:expr, $a:expr, $k:expr, $hash:ty) => {{
        let mut sk = [0u8; $sk_size];
        sk.copy_from_slice(&$rec.sk);
        let key = <$ty>::from_bytes(&sk);
        let pk = key.public_key().to_bytes();
        assert_eq!(pk.as_slice(), $rec.pk, "siggen pk tcId={}", $rec.tc_id);
        let expected: [u8; $sig_size] = $rec.signature.as_slice().try_into().expect("signature length");

        if $rec.interface == 0 {
            let signature = if $rec.deterministic {
                key.sign_deterministic(&$rec.message, &$rec.context).unwrap()
            } else {
                let opt_rand: [u8; $n] = $rec.opt_rand.as_slice().try_into().unwrap();
                let mut signature = [0u8; $sig_size];
                key.sign_with_rand_into(&mut signature, &$rec.message, &$rec.context, &opt_rand)
                    .unwrap();
                signature
            };
            assert_eq!(
                signature, expected,
                "external siggen tcId={} deterministic={}",
                $rec.tc_id, $rec.deterministic
            );
            assert!(
                key.public_key()
                    .verify(&$rec.message, &signature, &$rec.context)
                    .is_ok()
            );
        } else {
            let opt_rand: [u8; $n] = if $rec.deterministic {
                sk[2 * $n..3 * $n].try_into().unwrap()
            } else {
                $rec.opt_rand.as_slice().try_into().unwrap()
            };
            let mut signature = [0u8; $sig_size];
            ops::sign::<$n, $m, $hp, $d, $a, $k, $hash>(
                &sk,
                &MessageParts::raw(&$rec.message),
                &opt_rand,
                &mut signature,
            );
            assert_eq!(signature, expected, "internal siggen tcId={}", $rec.tc_id);
        }
    }};
}

macro_rules! sigver_case {
    ($rec:expr, $ty:ty, $pk_size:expr) => {{
        let pk: [u8; $pk_size] = $rec.pk.as_slice().try_into().unwrap();
        let key = <$ty>::from_bytes(&pk);
        assert_eq!(
            key.verify_slice(&$rec.message, &$rec.signature, &$rec.context).is_ok(),
            $rec.expected,
            "sigver tcId={} reason={}",
            $rec.tc_id,
            $rec.reason
        );
    }};
}

#[test]
fn acvp_keygen() {
    let file = vectors();
    assert_eq!(file.keygen.len(), 120);
    for rec in &file.keygen {
        match rec.parameter_set.as_str() {
            "SLH-DSA-SHA2-128s" => keygen_case!(rec, SlhDsaSha2_128sSecretKey, 16, 48),
            "SLH-DSA-SHA2-128f" => keygen_case!(rec, SlhDsaSha2_128fSecretKey, 16, 48),
            "SLH-DSA-SHA2-192s" => keygen_case!(rec, SlhDsaSha2_192sSecretKey, 24, 72),
            "SLH-DSA-SHA2-192f" => keygen_case!(rec, SlhDsaSha2_192fSecretKey, 24, 72),
            "SLH-DSA-SHA2-256s" => keygen_case!(rec, SlhDsaSha2_256sSecretKey, 32, 96),
            "SLH-DSA-SHA2-256f" => keygen_case!(rec, SlhDsaSha2_256fSecretKey, 32, 96),
            "SLH-DSA-SHAKE-128s" => keygen_case!(rec, SlhDsaShake_128sSecretKey, 16, 48),
            "SLH-DSA-SHAKE-128f" => keygen_case!(rec, SlhDsaShake_128fSecretKey, 16, 48),
            "SLH-DSA-SHAKE-192s" => keygen_case!(rec, SlhDsaShake_192sSecretKey, 24, 72),
            "SLH-DSA-SHAKE-192f" => keygen_case!(rec, SlhDsaShake_192fSecretKey, 24, 72),
            "SLH-DSA-SHAKE-256s" => keygen_case!(rec, SlhDsaShake_256sSecretKey, 32, 96),
            "SLH-DSA-SHAKE-256f" => keygen_case!(rec, SlhDsaShake_256fSecretKey, 32, 96),
            other => panic!("unknown parameter set {other}"),
        }
    }
}

#[test]
fn acvp_siggen() {
    let file = vectors();
    assert_eq!(file.siggen.len(), 36);
    for rec in &file.siggen {
        match rec.parameter_set.as_str() {
            "SLH-DSA-SHA2-128s" => siggen_case!(
                rec,
                SlhDsaSha2_128sSecretKey,
                16,
                64,
                7856,
                30,
                9,
                7,
                12,
                14,
                crate::slh_dsa::hashes_sha2::Sha2L1<16, 30>
            ),
            "SLH-DSA-SHA2-128f" => siggen_case!(
                rec,
                SlhDsaSha2_128fSecretKey,
                16,
                64,
                17088,
                34,
                3,
                22,
                6,
                33,
                crate::slh_dsa::hashes_sha2::Sha2L1<16, 34>
            ),
            "SLH-DSA-SHA2-192s" => siggen_case!(
                rec,
                SlhDsaSha2_192sSecretKey,
                24,
                96,
                16224,
                39,
                9,
                7,
                14,
                17,
                crate::slh_dsa::hashes_sha2::Sha2L35<24, 39>
            ),
            "SLH-DSA-SHA2-192f" => siggen_case!(
                rec,
                SlhDsaSha2_192fSecretKey,
                24,
                96,
                35664,
                42,
                3,
                22,
                8,
                33,
                crate::slh_dsa::hashes_sha2::Sha2L35<24, 42>
            ),
            "SLH-DSA-SHA2-256s" => siggen_case!(
                rec,
                SlhDsaSha2_256sSecretKey,
                32,
                128,
                29792,
                47,
                8,
                8,
                14,
                22,
                crate::slh_dsa::hashes_sha2::Sha2L35<32, 47>
            ),
            "SLH-DSA-SHA2-256f" => siggen_case!(
                rec,
                SlhDsaSha2_256fSecretKey,
                32,
                128,
                49856,
                49,
                4,
                17,
                9,
                35,
                crate::slh_dsa::hashes_sha2::Sha2L35<32, 49>
            ),
            "SLH-DSA-SHAKE-128s" => siggen_case!(
                rec,
                SlhDsaShake_128sSecretKey,
                16,
                64,
                7856,
                30,
                9,
                7,
                12,
                14,
                crate::slh_dsa::hashes_shake::ShakeHash<16, 30>
            ),
            "SLH-DSA-SHAKE-128f" => siggen_case!(
                rec,
                SlhDsaShake_128fSecretKey,
                16,
                64,
                17088,
                34,
                3,
                22,
                6,
                33,
                crate::slh_dsa::hashes_shake::ShakeHash<16, 34>
            ),
            "SLH-DSA-SHAKE-192s" => siggen_case!(
                rec,
                SlhDsaShake_192sSecretKey,
                24,
                96,
                16224,
                39,
                9,
                7,
                14,
                17,
                crate::slh_dsa::hashes_shake::ShakeHash<24, 39>
            ),
            "SLH-DSA-SHAKE-192f" => siggen_case!(
                rec,
                SlhDsaShake_192fSecretKey,
                24,
                96,
                35664,
                42,
                3,
                22,
                8,
                33,
                crate::slh_dsa::hashes_shake::ShakeHash<24, 42>
            ),
            "SLH-DSA-SHAKE-256s" => siggen_case!(
                rec,
                SlhDsaShake_256sSecretKey,
                32,
                128,
                29792,
                47,
                8,
                8,
                14,
                22,
                crate::slh_dsa::hashes_shake::ShakeHash<32, 47>
            ),
            "SLH-DSA-SHAKE-256f" => siggen_case!(
                rec,
                SlhDsaShake_256fSecretKey,
                32,
                128,
                49856,
                49,
                4,
                17,
                9,
                35,
                crate::slh_dsa::hashes_shake::ShakeHash<32, 49>
            ),
            other => panic!("unknown parameter set {other}"),
        }
    }
}

#[test]
fn acvp_sigver() {
    let file = vectors();
    assert_eq!(file.sigver.len(), 36);
    for rec in &file.sigver {
        assert_eq!(rec.interface, 0);
        match rec.parameter_set.as_str() {
            "SLH-DSA-SHA2-128s" => sigver_case!(rec, SlhDsaSha2_128sPublicKey, 32),
            "SLH-DSA-SHA2-128f" => sigver_case!(rec, SlhDsaSha2_128fPublicKey, 32),
            "SLH-DSA-SHA2-192s" => sigver_case!(rec, SlhDsaSha2_192sPublicKey, 48),
            "SLH-DSA-SHA2-192f" => sigver_case!(rec, SlhDsaSha2_192fPublicKey, 48),
            "SLH-DSA-SHA2-256s" => sigver_case!(rec, SlhDsaSha2_256sPublicKey, 64),
            "SLH-DSA-SHA2-256f" => sigver_case!(rec, SlhDsaSha2_256fPublicKey, 64),
            "SLH-DSA-SHAKE-128s" => sigver_case!(rec, SlhDsaShake_128sPublicKey, 32),
            "SLH-DSA-SHAKE-128f" => sigver_case!(rec, SlhDsaShake_128fPublicKey, 32),
            "SLH-DSA-SHAKE-192s" => sigver_case!(rec, SlhDsaShake_192sPublicKey, 48),
            "SLH-DSA-SHAKE-192f" => sigver_case!(rec, SlhDsaShake_192fPublicKey, 48),
            "SLH-DSA-SHAKE-256s" => sigver_case!(rec, SlhDsaShake_256sPublicKey, 64),
            "SLH-DSA-SHAKE-256f" => sigver_case!(rec, SlhDsaShake_256fPublicKey, 64),
            other => panic!("unknown parameter set {other}"),
        }
    }
}

#[test]
fn parameter_set_metadata_matches_types() {
    assert_eq!(ParameterSet::ALL.len(), 12);
    for set in ParameterSet::ALL {
        assert_eq!(set.public_key_size(), 2 * set.n());
        assert_eq!(set.secret_key_size(), 4 * set.n());
        assert_eq!(set.seed_size(), 3 * set.n());
        assert_eq!(set.oid().len(), 9);
    }

    let expected_sizes = [
        (ParameterSet::Sha2_128s, 32, 64, 48, 7_856),
        (ParameterSet::Sha2_128f, 32, 64, 48, 17_088),
        (ParameterSet::Sha2_192s, 48, 96, 72, 16_224),
        (ParameterSet::Sha2_192f, 48, 96, 72, 35_664),
        (ParameterSet::Sha2_256s, 64, 128, 96, 29_792),
        (ParameterSet::Sha2_256f, 64, 128, 96, 49_856),
        (ParameterSet::Shake_128s, 32, 64, 48, 7_856),
        (ParameterSet::Shake_128f, 32, 64, 48, 17_088),
        (ParameterSet::Shake_192s, 48, 96, 72, 16_224),
        (ParameterSet::Shake_192f, 48, 96, 72, 35_664),
        (ParameterSet::Shake_256s, 64, 128, 96, 29_792),
        (ParameterSet::Shake_256f, 64, 128, 96, 49_856),
    ];
    for (set, pk, sk, seed, sig) in expected_sizes {
        assert_eq!(set.public_key_size(), pk);
        assert_eq!(set.secret_key_size(), sk);
        assert_eq!(set.seed_size(), seed);
        assert_eq!(set.signature_size(), sig);
    }

    assert_eq!(SlhDsaSha2_128sSecretKey::PARAMETER_SET, ParameterSet::Sha2_128s);
    assert_eq!(SlhDsaSha2_128sSecretKey::SIZE, SLH_DSA_SHA2_128S_SECRET_KEY_SIZE);
    assert_eq!(SlhDsaSha2_128sPublicKey::SIZE, SLH_DSA_SHA2_128S_PUBLIC_KEY_SIZE);
    assert_eq!(SlhDsaSha2_128sSecretKey::SIGNATURE_SIZE, SLH_DSA_SHA2_128S_SIGNATURE_SIZE);
}

#[test]
fn sha2_128f_roundtrip() {
    let seed = [7u8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);
    assert_eq!(key.seed(), &seed);
    let public = key.public_key();
    let expected_public: [u8; SLH_DSA_SHA2_128F_PUBLIC_KEY_SIZE] = key.to_bytes()[32..].try_into().unwrap();
    assert_eq!(public.to_bytes(), expected_public);

    let message = b"SLH-DSA roundtrip";
    let signature = key.sign_deterministic(message, b"ctx").unwrap();
    public.verify(message, &signature, b"ctx").unwrap();
    public.verify_slice(message, &signature, b"ctx").unwrap();

    assert!(public.verify(message, &signature, b"wrong").is_err());
    assert!(public.verify(b"wrong", &signature, b"ctx").is_err());

    let mut bad = signature;
    bad[0] ^= 1;
    assert!(public.verify(message, &bad, b"ctx").is_err());
}

#[test]
fn shake_128f_roundtrip_and_empty_message() {
    let seed = [9u8; SLH_DSA_SHAKE_128F_SEED_SIZE];
    let key = SlhDsaShake_128fSecretKey::new(&seed);
    let public = key.public_key();

    let signature = key.sign_deterministic(b"", b"").unwrap();
    public.verify(b"", &signature, b"").unwrap();
}

#[test]
fn context_and_length_errors() {
    let seed = [3u8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);
    let public = key.public_key();
    let signature = key.sign_deterministic(b"m", b"").unwrap();

    let too_long = [0u8; CONTEXT_MAX_LEN + 1];
    assert_eq!(
        key.sign_deterministic(b"m", &too_long).unwrap_err(),
        SlhDsaError::ContextTooLong
    );
    assert_eq!(
        public.verify(b"m", &signature, &too_long).unwrap_err(),
        SlhDsaError::ContextTooLong
    );

    assert_eq!(
        public
            .verify_slice(b"m", &signature[..signature.len() - 1], b"")
            .unwrap_err(),
        SlhDsaError::InvalidSignatureLength
    );
    let mut too_large = [0u8; SLH_DSA_SHA2_128F_SIGNATURE_SIZE + 1];
    too_large[..signature.len()].copy_from_slice(&signature);
    assert_eq!(
        public.verify_slice(b"m", &too_large, b"").unwrap_err(),
        SlhDsaError::InvalidSignatureLength
    );

    let valid_context = [0u8; CONTEXT_MAX_LEN];
    let signature = key.sign_deterministic(b"m", &valid_context).unwrap();
    public.verify(b"m", &signature, &valid_context).unwrap();
}

#[test]
fn key_parsing_rejects_wrong_lengths() {
    let seed = [1u8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);

    let sk = key.to_bytes();
    let pk = key.public_key().to_bytes();

    assert!(SlhDsaSha2_128fSecretKey::try_from(sk.as_slice()).is_ok());
    assert!(SlhDsaSha2_128fSecretKey::try_from(&sk[..sk.len() - 1]).is_err());
    assert!(SlhDsaSha2_128fSecretKey::try_from([0u8; SLH_DSA_SHA2_128F_SECRET_KEY_SIZE + 1].as_slice()).is_err());
    assert!(SlhDsaSha2_128fPublicKey::try_from(pk.as_slice()).is_ok());
    assert!(SlhDsaSha2_128fPublicKey::try_from(&pk[..pk.len() - 1]).is_err());
    assert!(SlhDsaSha2_128fPublicKey::try_from([0u8; SLH_DSA_SHA2_128F_PUBLIC_KEY_SIZE + 1].as_slice()).is_err());
}

#[test]
fn secret_debug_is_redacted() {
    let seed = [1u8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);
    let text = format!("{key:?}");
    assert!(text.contains("SlhDsaSha2_128fSecretKey"));
    assert!(!text.contains("bytes"));
    assert!(!text.contains("01010101"));
}

#[test]
fn duplicate_key_construction_matches() {
    let seed = [5u8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);
    let loaded = SlhDsaSha2_128fSecretKey::from_bytes(&key.to_bytes());
    let split = SlhDsaSha2_128fSecretKey::from_seeds(
        seed[..16].try_into().unwrap(),
        seed[16..32].try_into().unwrap(),
        seed[32..].try_into().unwrap(),
    );
    assert_eq!(key.to_bytes(), split.to_bytes());
    assert_eq!(key.public_key(), loaded.public_key());
    assert_eq!(
        key.sign_deterministic(b"m", b"c").unwrap(),
        loaded.sign_deterministic(b"m", b"c").unwrap()
    );
}

#[test]
fn oid_sequence_matches_rfc9909() {
    let expected_last: [u8; 12] = [0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f];
    for (index, set) in ParameterSet::ALL.into_iter().enumerate() {
        let oid = set.oid();
        assert_eq!(oid.len(), 9);
        assert_eq!(oid[..8], [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03]);
        assert_eq!(oid[8], expected_last[index]);
        assert!(set.name().starts_with("SLH-DSA-"));
    }
    assert_eq!(SlhDsaSha2_128sSecretKey::NAME, "SLH-DSA-SHA2-128s");
    assert_eq!(SlhDsaShake_256fPublicKey::NAME, "SLH-DSA-SHAKE-256f");
}

#[test]
fn message_lengths_and_signature_regions() {
    let seed = [0x5au8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);
    let public = key.public_key();

    let lengths = [
        0usize, 1, 31, 55, 56, 63, 64, 65, 111, 112, 127, 128, 135, 136, 167, 168, 169, 255, 256, 1024,
    ];
    for &len in &lengths {
        let message = vec![0xa5u8; len];
        let signature = key.sign_deterministic(&message, b"boundary").unwrap();
        public.verify(&message, &signature, b"boundary").unwrap();
    }

    let message = b"tamper";
    let signature = key.sign_deterministic(message, b"").unwrap();
    let for_nodes = 33 * (6 + 1) * 16;
    let ht_start = 16 + for_nodes;
    for offset in [0, 16, ht_start, signature.len() - 1] {
        let mut bad = signature;
        bad[offset] ^= 0x80;
        assert!(
            public.verify(message, &bad, b"").is_err(),
            "tampered signature offset {offset} verified"
        );
    }
}

#[test]
fn sign_with_rand_into_matches_deterministic() {
    let seed = [0x33u8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);
    let opt_rand: [u8; 16] = key.to_bytes()[32..48].try_into().unwrap();
    let expected = key.sign_deterministic(b"into", b"c").unwrap();

    let mut actual = [0u8; SLH_DSA_SHA2_128F_SIGNATURE_SIZE];
    key.sign_with_rand_into(&mut actual, b"into", b"c", &opt_rand).unwrap();
    assert_eq!(actual, expected);

    key.public_key().verify(b"into", &actual, b"c").unwrap();
}

#[test]
fn malformed_signatures_never_panic() {
    let seed = [0x77u8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);
    let public = key.public_key();
    let mut state = 0x1234_5678_9abc_def0u64;

    for _ in 0..16 {
        let mut signature = [0u8; SLH_DSA_SHA2_128F_SIGNATURE_SIZE];
        for byte in &mut signature {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
        assert!(public.verify_slice(b"message", &signature, b"").is_err());
    }
}

#[test]
fn keys_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}

    macro_rules! check {
        ($($ty:ty),* $(,)?) => {
            $(assert_send_sync::<$ty>();)*
        };
    }

    check!(
        SlhDsaSha2_128sSecretKey,
        SlhDsaSha2_128fSecretKey,
        SlhDsaSha2_192sSecretKey,
        SlhDsaSha2_192fSecretKey,
        SlhDsaSha2_256sSecretKey,
        SlhDsaSha2_256fSecretKey,
        SlhDsaSha2_128sPublicKey,
        SlhDsaSha2_128fPublicKey,
        SlhDsaSha2_192sPublicKey,
        SlhDsaSha2_192fPublicKey,
        SlhDsaSha2_256sPublicKey,
        SlhDsaSha2_256fPublicKey,
        SlhDsaShake_128sSecretKey,
        SlhDsaShake_128fSecretKey,
        SlhDsaShake_192sSecretKey,
        SlhDsaShake_192fSecretKey,
        SlhDsaShake_256sSecretKey,
        SlhDsaShake_256fSecretKey,
        SlhDsaShake_128sPublicKey,
        SlhDsaShake_128fPublicKey,
        SlhDsaShake_192sPublicKey,
        SlhDsaShake_192fPublicKey,
        SlhDsaShake_256sPublicKey,
        SlhDsaShake_256fPublicKey,
    );
}

#[cfg(feature = "zeroize")]
#[test]
fn secret_key_zeroize_clears_bytes() {
    use zeroize::Zeroize;

    let seed = [0x44u8; SLH_DSA_SHA2_128F_SEED_SIZE];
    let mut key = SlhDsaSha2_128fSecretKey::new(&seed);
    key.zeroize();
    assert_eq!(key.to_bytes(), [0u8; SLH_DSA_SHA2_128F_SECRET_KEY_SIZE]);
}

#[cfg(feature = "random")]
#[test]
fn generate_and_hedged_sign() {
    let key = SlhDsaSha2_128fSecretKey::generate().unwrap();
    let public = key.public_key();
    let first = key.sign(b"hedged", b"ctx").unwrap();
    let second = key.sign(b"hedged", b"ctx").unwrap();
    public.verify(b"hedged", &first, b"ctx").unwrap();
    public.verify(b"hedged", &second, b"ctx").unwrap();
    assert_ne!(first, second);

    let mut into = [0u8; SLH_DSA_SHA2_128F_SIGNATURE_SIZE];
    key.sign_into(&mut into, b"hedged", b"ctx").unwrap();
    public.verify(b"hedged", &into, b"ctx").unwrap();
}

#[test]
fn vector_coverage() {
    use std::collections::BTreeSet;

    let file = vectors();
    let keygen_sets: BTreeSet<&str> = file.keygen.iter().map(|r| r.parameter_set.as_str()).collect();
    assert_eq!(keygen_sets.len(), 12);

    for set in ParameterSet::ALL {
        let name = set.name();
        assert!(keygen_sets.contains(name), "missing keyGen {name}");
        assert!(
            file.siggen
                .iter()
                .any(|r| r.parameter_set == name && r.interface == 0 && r.deterministic)
        );
        assert!(
            file.siggen
                .iter()
                .any(|r| r.parameter_set == name && r.interface == 0 && !r.deterministic)
        );
        assert!(
            file.siggen
                .iter()
                .any(|r| r.parameter_set == name && r.interface == 1 && r.deterministic)
        );
        assert!(file.sigver.iter().any(|r| r.parameter_set == name && r.expected));
    }

    for set in [
        "SLH-DSA-SHA2-128f",
        "SLH-DSA-SHAKE-128f",
        "SLH-DSA-SHA2-192s",
        "SLH-DSA-SHAKE-256f",
    ] {
        let reasons: BTreeSet<&str> = file
            .sigver
            .iter()
            .filter(|r| r.parameter_set == set)
            .map(|r| r.reason.as_str())
            .collect();
        for reason in ["R", "SIGFORS", "SIGHT", "message", "too_small", "too_large"] {
            assert!(reasons.contains(reason), "missing {reason} for {set}");
        }
    }
}
