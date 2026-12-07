//! Known-answer and behavioral tests for `MLKEM1024-P384` and `MLKEM1024-X448`.
//!
//! The P-384 vectors in `testdata/mlkem/composite_mlkem1024_p384.json` are the
//! ten vectors from Appendix B.3 of draft-irtf-cfrg-concrete-hybrid-kems-04.
//!
//! `MLKEM1024-X448` is an stdx extension and has no external vectors. Its
//! tests recompute every component and the CG combiner from the ML-KEM-1024
//! and X448 primitives, and check the deterministic round trip.

use json::Decode;

use super::*;
use crate::{
    Hasher,
    curve448::x448,
    p384,
    sha3::{Sha3_256, Shake256},
};

fn hex_array<const N: usize>(value: &str) -> [u8; N] {
    hex::decode(value)
        .expect("test vector is valid hex")
        .try_into()
        .expect("test vector has the expected length")
}

#[test]
fn constants_match_the_specification() {
    assert_eq!(MLKEM_1024_P384_SEED_SIZE, 32);
    assert_eq!(MLKEM_1024_P384_SECRET_KEY_SIZE, 32);
    assert_eq!(MLKEM_1024_P384_PUBLIC_KEY_SIZE, 1665);
    assert_eq!(MLKEM_1024_P384_CIPHERTEXT_SIZE, 1665);
    assert_eq!(MLKEM_1024_P384_SHARED_SECRET_SIZE, 32);
    assert_eq!(MLKEM_1024_P384_ENCAPS_RANDOMNESS_SIZE, 80);
    assert_eq!(MLKEM_1024_P384_LABEL, b"MLKEM1024-P384");

    assert_eq!(MLKEM_1024_X448_SEED_SIZE, 32);
    assert_eq!(MLKEM_1024_X448_SECRET_KEY_SIZE, 32);
    assert_eq!(MLKEM_1024_X448_PUBLIC_KEY_SIZE, 1624);
    assert_eq!(MLKEM_1024_X448_CIPHERTEXT_SIZE, 1624);
    assert_eq!(MLKEM_1024_X448_SHARED_SECRET_SIZE, 32);
    assert_eq!(MLKEM_1024_X448_ENCAPS_RANDOMNESS_SIZE, 88);
    assert_eq!(MLKEM_1024_X448_LABEL, b"MLKEM1024-X448");
}

#[derive(Decode)]
struct P384Vector {
    seed: String,
    randomness: String,
    decapsulation_key: String,
    decapsulation_key_pq: String,
    decapsulation_key_t: String,
    encapsulation_key: String,
    ciphertext: String,
    shared_secret: String,
}

#[test]
fn draft_b3_known_answer_vectors() {
    let vectors: Vec<P384Vector> = json::from_str(include_str!("../../testdata/mlkem/composite_mlkem1024_p384.json"))
        .expect("test vectors are valid JSON");
    assert_eq!(vectors.len(), 10, "Appendix B.3 must contain ten vectors");

    for (index, vector) in vectors.iter().enumerate() {
        let seed: [u8; MLKEM_1024_P384_SEED_SIZE] = hex_array(&vector.seed);
        let randomness: [u8; MLKEM_1024_P384_ENCAPS_RANDOMNESS_SIZE] = hex_array(&vector.randomness);
        let expected_dk: [u8; MLKEM_1024_P384_SECRET_KEY_SIZE] = hex_array(&vector.decapsulation_key);
        let expected_dk_pq: [u8; 64] = hex_array(&vector.decapsulation_key_pq);
        let expected_dk_t: [u8; p384::SECRET_KEY_SIZE] = hex_array(&vector.decapsulation_key_t);
        let expected_ek: [u8; MLKEM_1024_P384_PUBLIC_KEY_SIZE] = hex_array(&vector.encapsulation_key);
        let expected_ct: [u8; MLKEM_1024_P384_CIPHERTEXT_SIZE] = hex_array(&vector.ciphertext);
        let expected_ss: [u8; MLKEM_1024_P384_SHARED_SECRET_SIZE] = hex_array(&vector.shared_secret);

        assert_eq!(expected_dk, seed, "vector {index}: decapsulation key must equal the seed");

        // The PRG splits SHAKE256(seed) into the ML-KEM-1024 seed and the
        // P-384 scalar seed, PQ first.
        let mut expanded = [0u8; 64 + p384::SECRET_KEY_SIZE];
        Shake256::hash(&seed, &mut expanded);
        assert_eq!(&expanded[..64], &expected_dk_pq, "vector {index}: PQ seed mismatch");
        assert_eq!(&expanded[64..], &expected_dk_t, "vector {index}: T seed mismatch");

        let (secret_key, public_key) = MlKem1024P384SecretKey::generate_derand(&seed)
            .unwrap_or_else(|err| panic!("vector {index}: key generation failed: {err}"));
        assert_eq!(secret_key.to_bytes(), seed, "vector {index}: seed mismatch");
        assert_eq!(public_key.to_bytes(), expected_ek, "vector {index}: ek mismatch");

        // Check each component independently.
        let (_, mlkem_public_key) = SecretKey1024::generate_derand(&expected_dk_pq);
        assert_eq!(
            &mlkem_public_key.to_bytes()[..],
            &expected_ek[..PUBLIC_KEY_SIZE_1024],
            "vector {index}: ML-KEM-1024 public key mismatch"
        );
        let p384_secret_key = p384::SecretKey::from_bytes(&expected_dk_t).unwrap();
        assert_eq!(
            &p384_secret_key.public_key().to_bytes()[..],
            &expected_ek[PUBLIC_KEY_SIZE_1024..],
            "vector {index}: P-384 public key mismatch"
        );

        let (ss, ct) = public_key
            .encapsulate_derand(&randomness)
            .unwrap_or_else(|err| panic!("vector {index}: encapsulation failed: {err}"));
        assert_eq!(ct, expected_ct, "vector {index}: ciphertext mismatch");
        assert_eq!(ss, expected_ss, "vector {index}: shared secret mismatch");
        assert_eq!(
            secret_key.decapsulate(&ct).unwrap(),
            expected_ss,
            "vector {index}: decapsulation mismatch"
        );
    }
}

#[test]
fn x448_construction_matches_components() {
    let seed = [0x42u8; MLKEM_1024_X448_SEED_SIZE];
    let randomness = [0x99u8; MLKEM_1024_X448_ENCAPS_RANDOMNESS_SIZE];

    let (secret_key, public_key) = MlKem1024X448SecretKey::generate_derand(&seed);
    assert_eq!(secret_key.to_bytes(), seed);

    let mut expanded = [0u8; 64 + x448::KEY_SIZE];
    Shake256::hash(&seed, &mut expanded);
    let seed_pq: &[u8; 64] = expanded[..64].try_into().unwrap();
    let seed_t: &[u8; x448::KEY_SIZE] = expanded[64..].try_into().unwrap();

    let (_, expected_mlkem_public_key) = SecretKey1024::generate_derand(seed_pq);
    let expected_x448_public_key = x448::SecretKey::from_bytes(seed_t).public_key().to_bytes();

    let encoded_public_key = public_key.to_bytes();
    assert_eq!(
        &encoded_public_key[..PUBLIC_KEY_SIZE_1024],
        &expected_mlkem_public_key.to_bytes()[..]
    );
    assert_eq!(&encoded_public_key[PUBLIC_KEY_SIZE_1024..], &expected_x448_public_key[..]);

    let (shared_secret, ciphertext) = public_key.encapsulate_derand(&randomness).unwrap();

    let mlkem_public_key =
        PublicKey1024::from_bytes(encoded_public_key[..PUBLIC_KEY_SIZE_1024].try_into().unwrap()).unwrap();
    let (ss_pq, ct_pq) = mlkem_public_key.encapsulate_derand(randomness[..32].try_into().unwrap());
    let ephemeral = x448::SecretKey::from_bytes(randomness[32..].try_into().unwrap());
    let ct_t = ephemeral.public_key().to_bytes();
    let ss_t = ephemeral
        .ecdh(&x448::PublicKey::from_bytes(expected_x448_public_key[..].try_into().unwrap()))
        .unwrap();

    let mut hasher = Sha3_256::new();
    hasher.update(&ss_pq);
    hasher.update(&ss_t);
    hasher.update(&ct_t);
    hasher.update(&expected_x448_public_key);
    hasher.update(MLKEM_1024_X448_LABEL);
    let expected_shared_secret: [u8; 32] = hasher.sum().as_ref().try_into().unwrap();

    assert_eq!(&ciphertext[..CIPHERTEXT_SIZE_1024], &ct_pq[..]);
    assert_eq!(&ciphertext[CIPHERTEXT_SIZE_1024..], &ct_t[..]);
    assert_eq!(shared_secret, expected_shared_secret);
    assert_eq!(secret_key.decapsulate(&ciphertext).unwrap(), shared_secret);
}

#[test]
fn round_trip() {
    let (secret_key, public_key) = MlKem1024P384SecretKey::generate().unwrap();
    let (shared_secret, ciphertext) = public_key.encapsulate().unwrap();
    assert_eq!(secret_key.decapsulate(&ciphertext).unwrap(), shared_secret);

    let (secret_key, public_key) = MlKem1024X448SecretKey::generate().unwrap();
    let (shared_secret, ciphertext) = public_key.encapsulate().unwrap();
    assert_eq!(secret_key.decapsulate(&ciphertext).unwrap(), shared_secret);
}

#[test]
fn deterministic_key_generation_and_encapsulation() {
    let p384_seed = [7u8; MLKEM_1024_P384_SEED_SIZE];
    let (p384_secret_1, p384_public_1) = MlKem1024P384SecretKey::generate_derand(&p384_seed).unwrap();
    let (p384_secret_2, p384_public_2) = MlKem1024P384SecretKey::generate_derand(&p384_seed).unwrap();
    assert!(p384_secret_1 == p384_secret_2);
    assert_eq!(p384_public_1, p384_public_2);

    let p384_randomness = [8u8; MLKEM_1024_P384_ENCAPS_RANDOMNESS_SIZE];
    let (p384_ss_1, p384_ct_1) = p384_public_1.encapsulate_derand(&p384_randomness).unwrap();
    let (p384_ss_2, p384_ct_2) = p384_public_1.encapsulate_derand(&p384_randomness).unwrap();
    assert_eq!(p384_ss_1, p384_ss_2);
    assert_eq!(p384_ct_1, p384_ct_2);

    let x448_seed = [9u8; MLKEM_1024_X448_SEED_SIZE];
    let (x448_secret_1, x448_public_1) = MlKem1024X448SecretKey::generate_derand(&x448_seed);
    let (x448_secret_2, x448_public_2) = MlKem1024X448SecretKey::generate_derand(&x448_seed);
    assert!(x448_secret_1 == x448_secret_2);
    assert_eq!(x448_public_1, x448_public_2);

    let x448_randomness = [10u8; MLKEM_1024_X448_ENCAPS_RANDOMNESS_SIZE];
    let (x448_ss_1, x448_ct_1) = x448_public_1.encapsulate_derand(&x448_randomness).unwrap();
    let (x448_ss_2, x448_ct_2) = x448_public_1.encapsulate_derand(&x448_randomness).unwrap();
    assert_eq!(x448_ss_1, x448_ss_2);
    assert_eq!(x448_ct_1, x448_ct_2);
}

#[test]
fn p384_rejects_invalid_randomness_and_public_keys() {
    let (_, public_key) = MlKem1024P384SecretKey::generate_derand(&[1u8; 32]).unwrap();

    // A zero P-384 scalar is invalid.
    let mut randomness = [0u8; MLKEM_1024_P384_ENCAPS_RANDOMNESS_SIZE];
    randomness[32..].fill(0);
    assert_eq!(
        public_key.encapsulate_derand(&randomness).unwrap_err(),
        MlKem1024P384Error::InvalidRandomness
    );

    // A compressed P-384 point is not the required uncompressed encoding.
    let mut public_key_bytes = public_key.to_bytes();
    public_key_bytes[PUBLIC_KEY_SIZE_1024] = 0x02;
    assert_eq!(
        MlKem1024P384PublicKey::from_bytes(&public_key_bytes).unwrap_err(),
        MlKem1024P384Error::InvalidPublicKey
    );

    // Corrupt P-384 coordinates are rejected.
    let mut public_key_bytes = public_key.to_bytes();
    public_key_bytes[PUBLIC_KEY_SIZE_1024 + 1..].fill(0xff);
    assert_eq!(
        MlKem1024P384PublicKey::from_bytes(&public_key_bytes).unwrap_err(),
        MlKem1024P384Error::InvalidPublicKey
    );
}

#[test]
fn x448_rejects_low_order_points() {
    let (_, public_key) = MlKem1024X448SecretKey::generate_derand(&[2u8; 32]);

    // The all-zero u-coordinate is a low-order point.
    let mut public_key_bytes = public_key.to_bytes();
    public_key_bytes[PUBLIC_KEY_SIZE_1024..].fill(0);
    assert_eq!(
        MlKem1024X448PublicKey::from_bytes(&public_key_bytes).unwrap_err(),
        MlKem1024X448Error::InvalidPublicKey
    );

    // A low-order ciphertext component is rejected during decapsulation.
    let seed = [3u8; MLKEM_1024_X448_SEED_SIZE];
    let (secret_key, public_key) = MlKem1024X448SecretKey::generate_derand(&seed);
    let (_, mut ciphertext) = public_key.encapsulate_derand(&[4u8; 88]).unwrap();
    ciphertext[CIPHERTEXT_SIZE_1024..].fill(0);
    assert_eq!(
        secret_key.decapsulate(&ciphertext).unwrap_err(),
        MlKem1024X448Error::InvalidCiphertext
    );
}

#[test]
fn wrong_lengths_are_rejected() {
    assert_eq!(
        MlKem1024P384SecretKey::try_from([0u8; 31].as_slice()).err(),
        Some(MlKem1024P384Error::InvalidSecretKey)
    );
    assert_eq!(
        MlKem1024P384PublicKey::try_from([0u8; 1664].as_slice()).err(),
        Some(MlKem1024P384Error::InvalidPublicKey)
    );
    assert_eq!(
        MlKem1024X448SecretKey::try_from([0u8; 31].as_slice()).err(),
        Some(MlKem1024X448Error::InvalidSecretKey)
    );
    assert_eq!(
        MlKem1024X448PublicKey::try_from([0u8; 1623].as_slice()).err(),
        Some(MlKem1024X448Error::InvalidPublicKey)
    );
}

#[test]
fn tampered_ciphertexts_produce_different_secrets_or_errors() {
    let (p384_secret_key, p384_public_key) = MlKem1024P384SecretKey::generate().unwrap();
    let (p384_ss, p384_ct) = p384_public_key.encapsulate().unwrap();
    for position in [0usize, 100, CIPHERTEXT_SIZE_1024, MLKEM_1024_P384_CIPHERTEXT_SIZE - 1] {
        let mut tampered = p384_ct;
        tampered[position] ^= 1;
        match p384_secret_key.decapsulate(&tampered) {
            Ok(ss) => assert_ne!(ss, p384_ss),
            Err(err) => assert_eq!(err, MlKem1024P384Error::InvalidCiphertext),
        }
    }

    let (x448_secret_key, x448_public_key) = MlKem1024X448SecretKey::generate().unwrap();
    let (x448_ss, x448_ct) = x448_public_key.encapsulate().unwrap();
    for position in [0usize, 100, CIPHERTEXT_SIZE_1024, MLKEM_1024_X448_CIPHERTEXT_SIZE - 1] {
        let mut tampered = x448_ct;
        tampered[position] ^= 1;
        match x448_secret_key.decapsulate(&tampered) {
            Ok(ss) => assert_ne!(ss, x448_ss),
            Err(err) => assert_eq!(err, MlKem1024X448Error::InvalidCiphertext),
        }
    }
}
