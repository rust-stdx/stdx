//! Allocation regression tests for the post-quantum primitives.
//!
//! ML-KEM and ML-DSA are pure stack algorithms: key generation, encapsulation,
//! decapsulation, signing and verification must never touch the heap. Counting
//! comes from `alloc_counter`, which attributes allocations to the current
//! thread, so these assertions are not perturbed by parallel tests.

use alloc_counter::measure;
use crypto::{
    Hasher,
    curve448::{ed448, x448},
    mldsa::{
        MlDsa44Ed25519Sha512SecretKey, MlDsa44SecretKey, MlDsa65Ed25519Sha512SecretKey, MlDsa65SecretKey,
        MlDsa87EcdsaP384Sha512MessageRepresentative, MlDsa87EcdsaP384Sha512SecretKey, MlDsa87EcdsaP384Sha512Signature,
        MlDsa87EcdsaP521Sha512MessageRepresentative, MlDsa87EcdsaP521Sha512SecretKey, MlDsa87EcdsaP521Sha512Signature,
        MlDsa87Ed448Shake256MessageRepresentative, MlDsa87Ed448Shake256SecretKey, MlDsa87Ed448Shake256Signature,
        MlDsa87SecretKey,
    },
    mlkem::{SecretKey768, SecretKey1024},
    p384, p521,
};

/// Runs `f` and asserts it performed no allocations.
fn assert_no_alloc<R>(name: &str, f: impl FnOnce() -> R) {
    let (_value, counts) = measure(f);
    assert_eq!(
        counts.calls, 0,
        "{name} allocated {} time(s) / {} byte(s)",
        counts.calls, counts.bytes
    );
}

#[test]
fn curve448_does_not_allocate() {
    let seed = [0x5au8; 57];
    let key = ed448::SecretKey::from_bytes(&seed);
    let public_key = key.public_key();
    let message = vec![0xa5u8; 10_000];
    let signature = key.sign(&message);
    let x_key = x448::SecretKey::from_bytes(&[0x33u8; 56]);
    let x_public = x_key.public_key();

    // Warm up the lazily initialized base table.
    let _ = ed448::SecretKey::from_bytes(&seed).sign(b"warmup");

    assert_no_alloc("ed448 keygen", || ed448::SecretKey::from_bytes(&seed));
    assert_no_alloc("ed448 sign", || key.sign(&message));
    assert_no_alloc("ed448 verify", || public_key.verify(&message, &signature));
    assert_no_alloc("ed448 verify invalid", || public_key.verify(&message, &[0u8; 114]));
    assert_no_alloc("ed448 parse public", || ed448::PublicKey::from_bytes(&public_key.to_bytes()));
    assert_no_alloc("ed448 parse invalid public", || ed448::PublicKey::from_bytes(&[0u8; 57]));
    assert_no_alloc("ed448 parse bad length", || ed448::SecretKey::try_from(&[0u8; 3][..]));
    assert_no_alloc("ed448 context too long sign", || key.sign_with_context(b"m", &[0u8; 300]));
    assert_no_alloc("ed448 context too long verify", || {
        public_key.verify_with_context(b"m", &signature, &[0u8; 300])
    });
    assert_no_alloc("x448 keygen", || x448::SecretKey::from_bytes(&[0x33u8; 56]));
    assert_no_alloc("x448 ecdh", || x_key.ecdh(&x_public));
    assert_no_alloc("x448 ecdh low order", || x_key.ecdh(&x448::PublicKey::from_bytes(&[0u8; 56])));
    assert_no_alloc("x448 parse bad length", || x448::PublicKey::try_from(&[0u8; 3][..]));
}

#[test]
fn ml_kem_does_not_allocate() {
    let (sk768, pk768) = SecretKey768::generate_derand(&[7u8; 64]);
    let (ss768, ct768) = pk768.encapsulate_derand(&[9u8; 32]);
    assert_eq!(sk768.decapsulate(&ct768).unwrap(), ss768);

    assert_no_alloc("ml-kem-768 keygen", || SecretKey768::generate_derand(&[7u8; 64]));
    assert_no_alloc("ml-kem-768 encapsulate", || pk768.encapsulate_derand(&[9u8; 32]));
    assert_no_alloc("ml-kem-768 decapsulate", || sk768.decapsulate(&ct768));

    let (sk1024, pk1024) = SecretKey1024::generate_derand(&[7u8; 64]);
    let (ss1024, ct1024) = pk1024.encapsulate_derand(&[9u8; 32]);
    assert_eq!(sk1024.decapsulate(&ct1024).unwrap(), ss1024);

    assert_no_alloc("ml-kem-1024 keygen", || SecretKey1024::generate_derand(&[7u8; 64]));
    assert_no_alloc("ml-kem-1024 encapsulate", || pk1024.encapsulate_derand(&[9u8; 32]));
    assert_no_alloc("ml-kem-1024 decapsulate", || sk1024.decapsulate(&ct1024));
}

#[test]
fn ml_dsa_does_not_allocate() {
    let seed = [3u8; 32];
    let rnd = [1u8; 32];
    let msg = b"allocation regression";

    let k44 = MlDsa44SecretKey::new(&seed);
    let sig44 = k44.sign_derand(msg, b"", &rnd).unwrap();
    assert!(k44.public_key().verify(msg, &sig44, b"").is_ok());
    assert_no_alloc("ml-dsa-44 keygen", || MlDsa44SecretKey::new(&seed));
    assert_no_alloc("ml-dsa-44 sign", || k44.sign_derand(msg, b"", &rnd));
    assert_no_alloc("ml-dsa-44 verify", || k44.public_key().verify(msg, &sig44, b""));

    let k65 = MlDsa65SecretKey::new(&seed);
    let sig65 = k65.sign_derand(msg, b"", &rnd).unwrap();
    assert!(k65.public_key().verify(msg, &sig65, b"").is_ok());
    assert_no_alloc("ml-dsa-65 keygen", || MlDsa65SecretKey::new(&seed));
    assert_no_alloc("ml-dsa-65 sign", || k65.sign_derand(msg, b"", &rnd));
    assert_no_alloc("ml-dsa-65 verify", || k65.public_key().verify(msg, &sig65, b""));

    let k87 = MlDsa87SecretKey::new(&seed);
    let sig87 = k87.sign_derand(msg, b"", &rnd).unwrap();
    assert!(k87.public_key().verify(msg, &sig87, b"").is_ok());
    assert_no_alloc("ml-dsa-87 keygen", || MlDsa87SecretKey::new(&seed));
    assert_no_alloc("ml-dsa-87 sign", || k87.sign_derand(msg, b"", &rnd));
    assert_no_alloc("ml-dsa-87 verify", || k87.public_key().verify(msg, &sig87, b""));
}

#[test]
fn mldsa44_ed25519_does_not_allocate() {
    let seed = [3u8; 64];
    let rnd = [1u8; 32];
    let msg = b"composite allocation regression";

    let key = MlDsa44Ed25519Sha512SecretKey::new(&seed);
    let public_key = key.public_key();
    let signature = key.sign_derand(msg, b"ctx", &rnd).unwrap();
    assert!(public_key.verify(msg, &signature, b"ctx").is_ok());

    assert_no_alloc("mldsa44-ed25519 keygen", || MlDsa44Ed25519Sha512SecretKey::new(&seed));
    assert_no_alloc("mldsa44-ed25519 sign", || key.sign_derand(msg, b"ctx", &rnd));
    assert_no_alloc("mldsa44-ed25519 verify", || public_key.verify(msg, &signature, b"ctx"));

    let ctx = [0u8; 256];
    assert_no_alloc("mldsa44-ed25519 sign context too long", || key.sign_derand(msg, &ctx, &rnd));
    assert_no_alloc("mldsa44-ed25519 verify context too long", || {
        public_key.verify(msg, &signature, &ctx)
    });

    let mut bad_signature = signature;
    bad_signature[0] ^= 1;
    assert_no_alloc("mldsa44-ed25519 verify reject", || {
        public_key.verify(msg, &bad_signature, b"ctx")
    });
}

#[test]
fn mldsa65_ed25519_does_not_allocate() {
    let seed = [3u8; 64];
    let rnd = [1u8; 32];
    let msg = b"composite allocation regression";

    let key = MlDsa65Ed25519Sha512SecretKey::new(&seed);
    let public_key = key.public_key();
    let signature = key.sign_derand(msg, b"ctx", &rnd).unwrap();
    assert!(public_key.verify(msg, &signature, b"ctx").is_ok());

    assert_no_alloc("mldsa65-ed25519 keygen", || MlDsa65Ed25519Sha512SecretKey::new(&seed));
    assert_no_alloc("mldsa65-ed25519 sign", || key.sign_derand(msg, b"ctx", &rnd));
    assert_no_alloc("mldsa65-ed25519 verify", || public_key.verify(msg, &signature, b"ctx"));

    let ctx = [0u8; 256];
    assert_no_alloc("mldsa65-ed25519 sign context too long", || key.sign_derand(msg, &ctx, &rnd));
    assert_no_alloc("mldsa65-ed25519 verify context too long", || {
        public_key.verify(msg, &signature, &ctx)
    });

    let mut bad_signature = signature;
    bad_signature[0] ^= 1;
    assert_no_alloc("mldsa65-ed25519 verify reject", || {
        public_key.verify(msg, &bad_signature, b"ctx")
    });
}

#[test]
fn mldsa87_ed448_shake256_does_not_allocate() {
    let seed = [3u8; MlDsa87Ed448Shake256SecretKey::SIZE];
    let rnd = [1u8; 32];
    let ctx = b"ctx";
    let msg = vec![0x5au8; 10_000];

    let key = MlDsa87Ed448Shake256SecretKey::new(&seed);
    let public_key = key.public_key();
    let signature = key.sign_derand(&msg, ctx, &rnd).unwrap();
    assert!(public_key.verify(&msg, &signature, ctx).is_ok());

    let prehash = {
        let mut hasher = MlDsa87Ed448Shake256MessageRepresentative::hasher();
        hasher.update(&msg);
        let mut out = [0u8; 64];
        out.copy_from_slice(hasher.sum().as_ref());
        out
    };
    let prehashed_signature = key.sign_prehashed_derand(&prehash, ctx, &rnd).unwrap();
    assert_eq!(prehashed_signature, signature);

    assert_no_alloc("mldsa87-ed448 keygen", || MlDsa87Ed448Shake256SecretKey::new(&seed));
    assert_no_alloc("mldsa87-ed448 sign", || key.sign_derand(&msg, ctx, &rnd));
    assert_no_alloc("mldsa87-ed448 verify", || public_key.verify(&msg, &signature, ctx));
    assert_no_alloc("mldsa87-ed448 streaming prehash", || {
        let mut hasher = MlDsa87Ed448Shake256MessageRepresentative::hasher();
        hasher.update(&msg);
        let mut out = [0u8; 64];
        out.copy_from_slice(hasher.sum().as_ref());
        out
    });
    assert_no_alloc("mldsa87-ed448 sign prehashed", || {
        key.sign_prehashed_derand(&prehash, ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ed448 verify prehashed", || {
        public_key.verify_prehashed(&prehash, &signature, ctx)
    });

    let long_ctx = [0u8; 256];
    assert_no_alloc("mldsa87-ed448 sign context too long", || {
        key.sign_derand(msg.as_slice(), &long_ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ed448 verify context too long", || {
        public_key.verify(msg.as_slice(), &signature, &long_ctx)
    });
    assert_no_alloc("mldsa87-ed448 sign prehashed context too long", || {
        key.sign_prehashed_derand(&prehash, &long_ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ed448 verify prehashed context too long", || {
        public_key.verify_prehashed(&prehash, &signature, &long_ctx)
    });

    let mut bad_signature = signature.to_bytes();
    bad_signature[0] ^= 1;
    let bad_signature = MlDsa87Ed448Shake256Signature::from_bytes(&bad_signature);
    assert_no_alloc("mldsa87-ed448 verify reject", || {
        public_key.verify(msg.as_slice(), &bad_signature, ctx)
    });
}

#[test]
fn mldsa87_ecdsa_p384_sha512_does_not_allocate() {
    let seed = [3u8; 32];
    let scalar = [1u8; 48];
    let rnd = [1u8; 32];
    let ctx = b"ctx";
    let msg = vec![0x5au8; 10_000];

    let key = MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&seed, &scalar).unwrap();
    let public_key = key.public_key();
    let signature = key.sign_derand(&msg, ctx, &rnd).unwrap();
    assert!(public_key.verify(&msg, &signature, ctx).is_ok());

    let prehash = {
        let mut hasher = MlDsa87EcdsaP384Sha512MessageRepresentative::hasher();
        hasher.update(&msg);
        let mut out = [0u8; 64];
        out.copy_from_slice(hasher.sum().as_ref());
        out
    };
    let prehashed_signature = key.sign_prehashed_derand(&prehash, ctx, &rnd).unwrap();
    assert_eq!(prehashed_signature, signature);

    assert_no_alloc("mldsa87-ecdsa-p384 keygen", || {
        MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&seed, &scalar)
    });
    assert_no_alloc("mldsa87-ecdsa-p384 sign", || key.sign_derand(&msg, ctx, &rnd));
    assert_no_alloc("mldsa87-ecdsa-p384 verify", || public_key.verify(&msg, &signature, ctx));
    assert_no_alloc("mldsa87-ecdsa-p384 streaming prehash", || {
        let mut hasher = MlDsa87EcdsaP384Sha512MessageRepresentative::hasher();
        hasher.update(&msg);
        let mut out = [0u8; 64];
        out.copy_from_slice(hasher.sum().as_ref());
        out
    });
    assert_no_alloc("mldsa87-ecdsa-p384 sign prehashed", || {
        key.sign_prehashed_derand(&prehash, ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ecdsa-p384 verify prehashed", || {
        public_key.verify_prehashed(&prehash, &signature, ctx)
    });

    let long_ctx = [0u8; 256];
    assert_no_alloc("mldsa87-ecdsa-p384 sign context too long", || {
        key.sign_derand(msg.as_slice(), &long_ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ecdsa-p384 verify context too long", || {
        public_key.verify(msg.as_slice(), &signature, &long_ctx)
    });
    assert_no_alloc("mldsa87-ecdsa-p384 sign prehashed context too long", || {
        key.sign_prehashed_derand(&prehash, &long_ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ecdsa-p384 verify prehashed context too long", || {
        public_key.verify_prehashed(&prehash, &signature, &long_ctx)
    });

    let mut bad_signature = signature.as_bytes().to_vec();
    bad_signature[0] ^= 1;
    let bad_signature = MlDsa87EcdsaP384Sha512Signature::from_bytes(&bad_signature).unwrap();
    assert_no_alloc("mldsa87-ecdsa-p384 verify reject", || {
        public_key.verify(msg.as_slice(), &bad_signature, ctx)
    });
}

#[test]
fn mldsa87_ecdsa_p521_sha512_does_not_allocate() {
    let seed = [3u8; 32];
    let scalar = [1u8; 66];
    let rnd = [1u8; 32];
    let ctx = b"ctx";
    let msg = vec![0x5au8; 10_000];

    let key = MlDsa87EcdsaP521Sha512SecretKey::from_seeds(&seed, &scalar).unwrap();
    let public_key = key.public_key();
    let signature = key.sign_derand(&msg, ctx, &rnd).unwrap();
    assert!(public_key.verify(&msg, &signature, ctx).is_ok());

    let prehash = {
        let mut hasher = MlDsa87EcdsaP521Sha512MessageRepresentative::hasher();
        hasher.update(&msg);
        let mut out = [0u8; 64];
        out.copy_from_slice(hasher.sum().as_ref());
        out
    };
    let prehashed_signature = key.sign_prehashed_derand(&prehash, ctx, &rnd).unwrap();
    assert_eq!(prehashed_signature, signature);

    assert_no_alloc("mldsa87-ecdsa-p521 keygen", || {
        MlDsa87EcdsaP521Sha512SecretKey::from_seeds(&seed, &scalar)
    });
    assert_no_alloc("mldsa87-ecdsa-p521 sign", || key.sign_derand(&msg, ctx, &rnd));
    assert_no_alloc("mldsa87-ecdsa-p521 verify", || public_key.verify(&msg, &signature, ctx));
    assert_no_alloc("mldsa87-ecdsa-p521 streaming prehash", || {
        let mut hasher = MlDsa87EcdsaP521Sha512MessageRepresentative::hasher();
        hasher.update(&msg);
        let mut out = [0u8; 64];
        out.copy_from_slice(hasher.sum().as_ref());
        out
    });
    assert_no_alloc("mldsa87-ecdsa-p521 sign prehashed", || {
        key.sign_prehashed_derand(&prehash, ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ecdsa-p521 verify prehashed", || {
        public_key.verify_prehashed(&prehash, &signature, ctx)
    });

    let long_ctx = [0u8; 256];
    assert_no_alloc("mldsa87-ecdsa-p521 sign context too long", || {
        key.sign_derand(msg.as_slice(), &long_ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ecdsa-p521 verify context too long", || {
        public_key.verify(msg.as_slice(), &signature, &long_ctx)
    });
    assert_no_alloc("mldsa87-ecdsa-p521 sign prehashed context too long", || {
        key.sign_prehashed_derand(&prehash, &long_ctx, &rnd)
    });
    assert_no_alloc("mldsa87-ecdsa-p521 verify prehashed context too long", || {
        public_key.verify_prehashed(&prehash, &signature, &long_ctx)
    });

    let mut bad_signature = signature.as_bytes().to_vec();
    bad_signature[0] ^= 1;
    let bad_signature = MlDsa87EcdsaP521Sha512Signature::from_bytes(&bad_signature).unwrap();
    assert_no_alloc("mldsa87-ecdsa-p521 verify reject", || {
        public_key.verify(msg.as_slice(), &bad_signature, ctx)
    });
}

#[test]
fn pqc_error_paths_do_not_allocate() {
    let seed = [3u8; 32];
    let rnd = [1u8; 32];
    let msg = b"allocation error path";

    let (sk768, pk768) = SecretKey768::generate_derand(&[7u8; 64]);
    let (_, mut ct768) = pk768.encapsulate_derand(&[9u8; 32]);
    ct768[0] ^= 1;
    assert_no_alloc("ml-kem-768 decapsulate reject", || sk768.decapsulate(&ct768));

    let (sk1024, pk1024) = SecretKey1024::generate_derand(&[7u8; 64]);
    let (_, mut ct1024) = pk1024.encapsulate_derand(&[9u8; 32]);
    ct1024[0] ^= 1;
    assert_no_alloc("ml-kem-1024 decapsulate reject", || sk1024.decapsulate(&ct1024));

    let key = MlDsa65SecretKey::new(&seed);
    let pk = key.public_key();
    let mut sig = key.sign_derand(msg, b"", &rnd).unwrap();
    sig[0] ^= 1;
    assert_no_alloc("ml-dsa-65 verify reject", || pk.verify(msg, &sig, b""));

    let ctx = [0u8; 256];
    assert_no_alloc("ml-dsa-65 sign context too long", || key.sign_derand(msg, &ctx, &rnd));
    assert_no_alloc("ml-dsa-65 verify context too long", || pk.verify(msg, &sig, &ctx));
}

#[test]
fn repeated_operations_do_not_leak() {
    // Running many operations must not retain heap memory (there should be no
    // heap traffic at all, but this also catches accidental caching).
    let before = alloc_counter::counters().live_bytes;
    for _ in 0..100 {
        let (sk, pk) = SecretKey768::generate_derand(&[1u8; 64]);
        let (_, ct) = pk.encapsulate_derand(&[2u8; 32]);
        let _ = sk.decapsulate(&ct);
        let k = MlDsa65SecretKey::new(&[3u8; 32]);
        let sig = k.sign_derand(b"m", b"", &[4u8; 32]).unwrap();
        let _ = k.public_key().verify(b"m", &sig, b"");

        let ck44 = MlDsa44Ed25519Sha512SecretKey::new(&[4u8; 64]);
        let csig44 = ck44.sign_derand(b"m", b"", &[5u8; 32]).unwrap();
        let _ = ck44.public_key().verify(b"m", &csig44, b"");

        let ck = MlDsa65Ed25519Sha512SecretKey::new(&[5u8; 64]);
        let csig = ck.sign_derand(b"m", b"", &[6u8; 32]).unwrap();
        let _ = ck.public_key().verify(b"m", &csig, b"");

        let ck87 = MlDsa87Ed448Shake256SecretKey::new(&[7u8; MlDsa87Ed448Shake256SecretKey::SIZE]);
        let csig87 = ck87.sign_derand(b"m", b"", &[8u8; 32]).unwrap();
        let _ = ck87.public_key().verify(b"m", &csig87, b"");
    }
    let after = alloc_counter::counters().live_bytes;
    assert_eq!(before, after, "post-quantum operations retained heap memory");
}

#[test]
fn blake3_does_not_allocate() {
    use crypto::{Hasher, Xof, blake3::Blake3};

    // Built before the measured closures so the buffer itself is not counted.
    let data = vec![0x5au8; 3000];
    let key = [0x11u8; 32];

    assert_no_alloc("blake3 one-shot", || Blake3::hash(&data));
    assert_no_alloc("blake3 keyed_hash", || Blake3::keyed_hash(&key, &data));
    assert_no_alloc("blake3 derive_key", || Blake3::derive_key("allocation test context", &data));

    assert_no_alloc("blake3 incremental", || {
        let mut hasher = Blake3::new();
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        hasher.sum()
    });

    assert_no_alloc("blake3 keyed incremental", || {
        let mut hasher = Blake3::new_keyed(&key);
        hasher.update(&data);
        hasher.sum()
    });

    assert_no_alloc("blake3 new_derive_key", || {
        let mut hasher = Blake3::new_derive_key("allocation test context");
        hasher.update(&data);
        hasher.sum()
    });

    assert_no_alloc("blake3 xof squeeze", || {
        let mut out = [0u8; 256];
        let mut hasher = Blake3::new();
        hasher.update(&data);
        let mut xof = hasher.finalize_xof();
        xof.squeeze(&mut out);
        out[0]
    });
}

#[test]
fn blake3_does_not_leak() {
    use crypto::{Hasher, Xof, blake3::Blake3};

    let data = vec![0x33u8; 4096];

    let before_bytes = alloc_counter::counters().live_bytes;
    let before_allocs = alloc_counter::counters().live_allocations;

    for i in 0..1000usize {
        let mut hasher = Blake3::new_keyed(&[i as u8; 32]);
        hasher.update(&data);
        let _ = hasher.sum();

        let mut hasher = Blake3::new();
        hasher.update(&data[..100]);
        let mut xof = hasher.finalize_xof();
        let mut out = [0u8; 128];
        xof.squeeze(&mut out);
    }

    assert_eq!(
        before_bytes,
        alloc_counter::counters().live_bytes,
        "blake3 retained heap memory"
    );
    assert_eq!(
        before_allocs,
        alloc_counter::counters().live_allocations,
        "blake3 leaked allocations"
    );
}

#[test]
fn parallel_hash_does_not_allocate() {
    use crypto::sha3::ParallelHash256;

    // Built outside the measured closures so the input buffer itself is not
    // counted.
    let data = vec![0x5au8; 64 * 1024];

    assert_no_alloc("parallel-hash one-shot", || {
        let mut out = [0u8; 64];
        ParallelHash256::hash(&data, 1024, b"alloc", &mut out).unwrap();
        out[0]
    });

    assert_no_alloc("parallel-hash streaming", || {
        let mut hasher = ParallelHash256::new(1024, b"alloc").unwrap();
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        let mut out = [0u8; 64];
        hasher.finalize_into(&mut out);
        out[0]
    });

    assert_no_alloc("parallel-hash xof", || {
        let mut hasher = ParallelHash256::new(1024, b"alloc").unwrap();
        hasher.update(&data);
        let mut reader = hasher.finalize_xof();
        let mut out = [0u8; 512];
        reader.squeeze(&mut out);
        out[0]
    });
}

#[test]
fn turboshake_does_not_allocate() {
    use crypto::{Hasher, Xof, sha3::TurboShake256};

    // Built outside the measured closures so the input buffer itself is not
    // counted.
    let data = vec![0x5au8; 64 * 1024];

    assert_no_alloc("turboshake one-shot", || {
        let mut out = [0u8; 64];
        TurboShake256::hash(&data, &mut out);
        out[0]
    });

    assert_no_alloc("turboshake incremental", || {
        let mut xof = TurboShake256::new(0x07).unwrap();
        for chunk in data.chunks(7) {
            xof.absorb(chunk);
        }
        let mut out = [0u8; 512];
        xof.squeeze(&mut out);
        out[0]
    });

    assert_no_alloc("turboshake hasher", || {
        let mut hasher = <TurboShake256 as Hasher>::new();
        hasher.update(&data);
        hasher.sum()
    });
}

#[test]
fn turboshake_does_not_leak() {
    use crypto::{Xof, sha3::TurboShake256};

    let data = vec![0x33u8; 4096];

    let before_bytes = alloc_counter::counters().live_bytes;
    let before_allocs = alloc_counter::counters().live_allocations;

    for i in 0..1000usize {
        // Vary the domain separator too: it must not be retained anywhere.
        let mut xof = TurboShake256::new(0x01 + (i % 0x7f) as u8).unwrap();
        xof.absorb(&data);
        let mut out = [0u8; 128];
        xof.squeeze(&mut out);
    }

    assert_eq!(
        before_bytes,
        alloc_counter::counters().live_bytes,
        "turboshake retained heap memory"
    );
    assert_eq!(
        before_allocs,
        alloc_counter::counters().live_allocations,
        "turboshake leaked allocations"
    );
}

#[test]
fn parallel_hash_does_not_leak() {
    use crypto::sha3::ParallelHash256;

    let data = vec![0x33u8; 4096];

    let before_bytes = alloc_counter::counters().live_bytes;
    let before_allocs = alloc_counter::counters().live_allocations;

    for i in 0..1000usize {
        // Vary the block size too: it must not be retained anywhere.
        let mut out = [0u8; 64];
        ParallelHash256::hash(&data, 136 + (i % 7), b"leak", &mut out).unwrap();
    }

    assert_eq!(
        before_bytes,
        alloc_counter::counters().live_bytes,
        "parallel-hash retained heap memory"
    );
    assert_eq!(
        before_allocs,
        alloc_counter::counters().live_allocations,
        "parallel-hash leaked allocations"
    );
}

#[test]
fn hopmac256_does_not_allocate() {
    use crypto::sha3::HopMac256;

    // Built outside the measured closures so the input buffers themselves are
    // not counted.
    let data = vec![0x5au8; 64 * 1024];
    let key = b"hopmac allocation key";
    let customization = b"alloc";

    assert_no_alloc("hopmac256 one-shot", || {
        let mut out = [0u8; 64];
        HopMac256::mac(key, &data, customization, &mut out);
        out[0]
    });

    assert_no_alloc("hopmac256 streaming", || {
        let mut mac = HopMac256::new(key, customization);
        for chunk in data.chunks(7) {
            mac.update(chunk);
        }
        let mut out = [0u8; 64];
        mac.finalize_into(&mut out);
        out[0]
    });

    assert_no_alloc("hopmac256 xof", || {
        let mut mac = HopMac256::new(key, customization);
        mac.update(&data);
        let mut reader = mac.finalize_xof();
        let mut out = [0u8; 512];
        reader.squeeze(&mut out);
        out[0]
    });
}

#[test]
fn kt256_does_not_allocate() {
    use crypto::sha3::Kt256;

    // Built outside the measured closures so the input buffers themselves are
    // not counted.
    let data = vec![0x5au8; 64 * 1024];
    let customization = b"alloc";

    assert_no_alloc("kt256 one-shot", || {
        let mut out = [0u8; 64];
        Kt256::hash(&data, customization, &mut out);
        out[0]
    });

    assert_no_alloc("kt256 streaming", || {
        let mut hasher = Kt256::new(customization);
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        let mut out = [0u8; 64];
        hasher.finalize_into(&mut out);
        out[0]
    });

    assert_no_alloc("kt256 xof", || {
        let mut hasher = Kt256::new(customization);
        hasher.update(&data);
        let mut reader = hasher.finalize_xof();
        let mut out = [0u8; 512];
        reader.squeeze(&mut out);
        out[0]
    });
}

#[test]
fn kt256_does_not_leak() {
    use crypto::sha3::Kt256;

    let data = vec![0x33u8; 2 * 8192 + 17];

    let before_bytes = alloc_counter::counters().live_bytes;
    let before_allocs = alloc_counter::counters().live_allocations;

    for i in 0..1000usize {
        // Vary the customization length too: it must not be retained anywhere.
        let customization = vec![0xa5u8; i % 41];
        let mut out = [0u8; 64];
        Kt256::hash(&data, &customization, &mut out);
    }

    assert_eq!(before_bytes, alloc_counter::counters().live_bytes, "kt256 retained heap memory");
    assert_eq!(
        before_allocs,
        alloc_counter::counters().live_allocations,
        "kt256 leaked allocations"
    );
}

#[test]
fn turbohash_does_not_allocate() {
    use crypto::turbohash::TurboHash;

    // Built outside the measured closures so the input buffers themselves are
    // not counted.
    let data = vec![0x5au8; 64 * 1024];
    let context = b"alloc";
    let key = [0x11u8; 32];

    assert_no_alloc("turbohash one-shot", || {
        let mut out = [0u8; 64];
        TurboHash::hash(context, &data, &mut out);
        out[0]
    });

    assert_no_alloc("turbohash streaming", || {
        let mut hasher = TurboHash::new(context);
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        let mut out = [0u8; 64];
        hasher.finalize_into(&mut out);
        out[0]
    });

    assert_no_alloc("turbohash xof", || {
        let mut hasher = TurboHash::new(context);
        hasher.update(&data);
        let mut reader = hasher.finalize_xof();
        let mut out = [0u8; 512];
        reader.squeeze(&mut out);
        out[0]
    });

    assert_no_alloc("turbohash keyed one-shot", || {
        let mut out = [0u8; 64];
        TurboHash::mac(&key, context, &data, &mut out);
        out[0]
    });

    assert_no_alloc("turbohash keyed streaming", || {
        let mut hasher = TurboHash::new_keyed(&key, context);
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        let mut out = [0u8; 64];
        hasher.finalize_into(&mut out);
        out[0]
    });

    assert_no_alloc("turbohash keyed xof", || {
        let mut hasher = TurboHash::new_keyed(&key, context);
        hasher.update(&data);
        let mut reader = hasher.finalize_xof();
        let mut out = [0u8; 512];
        reader.squeeze(&mut out);
        out[0]
    });
}

#[test]
fn turbohash_does_not_leak() {
    use crypto::turbohash::TurboHash;

    let data = vec![0x33u8; 2 * 4096 + 17];
    let key = [0x22u8; 32];

    let before_bytes = alloc_counter::counters().live_bytes;
    let before_allocs = alloc_counter::counters().live_allocations;

    for i in 0..1000usize {
        // Vary the context length too: it must not be retained anywhere.
        let context = vec![0xa5u8; i % 41];
        let mut out = [0u8; 64];
        TurboHash::hash(&context, &data, &mut out);
        TurboHash::mac(&key, &context, &data, &mut out);
    }

    assert_eq!(
        before_bytes,
        alloc_counter::counters().live_bytes,
        "turbohash retained heap memory"
    );
    assert_eq!(
        before_allocs,
        alloc_counter::counters().live_allocations,
        "turbohash leaked allocations"
    );
}

#[test]
fn aegis_does_not_allocate() {
    use crypto::{
        Aead, StreamCipher,
        aegis::{
            Aegis256, Aegis256Mac, Aegis256Stream, Aegis256X2, Aegis256X2Mac, Aegis256X2Stream, Aegis256X4,
            Aegis256X4Mac, Aegis256X4Stream,
        },
    };

    let key = [0x42u8; 32];
    let nonce = [0x24u8; 32];
    let mut buffer = [0xa5u8; 4096];

    assert_no_alloc("aegis-256 encrypt", || {
        let cipher = Aegis256::<16>::new(&key);
        let _tag = cipher.encrypt_in_place(&mut buffer, &nonce, b"aad").unwrap();
    });
    assert_no_alloc("aegis-256 decrypt", || {
        let cipher = Aegis256::<16>::new(&key);
        let mut data = buffer;
        let tag = cipher.encrypt_in_place(&mut data, &nonce, b"aad").unwrap();
        cipher
            .decrypt_in_place(&mut data, &nonce, b"aad", tag.as_ref())
            .unwrap();
    });
    assert_no_alloc("aegis-256x2 encrypt", || {
        let cipher = Aegis256X2::<32>::new(&key);
        let _tag = cipher.encrypt_in_place(&mut buffer, &nonce, b"aad").unwrap();
    });
    assert_no_alloc("aegis-256x4 encrypt", || {
        let cipher = Aegis256X4::<32>::new(&key);
        let _tag = cipher.encrypt_in_place(&mut buffer, &nonce, b"aad").unwrap();
    });

    assert_no_alloc("aegis-256 mac", || {
        let mut mac = Aegis256Mac::<16>::new_with_nonce(&key, &nonce);
        mac.update(&buffer).unwrap();
        let _tag = mac.finalize();
    });
    assert_no_alloc("aegis-256x2 mac", || {
        let mut mac = Aegis256X2Mac::<32>::new_with_nonce(&key, &nonce);
        mac.update(&buffer).unwrap();
        let _tag = mac.finalize();
    });
    assert_no_alloc("aegis-256x4 mac", || {
        let mut mac = Aegis256X4Mac::<32>::new_with_nonce(&key, &nonce);
        mac.update(&buffer).unwrap();
        let _tag = mac.finalize();
    });

    assert_no_alloc("aegis-256 stream", || {
        let mut stream = Aegis256Stream::new(&key, &nonce);
        stream.xor_keystream_in_place(&mut buffer);
        stream.fill_keystream(&mut buffer[..17]);
    });
    assert_no_alloc("aegis-256x2 stream", || {
        let mut stream = Aegis256X2Stream::new(&key, &nonce);
        StreamCipher::xor_keystream(&mut stream, &mut buffer).unwrap();
    });
    assert_no_alloc("aegis-256x4 stream", || {
        let mut stream = Aegis256X4Stream::new(&key, &nonce);
        stream.fill_keystream(&mut buffer);
    });
}

/// The prime-curve core is stack-only: key generation, ECDSA signing and
/// verification, ECDH, SEC1 parsing and DER signature decoding must not touch
/// the heap. (The PEM/PKCS#8 *encoders* allocate by design; those are not
/// covered here.)
#[test]
fn prime_curves_do_not_allocate() {
    let mut p521_sk = [0u8; 66];
    p521_sk[65] = 1;
    let p521_peer = {
        let mut key = [0u8; 66];
        key[64] = 1;
        key
    };

    let sk384 = p384::SecretKey::from_bytes(&[0x42u8; 48]).unwrap();
    let pk384 = sk384.public_key();
    let peer384 = p384::SecretKey::from_bytes(&[0x24u8; 48]).unwrap().public_key();
    let msg = [0x5au8; 64];
    let sig384 = sk384.sign(&msg).unwrap();

    let sk521 = p521::SecretKey::from_bytes(&p521_sk).unwrap();
    let pk521 = sk521.public_key();
    let peer521 = p521::SecretKey::from_bytes(&p521_peer).unwrap().public_key();
    let sig521 = sk521.sign(&msg).unwrap();

    assert_no_alloc("p384 keygen", || p384::SecretKey::from_bytes(&[0x42u8; 48]));
    assert_no_alloc("p384 sign", || sk384.sign(&msg));
    assert_no_alloc("p384 verify", || pk384.verify(&msg, &sig384));
    assert_no_alloc("p384 verify invalid", || pk384.verify(&msg, &[0u8; 96]));
    assert_no_alloc("p384 ecdh", || sk384.ecdh(&peer384));
    assert_no_alloc("p384 parse public", || p384::PublicKey::from_bytes(&pk384.to_bytes()));
    assert_no_alloc("p384 parse invalid public", || p384::PublicKey::from_bytes(&[0u8; 97]));
    let der384 = crypto::encoding::ecdsa::encode_signature_der(&sig384[..48], &sig384[48..]);
    assert_no_alloc("p384 der decode", || {
        crypto::encoding::ecdsa::decode_p384_signature_der(&der384)
    });

    assert_no_alloc("p521 keygen", || p521::SecretKey::from_bytes(&p521_sk));
    assert_no_alloc("p521 sign", || sk521.sign(&msg));
    assert_no_alloc("p521 verify", || pk521.verify(&msg, &sig521));
    assert_no_alloc("p521 verify invalid", || pk521.verify(&msg, &[0u8; 132]));
    assert_no_alloc("p521 ecdh", || sk521.ecdh(&peer521));
    assert_no_alloc("p521 parse public", || p521::PublicKey::from_bytes(&pk521.to_bytes()));
    assert_no_alloc("p521 parse invalid public", || p521::PublicKey::from_bytes(&[0u8; 133]));
    let der521 = crypto::encoding::ecdsa::encode_signature_der(&sig521[..66], &sig521[66..]);
    assert_no_alloc("p521 der decode", || {
        crypto::encoding::ecdsa::decode_p521_signature_der(&der521)
    });
}

#[test]
fn slh_dsa_does_not_allocate() {
    use crypto::slh_dsa::*;

    macro_rules! slh_dsa_case {
        ($ty:ty, $seed_size:expr, $n:expr, $sig_size:expr) => {{
            let seed = [0x5au8; $seed_size];
            let key = <$ty>::new(&seed);
            let public = key.public_key();
            let public_bytes = public.to_bytes();
            let rand: [u8; $n] = public_bytes[..$n].try_into().unwrap();

            assert_no_alloc(concat!(stringify!($ty), " keygen"), || <$ty>::new(&seed));

            let mut signature = [0u8; $sig_size];
            key.sign_with_rand_into(&mut signature, b"allocation", b"ctx", &rand)
                .unwrap();
            assert_no_alloc(concat!(stringify!($ty), " sign"), || {
                let mut signature = [0u8; $sig_size];
                key.sign_with_rand_into(&mut signature, b"allocation", b"ctx", &rand)
            });
            assert_no_alloc(concat!(stringify!($ty), " verify"), || {
                public.verify(b"allocation", &signature, b"ctx")
            });
            assert_no_alloc(concat!(stringify!($ty), " verify bad length"), || {
                public.verify_slice(b"allocation", &signature[..signature.len() - 1], b"ctx")
            });
            assert_no_alloc(concat!(stringify!($ty), " context too long"), || {
                let mut signature = [0u8; $sig_size];
                key.sign_with_rand_into(&mut signature, b"allocation", &[0u8; 256], &rand)
            });
            assert_no_alloc(concat!(stringify!($ty), " parse short key"), || <$ty>::try_from(&seed[..1]));
        }};
    }

    slh_dsa_case!(SlhDsaSha2_128sSecretKey, 48, 16, 7_856);
    slh_dsa_case!(SlhDsaSha2_128fSecretKey, 48, 16, 17_088);
    slh_dsa_case!(SlhDsaSha2_192sSecretKey, 72, 24, 16_224);
    slh_dsa_case!(SlhDsaSha2_192fSecretKey, 72, 24, 35_664);
    slh_dsa_case!(SlhDsaSha2_256sSecretKey, 96, 32, 29_792);
    slh_dsa_case!(SlhDsaSha2_256fSecretKey, 96, 32, 49_856);
    slh_dsa_case!(SlhDsaShake_128sSecretKey, 48, 16, 7_856);
    slh_dsa_case!(SlhDsaShake_128fSecretKey, 48, 16, 17_088);
    slh_dsa_case!(SlhDsaShake_192sSecretKey, 72, 24, 16_224);
    slh_dsa_case!(SlhDsaShake_192fSecretKey, 72, 24, 35_664);
    slh_dsa_case!(SlhDsaShake_256sSecretKey, 96, 32, 29_792);
    slh_dsa_case!(SlhDsaShake_256fSecretKey, 96, 32, 49_856);
}
