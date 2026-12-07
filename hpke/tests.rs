//! HPKE tests, including the test vector corpus of `draft-ietf-hpke-hpke-05`
//! (Appendices C and D) and the post-quantum vectors of `draft-ietf-hpke-pq-05`.

use json::Value;

use crate::{
    HpkeError, Mode,
    aead::{Aead, Aegis256, Aegis256X2, Aegis256X4, Aes256Gcm, ChaCha20Poly1305, ExportOnly},
    kdf::{HkdfSha256, HkdfSha384, HkdfSha512, Kdf, Shake256},
    kem::{Kem, MLKEM768X25519, MLKEM1024P384, MLKEM1024X448, P521HkdfSha512, X448HkdfSha512},
};

/// Decodes a hex field, treating a missing field as empty.
fn hex_field(value: &Value, key: &str) -> Vec<u8> {
    match value.get(key).and_then(Value::as_str) {
        Some(s) => hex::decode(s).unwrap(),
        None => Vec::new(),
    }
}

/// Serializes and hex-encodes a secret key.
fn secret_key_hex<K: Kem>(secret_key: &K::SecretKey) -> String {
    let mut bytes = vec![0u8; K::SECRET_KEY_SIZE];
    K::secret_key_to_bytes(&mut bytes, secret_key).unwrap();
    return hex::encode(bytes);
}

/// Serializes and hex-encodes a public key.
fn public_key_hex<K: Kem>(public_key: &K::PublicKey) -> String {
    let mut bytes = vec![0u8; K::PUBLIC_KEY_SIZE];
    K::public_key_to_bytes(&mut bytes, public_key).unwrap();
    return hex::encode(bytes);
}

/// Checks a single setup vector (Appendices C and D) against the recipient-side
/// key schedule.
///
/// The sender's key schedule is validated indirectly: re-encapsulating with the
/// vector's ephemeral key must reproduce `skEm`/`pkEm` and `shared_secret`, and
/// opening the vector's ciphertexts and reproducing its exported values
/// exercises the complete key schedule.
fn check_vector<K: Kem, D: crate::kdf::Kdf, A: crate::aead::Aead>(vector: &Value<'_>) {
    let mode = vector["mode"].as_u64().unwrap() as u8;
    let info = hex_field(vector, "info");

    // Recipient key pair. `skRm` is serialized verbatim: draft-ietf-hpke-hpke-05
    // Section 7.1.2 no longer clamps X25519/X448 private keys.
    let (recipient_secret_key, recipient_public_key) = K::derive_keypair(&hex_field(vector, "ikmR")).unwrap();
    assert_eq!(
        secret_key_hex::<K>(&recipient_secret_key),
        vector["skRm"].as_str().unwrap(),
        "skRm mismatch"
    );
    assert_eq!(
        public_key_hex::<K>(&recipient_public_key),
        vector["pkRm"].as_str().unwrap(),
        "pkRm mismatch"
    );

    // Ephemeral key pair.
    let (ephemeral_secret_key, ephemeral_public_key) = K::derive_keypair(&hex_field(vector, "ikmE")).unwrap();
    assert_eq!(
        secret_key_hex::<K>(&ephemeral_secret_key),
        vector["skEm"].as_str().unwrap(),
        "skEm mismatch"
    );
    assert_eq!(
        public_key_hex::<K>(&ephemeral_public_key),
        vector["pkEm"].as_str().unwrap(),
        "pkEm mismatch"
    );

    // Encapsulation.
    let (shared_secret, encapped_key) = K::encap_with_ephemeral(&ephemeral_secret_key, &recipient_public_key).unwrap();
    assert_eq!(
        shared_secret.as_ref(),
        hex_field(vector, "shared_secret").as_slice(),
        "shared_secret mismatch"
    );
    let mut encapped_key_bytes = vec![0u8; K::ENCAPPED_KEY_SIZE];
    K::encapped_key_to_bytes(&mut encapped_key_bytes, &encapped_key).unwrap();
    assert_eq!(
        hex::encode(&encapped_key_bytes),
        vector["enc"].as_str().unwrap(),
        "enc mismatch"
    );

    // Recipient setup.
    let encapped_key_from_vector = K::encapped_key_from_bytes(&hex_field(vector, "enc")).unwrap();
    let pre_shared_key = hex_field(vector, "psk");
    let pre_shared_key_id = hex_field(vector, "psk_id");
    let recipient_mode = match mode {
        0 => Mode::Base,
        1 => Mode::PreSharedKey {
            pre_shared_key: &pre_shared_key,
            pre_shared_key_id: &pre_shared_key_id,
        },
        _ => panic!("unexpected mode {mode}"),
    };
    let mut recipient =
        crate::new_recipient::<K, D, A>(&recipient_mode, &recipient_secret_key, &encapped_key_from_vector, &info)
            .unwrap();

    // Encryptions. The Export-Only pseudo-AEAD has no encryptions.
    if vector["aead_id"].as_u64().unwrap() != 0xffff {
        for (i, encryption) in vector["encryptions"].as_array().unwrap().iter().enumerate() {
            let associated_data = hex_field(encryption, "aad");
            let ciphertext = hex_field(encryption, "ct");
            let plaintext = hex_field(encryption, "pt");

            let split = ciphertext.len() - A::TAG_SIZE;
            let (body, tag) = ciphertext.split_at(split);
            let mut buffer = body.to_vec();
            recipient
                .open_in_place(&mut buffer, &associated_data, tag)
                .unwrap_or_else(|err| panic!("encryption {i}: {err}"));
            assert_eq!(buffer, plaintext, "encryption {i} plaintext mismatch");
        }
    }

    // Exported values.
    for export in vector["exports"].as_array().unwrap() {
        let exporter_context = hex_field(export, "exporter_context");
        let len = export["L"].as_u64().unwrap() as usize;
        let mut out = vec![0u8; len];
        recipient.export(&mut out, &exporter_context).unwrap();
        assert_eq!(
            hex::encode(&out),
            export["exported_value"].as_str().unwrap(),
            "exported value mismatch"
        );
    }

    // Forward check: the sender's key schedule, built from the vector's shared
    // secret, must reproduce the published ciphertexts and exported values.
    let sender_mode = match mode {
        0 => Mode::Base,
        1 => Mode::PreSharedKey {
            pre_shared_key: &pre_shared_key,
            pre_shared_key_id: &pre_shared_key_id,
        },
        _ => panic!("unexpected mode {mode}"),
    };
    let mut sender =
        crate::context::new_sender_from_shared_secret::<K, D, A>(&sender_mode, &shared_secret, &info).unwrap();
    if vector["aead_id"].as_u64().unwrap() != 0xffff {
        for (i, encryption) in vector["encryptions"].as_array().unwrap().iter().enumerate() {
            let associated_data = hex_field(encryption, "aad");
            let plaintext = hex_field(encryption, "pt");
            let expected = hex_field(encryption, "ct");
            let ciphertext = sender.seal(&plaintext, &associated_data).unwrap();
            assert_eq!(ciphertext, expected, "encryption {i} ciphertext mismatch");
        }
    }
    for export in vector["exports"].as_array().unwrap() {
        let exporter_context = hex_field(export, "exporter_context");
        let len = export["L"].as_u64().unwrap() as usize;
        let mut out = vec![0u8; len];
        sender.export(&mut out, &exporter_context).unwrap();
        assert_eq!(
            hex::encode(&out),
            export["exported_value"].as_str().unwrap(),
            "exported value mismatch (sender)"
        );
    }
}

macro_rules! check_aead {
    ($kem:ty, $vector:expr) => {{
        let kdf_id = $vector["kdf_id"].as_u64().unwrap() as u16;
        let aead_id = $vector["aead_id"].as_u64().unwrap() as u16;
        match (kdf_id, aead_id) {
            (0x0001, 0x0001) => check_vector::<$kem, HkdfSha256, TestAes128Gcm>($vector),
            (0x0001, 0x0002) => check_vector::<$kem, HkdfSha256, Aes256Gcm>($vector),
            (0x0001, 0x0003) => check_vector::<$kem, HkdfSha256, ChaCha20Poly1305>($vector),
            (0x0001, 0xffff) => check_vector::<$kem, HkdfSha256, ExportOnly>($vector),
            (0x0002, 0x0001) => check_vector::<$kem, HkdfSha384, TestAes128Gcm>($vector),
            (0x0002, 0x0002) => check_vector::<$kem, HkdfSha384, Aes256Gcm>($vector),
            (0x0002, 0x0003) => check_vector::<$kem, HkdfSha384, ChaCha20Poly1305>($vector),
            (0x0002, 0xffff) => check_vector::<$kem, HkdfSha384, ExportOnly>($vector),
            (0x0003, 0x0001) => check_vector::<$kem, HkdfSha512, TestAes128Gcm>($vector),
            (0x0003, 0x0002) => check_vector::<$kem, HkdfSha512, Aes256Gcm>($vector),
            (0x0003, 0x0003) => check_vector::<$kem, HkdfSha512, ChaCha20Poly1305>($vector),
            (0x0003, 0xffff) => check_vector::<$kem, HkdfSha512, ExportOnly>($vector),
            _ => panic!("unexpected KDF/AEAD combination {kdf_id:#06x}/{aead_id:#06x}"),
        }
    }};
}

/// Checks a single setup vector from `draft-ietf-hpke-pq-05`.
///
/// Unlike the `draft-ietf-hpke-hpke` vectors, hybrid KEMs do not derive an
/// ephemeral key pair from `ikmE`: `ikmE` is the KEM's deterministic
/// encapsulation randomness, consumed by [`Kem::encap_deterministic`].
fn check_pq_vector<K: Kem, D: crate::kdf::Kdf, A: crate::aead::Aead>(vector: &Value<'_>) {
    let info = hex_field(vector, "info");

    // Recipient key pair.
    let (recipient_secret_key, recipient_public_key) = K::derive_keypair(&hex_field(vector, "ikmR")).unwrap();
    assert_eq!(
        public_key_hex::<K>(&recipient_public_key),
        vector["pkRm"].as_str().unwrap(),
        "pkRm mismatch"
    );

    // Deterministic encapsulation from the vector's randomness.
    let (shared_secret, encapped_key) =
        K::encap_deterministic(&recipient_public_key, &hex_field(vector, "ikmE")).unwrap();
    assert_eq!(
        shared_secret.as_ref(),
        hex_field(vector, "shared_secret").as_slice(),
        "shared_secret mismatch"
    );
    let mut encapped_key_bytes = vec![0u8; K::ENCAPPED_KEY_SIZE];
    K::encapped_key_to_bytes(&mut encapped_key_bytes, &encapped_key).unwrap();
    assert_eq!(
        hex::encode(&encapped_key_bytes),
        vector["enc"].as_str().unwrap(),
        "enc mismatch"
    );

    // Recipient setup (the PQ vectors only exercise Base mode).
    let encapped_key_from_vector = K::encapped_key_from_bytes(&hex_field(vector, "enc")).unwrap();
    let mut recipient =
        crate::new_recipient::<K, D, A>(&Mode::Base, &recipient_secret_key, &encapped_key_from_vector, &info).unwrap();

    // Encryptions.
    for (i, encryption) in vector["encryptions"].as_array().unwrap().iter().enumerate() {
        let associated_data = hex_field(encryption, "aad");
        let ciphertext = hex_field(encryption, "ct");
        let plaintext = hex_field(encryption, "pt");
        let split = ciphertext.len() - A::TAG_SIZE;
        let (body, tag) = ciphertext.split_at(split);
        let mut buffer = body.to_vec();
        recipient
            .open_in_place(&mut buffer, &associated_data, tag)
            .unwrap_or_else(|err| panic!("encryption {i}: {err}"));
        assert_eq!(buffer, plaintext, "encryption {i} plaintext mismatch");
    }

    // Exported values.
    for export in vector["exports"].as_array().unwrap() {
        let exporter_context = hex_field(export, "exporter_context");
        let len = export["L"].as_u64().unwrap() as usize;
        let mut out = vec![0u8; len];
        recipient.export(&mut out, &exporter_context).unwrap();
        assert_eq!(
            hex::encode(&out),
            export["exported_value"].as_str().unwrap(),
            "exported value mismatch"
        );
    }
}

#[test]
fn hpke_pq_vectors() {
    let data: Value<'_> = json::from_str(include_str!("testdata/hpke-pq-test-vectors.json")).unwrap();
    let mut tested = 0usize;

    for vector in data.as_array().unwrap() {
        let kem_id = vector["kem_id"].as_u64().unwrap() as u16;
        let kdf_id = vector["kdf_id"].as_u64().unwrap() as u16;
        let aead_id = vector["aead_id"].as_u64().unwrap() as u16;

        // The PQ vectors exercise Base mode only.
        assert_eq!(vector["mode"].as_u64().unwrap(), 0);

        match (kem_id, kdf_id, aead_id) {
            (0x647a, 0x0001, 0x0003) => check_pq_vector::<MLKEM768X25519, HkdfSha256, ChaCha20Poly1305>(vector),
            (0x647a, 0x0011, 0x0003) => check_pq_vector::<MLKEM768X25519, Shake256, ChaCha20Poly1305>(vector),
            (0x0051, 0x0002, 0x0002) => check_pq_vector::<MLKEM1024P384, HkdfSha384, Aes256Gcm>(vector),
            _ => panic!("unexpected PQ vector kem/kdf/aead {kem_id:#06x}/{kdf_id:#06x}/{aead_id:#06x}"),
        }
        tested += 1;
    }

    assert_eq!(tested, 3, "expected 3 supported draft-ietf-hpke-pq-05 vectors");
}

#[test]
fn hpke_vectors() {
    let data: Value<'_> = json::from_str(include_str!("testdata/test-vectors.json")).unwrap();
    let mut tested = 0usize;

    for vector in data.as_array().unwrap() {
        let kem_id = vector["kem_id"].as_u64().unwrap() as u16;

        match kem_id {
            0x0012 => check_aead!(P521HkdfSha512, vector),
            0x0021 => check_aead!(X448HkdfSha512, vector),
            // P-256 (0x0010), P-384 (0x0011) and X25519 (0x0020) are not part
            // of the public KEM set; the MLS conformance suite implements
            // P-256 and X25519 locally and covers them with these vectors.
            0x0010 | 0x0011 | 0x0020 => continue,
            _ => panic!("unexpected kem_id {kem_id:#06x}"),
        }
        tested += 1;
    }

    assert_eq!(tested, 32, "expected 32 supported draft-ietf-hpke-hpke-05 vectors");
}

#[test]
fn roundtrip_all_suites() {
    fn roundtrip<K: Kem, D: crate::kdf::Kdf, A: crate::aead::Aead>() {
        let (recipient_secret_key, recipient_public_key) = K::generate_keypair().unwrap();
        let (encapped_key, mut sender) =
            crate::new_sender::<K, D, A>(&Mode::Base, &recipient_public_key, b"info").unwrap();
        let ciphertext = sender.seal(b"fronthand or backhand?", b"a gentleman's game").unwrap();

        let mut recipient =
            crate::new_recipient::<K, D, A>(&Mode::Base, &recipient_secret_key, &encapped_key, b"info").unwrap();
        let plaintext = recipient.open(&ciphertext, b"a gentleman's game").unwrap();
        assert_eq!(plaintext, b"fronthand or backhand?");

        // A second message must use the next sequence number.
        let ciphertext = sender.seal(b"second message", b"aad").unwrap();
        assert_eq!(recipient.open(&ciphertext, b"aad").unwrap(), b"second message");
    }

    roundtrip::<P521HkdfSha512, HkdfSha512, Aes256Gcm>();
    roundtrip::<P521HkdfSha512, HkdfSha512, ChaCha20Poly1305>();
    roundtrip::<X448HkdfSha512, HkdfSha512, Aes256Gcm>();
    roundtrip::<X448HkdfSha512, HkdfSha512, ChaCha20Poly1305>();
    roundtrip::<X448HkdfSha512, HkdfSha512, TestAes128Gcm>();
    roundtrip::<MLKEM768X25519, HkdfSha512, Aes256Gcm>();
    roundtrip::<MLKEM768X25519, HkdfSha512, ChaCha20Poly1305>();
    roundtrip::<MLKEM768X25519, Shake256, Aes256Gcm>();
    roundtrip::<MLKEM768X25519, Shake256, ChaCha20Poly1305>();
    roundtrip::<MLKEM1024P384, HkdfSha384, Aes256Gcm>();
    roundtrip::<MLKEM1024P384, HkdfSha384, ChaCha20Poly1305>();
    roundtrip::<MLKEM1024P384, Shake256, Aes256Gcm>();
    roundtrip::<MLKEM1024X448, HkdfSha384, Aes256Gcm>();
    roundtrip::<MLKEM1024X448, Shake256, ChaCha20Poly1305>();

    // AEGIS has a 32-byte nonce and a 32-byte tag. Cover two-stage and
    // single-stage KDFs, since the latter derives `Nk + Nn + Nh` bytes in one
    // call.
    roundtrip::<P521HkdfSha512, HkdfSha512, Aegis256>();
    roundtrip::<MLKEM768X25519, Shake256, Aegis256>();
    roundtrip::<MLKEM1024P384, HkdfSha384, Aegis256X2>();
    roundtrip::<MLKEM1024X448, Shake256, Aegis256X4>();
}

#[test]
fn aegis_aead_parameters() {
    fn check<A: Aead>(id: u16) {
        assert_eq!(A::HPKE_AEAD_ID, id);
        assert_eq!(<A as crypto::Aead>::KEY_SIZE, 32);
        assert_eq!(<A as crypto::Aead>::NONCE_SIZE, 32);
        assert_eq!(<A as crypto::Aead>::TAG_SIZE, 32);
        assert_eq!(A::MAX_PLAINTEXT_SIZE, (1u64 << 61) - 1);
        assert_eq!(A::MAX_CIPHERTEXT_SIZE, (1u64 << 61) - 1 + 32);
    }

    check::<Aegis256>(0xFF01);
    check::<Aegis256X2>(0xFF02);
    check::<Aegis256X4>(0xFF03);
}

#[test]
fn aegis_multiple_messages_and_tampering() {
    fn roundtrip<A: Aead>() {
        let (recipient_secret_key, recipient_public_key) = P521HkdfSha512::generate_keypair().unwrap();
        let (encapped_key, mut sender) =
            crate::new_sender::<P521HkdfSha512, HkdfSha512, A>(&Mode::Base, &recipient_public_key, b"info").unwrap();
        let mut recipient = crate::new_recipient::<P521HkdfSha512, HkdfSha512, A>(
            &Mode::Base,
            &recipient_secret_key,
            &encapped_key,
            b"info",
        )
        .unwrap();

        // Several messages exercise the sequence-number XOR in the 32-byte
        // nonce.
        for i in 0..4u8 {
            let plaintext = [i; 24];
            let ciphertext = sender.seal(&plaintext, b"aegis aad").unwrap();
            assert_eq!(ciphertext.len(), plaintext.len() + A::TAG_SIZE);
            assert_eq!(recipient.open(&ciphertext, b"aegis aad").unwrap(), plaintext);
        }

        // Empty plaintext and associated data are valid.
        let ciphertext = sender.seal(b"", b"").unwrap();
        assert_eq!(ciphertext.len(), A::TAG_SIZE);
        assert_eq!(recipient.open(&ciphertext, b"").unwrap(), b"");

        // A modified 256-bit tag is rejected.
        let mut ciphertext = sender.seal(b"secret", b"").unwrap();
        let last = ciphertext.len() - 1;
        ciphertext[last] ^= 0x01;
        assert_eq!(recipient.open(&ciphertext, b""), Err(HpkeError::OpenError));
    }

    roundtrip::<Aegis256>();
    roundtrip::<Aegis256X2>();
    roundtrip::<Aegis256X4>();
}

#[test]
fn mlkem1024_p384_constants_and_derivation() {
    assert_eq!(MLKEM1024P384::HPKE_KEM_ID, 0x0051);
    assert_eq!(MLKEM1024P384::SHARED_SECRET_SIZE, 32);
    assert_eq!(MLKEM1024P384::ENCAPPED_KEY_SIZE, 1665);
    assert_eq!(MLKEM1024P384::PUBLIC_KEY_SIZE, 1665);
    assert_eq!(MLKEM1024P384::SECRET_KEY_SIZE, 32);
    assert_eq!(MLKEM1024P384::RANDOMNESS_SIZE, 80);

    let input_keying_material = b"MLKEM1024-P384 derive key pair test";
    let (secret_key, public_key) = MLKEM1024P384::derive_keypair(input_keying_material).unwrap();

    // `derive_keypair` must use the registered KEM identifier in the SHAKE256
    // `LabeledDerive` suite id and then delegate to the composite KEM.
    let mut seed = [0u8; crypto::mlkem::MLKEM_1024_P384_SEED_SIZE];
    Shake256::labeled_derive(&mut seed, &[input_keying_material], b"KEM\x00\x51", b"DeriveKeyPair", &[]).unwrap();
    let (expected_secret_key, expected_public_key) =
        crypto::mlkem::MlKem1024P384SecretKey::generate_derand(&seed).unwrap();
    assert_eq!(secret_key.to_bytes(), expected_secret_key.to_bytes());
    assert_eq!(public_key, expected_public_key);

    let (secret_key_2, public_key_2) = MLKEM1024P384::derive_keypair(input_keying_material).unwrap();
    assert_eq!(secret_key.to_bytes(), secret_key_2.to_bytes());
    assert_eq!(public_key, public_key_2);

    let (secret_key_3, public_key_3) = MLKEM1024P384::derive_keypair(b"other input keying material").unwrap();
    assert_ne!(secret_key.to_bytes(), secret_key_3.to_bytes());
    assert_ne!(public_key, public_key_3);
}

#[test]
fn mlkem1024_p384_encapsulation_roundtrips() {
    let (secret_key, public_key) = MLKEM1024P384::generate_keypair().unwrap();

    let (shared_secret, encapped_key) = MLKEM1024P384::encap(&public_key).unwrap();
    assert_eq!(
        MLKEM1024P384::decap(&encapped_key, &secret_key).unwrap().as_ref(),
        shared_secret.as_ref()
    );

    let randomness = [0x5au8; crypto::mlkem::MLKEM_1024_P384_ENCAPS_RANDOMNESS_SIZE];
    let (shared_secret, encapped_key) = MLKEM1024P384::encap_deterministic(&public_key, &randomness).unwrap();
    let (expected_shared_secret, expected_encapped_key) = public_key.encapsulate_derand(&randomness).unwrap();
    assert_eq!(shared_secret.as_ref(), &expected_shared_secret);
    assert_eq!(encapped_key, expected_encapped_key);
    assert_eq!(
        MLKEM1024P384::decap(&encapped_key, &secret_key).unwrap().as_ref(),
        shared_secret.as_ref()
    );

    assert_eq!(
        MLKEM1024P384::encap_deterministic(&public_key, &[0u8; 79]).err(),
        Some(HpkeError::DeserializeError)
    );

    let (ephemeral_secret_key, _) = MLKEM1024P384::generate_keypair().unwrap();
    let (shared_secret, encapped_key) =
        MLKEM1024P384::encap_with_ephemeral(&ephemeral_secret_key, &public_key).unwrap();
    let (shared_secret_2, encapped_key_2) =
        MLKEM1024P384::encap_with_ephemeral(&ephemeral_secret_key, &public_key).unwrap();
    assert_eq!(shared_secret.as_ref(), shared_secret_2.as_ref());
    assert_eq!(encapped_key, encapped_key_2);
}

#[test]
fn mlkem1024_p384_rejects_invalid_encodings() {
    let (secret_key, public_key) = MLKEM1024P384::generate_keypair().unwrap();

    let mut public_key_bytes = vec![0u8; MLKEM1024P384::PUBLIC_KEY_SIZE];
    MLKEM1024P384::public_key_to_bytes(&mut public_key_bytes, &public_key).unwrap();
    assert!(matches!(
        MLKEM1024P384::public_key_from_bytes(&public_key_bytes[..1664]),
        Err(HpkeError::DeserializeError)
    ));
    assert!(matches!(
        MLKEM1024P384::public_key_to_bytes(&mut [0u8; 1664], &public_key),
        Err(HpkeError::DeserializeError)
    ));

    let mut secret_key_bytes = [0u8; MLKEM1024P384::SECRET_KEY_SIZE];
    MLKEM1024P384::secret_key_to_bytes(&mut secret_key_bytes, &secret_key).unwrap();
    assert!(matches!(
        MLKEM1024P384::secret_key_from_bytes(&secret_key_bytes[..31]),
        Err(HpkeError::DeserializeError)
    ));

    assert!(matches!(
        MLKEM1024P384::encapped_key_from_bytes(&[0u8; 1664]),
        Err(HpkeError::DeserializeError)
    ));

    // The P-384 public-key component is validated when parsing.
    let mut invalid_public_key = public_key_bytes;
    invalid_public_key[crypto::mlkem::PUBLIC_KEY_SIZE_1024] = 0x02;
    assert!(matches!(
        MLKEM1024P384::public_key_from_bytes(&invalid_public_key),
        Err(HpkeError::DeserializeError)
    ));

    // An invalid P-384 ciphertext component is rejected during decapsulation.
    let (_, mut encapped_key) = MLKEM1024P384::encap(&public_key).unwrap();
    encapped_key[crypto::mlkem::CIPHERTEXT_SIZE_1024] = 0x02;
    assert!(matches!(
        MLKEM1024P384::decap(&encapped_key, &secret_key),
        Err(HpkeError::DecapError)
    ));
}

#[test]
fn mlkem1024_x448_constants_and_derivation() {
    assert_eq!(MLKEM1024X448::HPKE_KEM_ID, 0xFF02);
    assert_eq!(MLKEM1024X448::SHARED_SECRET_SIZE, 32);
    assert_eq!(MLKEM1024X448::ENCAPPED_KEY_SIZE, 1624);
    assert_eq!(MLKEM1024X448::PUBLIC_KEY_SIZE, 1624);
    assert_eq!(MLKEM1024X448::SECRET_KEY_SIZE, 32);
    assert_eq!(MLKEM1024X448::RANDOMNESS_SIZE, 88);

    let input_keying_material = b"MLKEM1024-X448 derive key pair test";
    let (secret_key, public_key) = MLKEM1024X448::derive_keypair(input_keying_material).unwrap();

    let mut seed = [0u8; crypto::mlkem::MLKEM_1024_X448_SEED_SIZE];
    Shake256::labeled_derive(&mut seed, &[input_keying_material], b"KEM\xff\x02", b"DeriveKeyPair", &[]).unwrap();
    let (expected_secret_key, expected_public_key) = crypto::mlkem::MlKem1024X448SecretKey::generate_derand(&seed);
    assert_eq!(secret_key.to_bytes(), expected_secret_key.to_bytes());
    assert_eq!(public_key, expected_public_key);

    let (secret_key_2, public_key_2) = MLKEM1024X448::derive_keypair(input_keying_material).unwrap();
    assert_eq!(secret_key.to_bytes(), secret_key_2.to_bytes());
    assert_eq!(public_key, public_key_2);

    let (secret_key_3, public_key_3) = MLKEM1024X448::derive_keypair(b"other input keying material").unwrap();
    assert_ne!(secret_key.to_bytes(), secret_key_3.to_bytes());
    assert_ne!(public_key, public_key_3);
}

#[test]
fn mlkem1024_x448_encapsulation_roundtrips() {
    let (secret_key, public_key) = MLKEM1024X448::generate_keypair().unwrap();

    let (shared_secret, encapped_key) = MLKEM1024X448::encap(&public_key).unwrap();
    assert_eq!(
        MLKEM1024X448::decap(&encapped_key, &secret_key).unwrap().as_ref(),
        shared_secret.as_ref()
    );

    let randomness = [0x5au8; crypto::mlkem::MLKEM_1024_X448_ENCAPS_RANDOMNESS_SIZE];
    let (shared_secret, encapped_key) = MLKEM1024X448::encap_deterministic(&public_key, &randomness).unwrap();
    let (expected_shared_secret, expected_encapped_key) = public_key.encapsulate_derand(&randomness).unwrap();
    assert_eq!(shared_secret.as_ref(), &expected_shared_secret);
    assert_eq!(encapped_key, expected_encapped_key);
    assert_eq!(
        MLKEM1024X448::decap(&encapped_key, &secret_key).unwrap().as_ref(),
        shared_secret.as_ref()
    );

    assert_eq!(
        MLKEM1024X448::encap_deterministic(&public_key, &[0u8; 87]).err(),
        Some(HpkeError::DeserializeError)
    );

    let (ephemeral_secret_key, _) = MLKEM1024X448::generate_keypair().unwrap();
    let (shared_secret, encapped_key) =
        MLKEM1024X448::encap_with_ephemeral(&ephemeral_secret_key, &public_key).unwrap();
    let (shared_secret_2, encapped_key_2) =
        MLKEM1024X448::encap_with_ephemeral(&ephemeral_secret_key, &public_key).unwrap();
    assert_eq!(shared_secret.as_ref(), shared_secret_2.as_ref());
    assert_eq!(encapped_key, encapped_key_2);
}

#[test]
fn mlkem1024_x448_rejects_invalid_encodings() {
    let (secret_key, public_key) = MLKEM1024X448::generate_keypair().unwrap();

    let mut public_key_bytes = vec![0u8; MLKEM1024X448::PUBLIC_KEY_SIZE];
    MLKEM1024X448::public_key_to_bytes(&mut public_key_bytes, &public_key).unwrap();
    assert!(matches!(
        MLKEM1024X448::public_key_from_bytes(&public_key_bytes[..1623]),
        Err(HpkeError::DeserializeError)
    ));
    assert!(matches!(
        MLKEM1024X448::public_key_to_bytes(&mut [0u8; 1623], &public_key),
        Err(HpkeError::DeserializeError)
    ));

    let mut secret_key_bytes = [0u8; MLKEM1024X448::SECRET_KEY_SIZE];
    MLKEM1024X448::secret_key_to_bytes(&mut secret_key_bytes, &secret_key).unwrap();
    assert!(matches!(
        MLKEM1024X448::secret_key_from_bytes(&secret_key_bytes[..31]),
        Err(HpkeError::DeserializeError)
    ));

    assert!(matches!(
        MLKEM1024X448::encapped_key_from_bytes(&[0u8; 1623]),
        Err(HpkeError::DeserializeError)
    ));

    let mut invalid_public_key = public_key_bytes;
    invalid_public_key[crypto::mlkem::PUBLIC_KEY_SIZE_1024..].fill(0);
    assert!(matches!(
        MLKEM1024X448::public_key_from_bytes(&invalid_public_key),
        Err(HpkeError::DeserializeError)
    ));

    let (_, mut encapped_key) = MLKEM1024X448::encap(&public_key).unwrap();
    encapped_key[crypto::mlkem::CIPHERTEXT_SIZE_1024..].fill(0);
    assert!(matches!(
        MLKEM1024X448::decap(&encapped_key, &secret_key),
        Err(HpkeError::DecapError)
    ));
}

#[test]
fn roundtrip_pre_shared_key_mode() {
    let (recipient_secret_key, recipient_public_key) = P521HkdfSha512::generate_keypair().unwrap();
    let pre_shared_key = [0x11u8; 32];
    let pre_shared_key_id = b"psk id";

    let (encapped_key, mut sender) = crate::new_sender::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(
        &Mode::PreSharedKey {
            pre_shared_key: &pre_shared_key,
            pre_shared_key_id,
        },
        &recipient_public_key,
        b"info",
    )
    .unwrap();
    let ciphertext = sender.seal(b"psk message", b"").unwrap();

    let mut recipient = crate::new_recipient::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(
        &Mode::PreSharedKey {
            pre_shared_key: &pre_shared_key,
            pre_shared_key_id,
        },
        &recipient_secret_key,
        &encapped_key,
        b"info",
    )
    .unwrap();
    assert_eq!(recipient.open(&ciphertext, b"").unwrap(), b"psk message");

    // A different pre-shared key must not authenticate.
    let wrong_pre_shared_key = [0x22u8; 32];
    let mut recipient = crate::new_recipient::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(
        &Mode::PreSharedKey {
            pre_shared_key: &wrong_pre_shared_key,
            pre_shared_key_id,
        },
        &recipient_secret_key,
        &encapped_key,
        b"info",
    )
    .unwrap();
    assert_eq!(recipient.open(&ciphertext, b""), Err(HpkeError::OpenError));
}

#[test]
fn empty_pre_shared_key_inputs_are_rejected() {
    let (_, recipient_public_key) = P521HkdfSha512::generate_keypair().unwrap();

    // Empty pre-shared key.
    let err = crate::new_sender::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(
        &Mode::PreSharedKey {
            pre_shared_key: &[],
            pre_shared_key_id: b"id",
        },
        &recipient_public_key,
        b"",
    )
    .err()
    .unwrap();
    assert_eq!(err, HpkeError::ValidationError);

    // Empty pre-shared key identifier.
    let err = crate::new_sender::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(
        &Mode::PreSharedKey {
            pre_shared_key: &[0x11u8; 32],
            pre_shared_key_id: &[],
        },
        &recipient_public_key,
        b"",
    )
    .err()
    .unwrap();
    assert_eq!(err, HpkeError::ValidationError);
}

/// Test-only AES-128-GCM, used to check the Appendix C and Appendix D vectors,
/// which are defined for `aead_id` `0x0001`. The library itself ships only
/// 256-bit AEADs; this type exists solely so the spec's vectors stay checkable.
struct TestAes128Gcm(crypto::aes::Aes128Gcm);

impl crypto::Aead for TestAes128Gcm {
    const KEY_SIZE: usize = <crypto::aes::Aes128Gcm as crypto::Aead>::KEY_SIZE;
    const TAG_SIZE: usize = <crypto::aes::Aes128Gcm as crypto::Aead>::TAG_SIZE;
    const NONCE_SIZE: usize = <crypto::aes::Aes128Gcm as crypto::Aead>::NONCE_SIZE;

    fn encrypt_in_place(
        &self,
        in_out: &mut [u8],
        nonce: &[u8],
        associated_data: &[u8],
    ) -> Result<crypto::Hash, crypto::AeadError> {
        return crypto::Aead::encrypt_in_place(&self.0, in_out, nonce, associated_data);
    }

    fn decrypt_in_place(
        &self,
        in_out: &mut [u8],
        nonce: &[u8],
        associated_data: &[u8],
        tag: &[u8],
    ) -> Result<(), crypto::AeadError> {
        return crypto::Aead::decrypt_in_place(&self.0, in_out, nonce, associated_data, tag);
    }
}

impl Aead for TestAes128Gcm {
    const HPKE_AEAD_ID: u16 = 0x0001;
    const MAX_PLAINTEXT_SIZE: u64 = (1u64 << 36) - 31;
    const MAX_CIPHERTEXT_SIZE: u64 = (1u64 << 36) - 15;

    fn new(key: &[u8]) -> Result<Self, HpkeError> {
        let key: &[u8; 16] = key.try_into().map_err(|_| HpkeError::InvalidKey)?;
        return Ok(TestAes128Gcm(crypto::aes::Aes128Gcm::new(key)));
    }
}

/// A test-only AEAD with very small `P_MAX`/`C_MAX`, so the message length
/// limits can be exercised without allocating gigabytes.
struct LengthLimitedAead(Aes256Gcm);

impl crypto::Aead for LengthLimitedAead {
    const KEY_SIZE: usize = <Aes256Gcm as crypto::Aead>::KEY_SIZE;
    const TAG_SIZE: usize = <Aes256Gcm as crypto::Aead>::TAG_SIZE;
    const NONCE_SIZE: usize = <Aes256Gcm as crypto::Aead>::NONCE_SIZE;

    fn encrypt_in_place(
        &self,
        in_out: &mut [u8],
        nonce: &[u8],
        associated_data: &[u8],
    ) -> Result<crypto::Hash, crypto::AeadError> {
        return crypto::Aead::encrypt_in_place(&self.0, in_out, nonce, associated_data);
    }

    fn decrypt_in_place(
        &self,
        in_out: &mut [u8],
        nonce: &[u8],
        associated_data: &[u8],
        tag: &[u8],
    ) -> Result<(), crypto::AeadError> {
        return crypto::Aead::decrypt_in_place(&self.0, in_out, nonce, associated_data, tag);
    }
}

impl Aead for LengthLimitedAead {
    const HPKE_AEAD_ID: u16 = 0x0002;
    const MAX_PLAINTEXT_SIZE: u64 = 8;
    const MAX_CIPHERTEXT_SIZE: u64 = 8 + <Aes256Gcm as crypto::Aead>::TAG_SIZE as u64;

    fn new(key: &[u8]) -> Result<Self, HpkeError> {
        return <Aes256Gcm as Aead>::new(key).map(LengthLimitedAead);
    }
}

#[test]
fn plaintext_and_ciphertext_length_limits() {
    let (recipient_secret_key, recipient_public_key) = P521HkdfSha512::generate_keypair().unwrap();
    let (encapped_key, mut sender) =
        crate::new_sender::<P521HkdfSha512, HkdfSha512, LengthLimitedAead>(&Mode::Base, &recipient_public_key, b"")
            .unwrap();

    // At the limit: accepted.
    assert!(sender.seal(&[0u8; 8], b"").is_ok());
    // Over the limit: rejected before encryption.
    assert_eq!(sender.seal(&[0u8; 9], b""), Err(HpkeError::MessageLimitReached));

    let mut recipient = crate::new_recipient::<P521HkdfSha512, HkdfSha512, LengthLimitedAead>(
        &Mode::Base,
        &recipient_secret_key,
        &encapped_key,
        b"",
    )
    .unwrap();
    // `C_MAX` is 8 + tag; a larger ciphertext is rejected before decryption.
    let oversized = vec![0u8; 8 + <Aes256Gcm as crypto::Aead>::TAG_SIZE + 1];
    assert_eq!(recipient.open(&oversized, b""), Err(HpkeError::MessageLimitReached));
}

#[test]
fn export_only_suite() {
    let (recipient_secret_key, recipient_public_key) = P521HkdfSha512::generate_keypair().unwrap();
    let (encapped_key, sender) =
        crate::new_sender::<P521HkdfSha512, HkdfSha512, ExportOnly>(&Mode::Base, &recipient_public_key, b"info")
            .unwrap();

    let mut sent = [0u8; 64];
    sender.export(&mut sent, b"exporter context").unwrap();

    let recipient = crate::new_recipient::<P521HkdfSha512, HkdfSha512, ExportOnly>(
        &Mode::Base,
        &recipient_secret_key,
        &encapped_key,
        b"info",
    )
    .unwrap();
    let mut received = [0u8; 64];
    recipient.export(&mut received, b"exporter context").unwrap();
    assert_eq!(sent, received);

    // Different exporter contexts produce different outputs.
    let mut other = [0u8; 64];
    recipient.export(&mut other, b"other context").unwrap();
    assert_ne!(sent, other);

    // Sealing and opening are not supported by the Export-Only pseudo-AEAD and
    // return an error rather than panicking.
    let mut sender = sender;
    assert_eq!(sender.seal(b"message", b""), Err(HpkeError::NotSupported));
    let mut recipient = recipient;
    assert_eq!(recipient.open(&[0u8; 32], b""), Err(HpkeError::NotSupported));
}

#[test]
fn export_output_too_long() {
    let (recipient_secret_key, recipient_public_key) = P521HkdfSha512::generate_keypair().unwrap();
    let (encapped_key, sender) =
        crate::new_sender::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(&Mode::Base, &recipient_public_key, b"").unwrap();
    let recipient = crate::new_recipient::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(
        &Mode::Base,
        &recipient_secret_key,
        &encapped_key,
        b"",
    )
    .unwrap();

    // HKDF-SHA512 can produce at most 255 * 64 bytes.
    let mut out = vec![0u8; 255 * 64 + 1];
    assert_eq!(sender.export(&mut out, b""), Err(HpkeError::KdfOutputTooLong));
    assert_eq!(recipient.export(&mut out, b""), Err(HpkeError::KdfOutputTooLong));
}

#[test]
fn tampered_ciphertext_is_rejected() {
    let (recipient_secret_key, recipient_public_key) = P521HkdfSha512::generate_keypair().unwrap();
    let (encapped_key, mut sender) =
        crate::new_sender::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(&Mode::Base, &recipient_public_key, b"").unwrap();
    let mut ciphertext = sender.seal(b"secret", b"").unwrap();

    let last = ciphertext.len() - 1;
    ciphertext[last] ^= 0x01;

    let mut recipient = crate::new_recipient::<P521HkdfSha512, HkdfSha512, Aes256Gcm>(
        &Mode::Base,
        &recipient_secret_key,
        &encapped_key,
        b"",
    )
    .unwrap();
    assert_eq!(recipient.open(&ciphertext, b""), Err(HpkeError::OpenError));
}

#[test]
fn key_serialization_roundtrips() {
    fn roundtrip<K: Kem>() {
        let (secret_key, public_key) = K::generate_keypair().unwrap();

        let mut public_key_bytes = vec![0u8; K::PUBLIC_KEY_SIZE];
        K::public_key_to_bytes(&mut public_key_bytes, &public_key).unwrap();
        let deserialized_public_key = K::public_key_from_bytes(&public_key_bytes).unwrap();

        let mut secret_key_bytes = vec![0u8; K::SECRET_KEY_SIZE];
        K::secret_key_to_bytes(&mut secret_key_bytes, &secret_key).unwrap();
        let deserialized_secret_key = K::secret_key_from_bytes(&secret_key_bytes).unwrap();

        // Serializing a deserialized key reproduces the original bytes.
        let mut reencoded_secret_key = vec![0u8; K::SECRET_KEY_SIZE];
        K::secret_key_to_bytes(&mut reencoded_secret_key, &deserialized_secret_key).unwrap();
        assert_eq!(secret_key_bytes, reencoded_secret_key);

        // The public key derived from both secret keys must match the serialized
        // public key.
        let mut derived_public_key_bytes = vec![0u8; K::PUBLIC_KEY_SIZE];
        K::public_key_to_bytes(&mut derived_public_key_bytes, &K::derive_public_key(&deserialized_secret_key)).unwrap();
        assert_eq!(public_key_bytes, derived_public_key_bytes);
        assert_eq!(
            {
                let mut reencoded_public_key = vec![0u8; K::PUBLIC_KEY_SIZE];
                K::public_key_to_bytes(&mut reencoded_public_key, &deserialized_public_key).unwrap();
                reencoded_public_key
            },
            public_key_bytes
        );
    }

    roundtrip::<P521HkdfSha512>();
    roundtrip::<X448HkdfSha512>();
    roundtrip::<MLKEM768X25519>();
    roundtrip::<MLKEM1024P384>();
    roundtrip::<MLKEM1024X448>();
}

#[test]
fn x448_kem_parameters_and_edge_cases() {
    assert_eq!(X448HkdfSha512::HPKE_KEM_ID, 0x0021);
    assert_eq!(X448HkdfSha512::SECRET_KEY_SIZE, 56);
    assert_eq!(X448HkdfSha512::PUBLIC_KEY_SIZE, 56);
    assert_eq!(X448HkdfSha512::ENCAPPED_KEY_SIZE, 56);
    assert_eq!(X448HkdfSha512::SHARED_SECRET_SIZE, 64);

    // DeriveKeyPair is deterministic: same IKM, same key pair.
    let ikm = [0x42u8; 56];
    let (first_secret, first_public) = X448HkdfSha512::derive_keypair(&ikm).unwrap();
    let (second_secret, second_public) = X448HkdfSha512::derive_keypair(&ikm).unwrap();
    assert_eq!(
        secret_key_hex::<X448HkdfSha512>(&first_secret),
        secret_key_hex::<X448HkdfSha512>(&second_secret)
    );
    assert_eq!(
        public_key_hex::<X448HkdfSha512>(&first_public),
        public_key_hex::<X448HkdfSha512>(&second_public)
    );

    // Wrong-length encodings are rejected rather than silently truncated.
    assert!(X448HkdfSha512::public_key_from_bytes(&[0u8; 55]).is_err());
    assert!(X448HkdfSha512::public_key_from_bytes(&[0u8; 57]).is_err());
    assert!(X448HkdfSha512::secret_key_from_bytes(&[0u8; 55]).is_err());
    assert!(X448HkdfSha512::encapped_key_from_bytes(&[0u8; 57]).is_err());

    // The all-zero u-coordinate is a low-order point: the Diffie-Hellman
    // output is all zeros and must be rejected in both directions.
    let low_order = X448HkdfSha512::public_key_from_bytes(&[0u8; 56]).unwrap();
    assert!(matches!(
        X448HkdfSha512::encap_with_ephemeral(&first_secret, &low_order),
        Err(HpkeError::EncapError)
    ));
    assert!(matches!(
        X448HkdfSha512::decap(&low_order, &first_secret),
        Err(HpkeError::DecapError)
    ));
}

#[test]
fn kdf_labeled_derivations() {
    let suite_id = b"HPKE\x00\x10\x00\x03\x00\x02";

    // `labeled_extract` is deterministic and returns exactly `OUTPUT_SIZE`
    // bytes.
    let pseudorandom_key = HkdfSha512::labeled_extract(b"", suite_id, b"label", b"ikm");
    let pseudorandom_key2 = HkdfSha512::labeled_extract(b"", suite_id, b"label", b"ikm");
    assert_eq!(pseudorandom_key.as_ref(), pseudorandom_key2.as_ref());
    assert_eq!(pseudorandom_key.len(), HkdfSha512::OUTPUT_SIZE);

    // `labeled_expand` writes exactly `out.len()` bytes and is deterministic.
    let mut a = [0u8; 40];
    let mut b = [0u8; 40];
    HkdfSha512::labeled_expand(&mut a, &pseudorandom_key, suite_id, b"label", b"info").unwrap();
    HkdfSha512::labeled_expand(&mut b, &pseudorandom_key, suite_id, b"label", b"info").unwrap();
    assert_eq!(a, b);
    assert_ne!(a, [0u8; 40]);

    // Output larger than 255 * OUTPUT_SIZE is rejected.
    let mut too_long = vec![0u8; 255 * 64 + 1];
    assert_eq!(
        HkdfSha512::labeled_expand(&mut too_long, &pseudorandom_key, suite_id, b"label", b"info"),
        Err(HpkeError::KdfOutputTooLong)
    );

    // A pseudorandom key that is not exactly OUTPUT_SIZE bytes is rejected.
    let mut out = [0u8; 32];
    assert_eq!(
        HkdfSha512::labeled_expand(&mut out, b"short pseudorandom key", suite_id, b"label", b"info"),
        Err(HpkeError::InvalidPseudorandomKey)
    );
    let long_pseudorandom_key = [0u8; 65];
    assert_eq!(
        HkdfSha512::labeled_expand(&mut out, &long_pseudorandom_key, suite_id, b"label", b"info"),
        Err(HpkeError::InvalidPseudorandomKey)
    );
}

#[test]
fn shake256_labeled_derive() {
    let suite_id = b"HPKE\x64\x7a\x00\x11\x00\x03";

    // Deterministic, non-degenerate output of the requested length.
    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    Shake256::labeled_derive(&mut a, &[b"ikm"], suite_id, b"label", &[b"info"]).unwrap();
    Shake256::labeled_derive(&mut b, &[b"ikm"], suite_id, b"label", &[b"info"]).unwrap();
    assert_eq!(a, b);
    assert_ne!(a, [0u8; 32]);

    // Splitting an input across parts matches the concatenation.
    let mut c = [0u8; 32];
    Shake256::labeled_derive(&mut c, &[b"i", b"km"], suite_id, b"label", &[b"info"]).unwrap();
    assert_eq!(a, c);

    // A different label, suite id or context changes the output.
    let mut d = [0u8; 32];
    Shake256::labeled_derive(&mut d, &[b"ikm"], suite_id, b"other", &[b"info"]).unwrap();
    assert_ne!(a, d);

    // Output larger than 2^16 - 1 bytes is rejected.
    let mut too_long = vec![0u8; 1 << 16];
    assert_eq!(
        Shake256::labeled_derive(&mut too_long, &[b"ikm"], suite_id, b"label", &[]),
        Err(HpkeError::KdfOutputTooLong)
    );
}

#[test]
fn shake256_export_output_too_long() {
    let (recipient_secret_key, recipient_public_key) = MLKEM768X25519::generate_keypair().unwrap();
    let (encapped_key, sender) =
        crate::new_sender::<MLKEM768X25519, Shake256, Aes256Gcm>(&Mode::Base, &recipient_public_key, b"").unwrap();
    let recipient = crate::new_recipient::<MLKEM768X25519, Shake256, Aes256Gcm>(
        &Mode::Base,
        &recipient_secret_key,
        &encapped_key,
        b"",
    )
    .unwrap();

    // A single-stage KDF can produce at most 2^16 - 1 bytes.
    let mut out = vec![0u8; 1 << 16];
    assert_eq!(sender.export(&mut out, b""), Err(HpkeError::KdfOutputTooLong));
    assert_eq!(recipient.export(&mut out, b""), Err(HpkeError::KdfOutputTooLong));
}
