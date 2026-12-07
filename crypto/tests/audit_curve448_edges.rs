//! Adversarial edge-case tests for Curve448, Ed448 and X448.
//!
//! These tests focus on the failure boundaries that the RFC and Wycheproof
//! vectors do not enumerate directly: small-order and mixed-order Ed448 public
//! keys, non-canonical encodings, signature malleability, context limits and
//! X448 low-order/non-canonical public keys.

use crypto::{
    EllipticCurveError,
    curve448::{ed448, x448},
};

const ED448_ORDER: [u8; 57] = [
    0xf3, 0x44, 0x58, 0xab, 0x92, 0xc2, 0x78, 0x23, 0x55, 0x8f, 0xc5, 0x8d, 0x72, 0xc2, 0x6c, 0x21, 0x90, 0x36, 0xd6,
    0xae, 0x49, 0xdb, 0x4e, 0xc4, 0xe9, 0x23, 0xca, 0x7c, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x3f, 0x00,
];

const X448_P_MINUS_ONE: [u8; 56] = [
    0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
];

#[test]
fn ed448_rejects_small_order_and_identity_keys() {
    let mut zero_with_sign = [0u8; 57];
    zero_with_sign[56] = 0x80;

    let mut identity = [0u8; 57];
    identity[0] = 1;

    let mut identity_with_sign = identity;
    identity_with_sign[56] = 0x80;

    let mut order_two = [0u8; 57];
    order_two[..56].copy_from_slice(&{
        let p_minus_one = X448_P_MINUS_ONE;
        let mut bytes = [0u8; 56];
        bytes.copy_from_slice(&p_minus_one);
        bytes
    });

    for key in [zero_with_sign, identity, identity_with_sign, order_two] {
        assert_eq!(
            ed448::PublicKey::from_bytes(&key),
            Err(EllipticCurveError::InvalidKey),
            "key {key:02x?} must be rejected"
        );
    }
}

#[test]
fn ed448_rejects_mixed_order_key() {
    // Compressed Ed448 point with a non-zero torsion component. It is on the
    // curve and decodes successfully at the low level, but is not in the
    // prime-order subgroup.
    let mixed_order = hex::decode_array::<57>(
        b"13b6714c7a5f53101bbec88f2f17cd30f42e37fae363a5474efb4197ed6005df5861ae178a0c2c16ad378b7befed0d0904b7ced35e9f674180",
    )
    .unwrap();
    assert_eq!(ed448::PublicKey::from_bytes(&mixed_order), Err(EllipticCurveError::InvalidKey));
}

#[test]
fn ed448_rejects_non_canonical_point_encodings() {
    let p = hex::decode_array::<56>(
        b"fffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    )
    .unwrap();
    let mut non_canonical = [0u8; 57];
    non_canonical[..56].copy_from_slice(&p);
    assert_eq!(
        ed448::PublicKey::from_bytes(&non_canonical),
        Err(EllipticCurveError::InvalidKey)
    );

    // A canonical small y plus p still fits in 56 bytes and must be rejected
    // because y >= p.
    let mut y_plus_p = p;
    let mut carry = 19u16;
    for byte in &mut y_plus_p {
        let sum = *byte as u16 + carry;
        *byte = sum as u8;
        carry = sum >> 8;
        if carry == 0 {
            break;
        }
    }
    let mut non_canonical = [0u8; 57];
    non_canonical[..56].copy_from_slice(&y_plus_p);
    assert_eq!(
        ed448::PublicKey::from_bytes(&non_canonical),
        Err(EllipticCurveError::InvalidKey)
    );

    // Every unused encoding bit (448..454) must be rejected.
    for bit in 0..7 {
        let mut unused_bit = [0u8; 57];
        unused_bit[0] = 1;
        unused_bit[56] = 1 << bit;
        assert_eq!(
            ed448::PublicKey::from_bytes(&unused_bit),
            Err(EllipticCurveError::InvalidKey),
            "bit {} accepted",
            448 + bit
        );
    }

    // The same rules apply to R in a signature.
    let key = ed448::SecretKey::from_bytes(&[0x5au8; 57]);
    let public_key = key.public_key();
    let message = b"R encoding";
    let signature = key.sign(message);
    for bit in 0..7 {
        let mut bad = signature;
        bad[56] |= 1 << bit;
        assert!(public_key.verify(message, &bad).is_err(), "R bit {} accepted", 448 + bit);
    }
    let mut bad = signature;
    bad[..56].copy_from_slice(&y_plus_p);
    bad[56] = 0;
    assert!(public_key.verify(message, &bad).is_err());
}

#[test]
fn ed448_rejects_all_zero_and_out_of_range_signatures() {
    let key = ed448::SecretKey::from_bytes(&[0x5au8; 57]);
    let public_key = key.public_key();
    let message = b"boundary";
    let signature = key.sign(message);

    assert!(public_key.verify(message, &signature).is_ok());
    assert!(public_key.verify(message, &[0u8; 114]).is_err());
    assert!(public_key.verify(message, &[0xffu8; 114]).is_err());

    let mut s_equals_l = signature;
    s_equals_l[57..].copy_from_slice(&ED448_ORDER);
    assert!(public_key.verify(message, &s_equals_l).is_err());

    let mut s_plus_l = signature;
    let mut carry = 0u16;
    let mut i = 0usize;
    while i < 57 {
        let sum = s_plus_l[57 + i] as u16 + ED448_ORDER[i] as u16 + carry;
        s_plus_l[57 + i] = sum as u8;
        carry = sum >> 8;
        i += 1;
    }
    assert!(public_key.verify(message, &s_plus_l).is_err());

    let mut non_zero_high_byte = signature;
    non_zero_high_byte[113] = 1;
    assert!(public_key.verify(message, &non_zero_high_byte).is_err());
}

#[test]
fn ed448_context_length_boundary() {
    let key = ed448::SecretKey::from_bytes(&[0x42u8; 57]);
    let public_key = key.public_key();
    let message = b"context";
    let max_context = [0x11u8; 255];
    let too_long = [0x11u8; 256];

    let signature = key.sign_with_context(message, &max_context).unwrap();
    public_key
        .verify_with_context(message, &signature, &max_context)
        .unwrap();

    assert_eq!(
        key.sign_with_context(message, &too_long),
        Err(EllipticCurveError::InvalidContext)
    );
    assert_eq!(
        public_key.verify_with_context(message, &signature, &too_long),
        Err(EllipticCurveError::InvalidContext)
    );
}

#[test]
fn key_parsing_lengths_are_strict() {
    for len in 0..=80 {
        let bytes = vec![0u8; len];
        let ed = ed448::PublicKey::try_from(bytes.as_slice());
        let x = x448::PublicKey::try_from(bytes.as_slice());
        if len == 57 {
            assert!(ed.is_ok() || ed.is_err(), "must not panic");
        } else {
            assert_eq!(ed, Err(EllipticCurveError::InvalidKey), "Ed448 length {len}");
        }
        if len == 56 {
            assert!(x.is_ok());
        } else {
            assert_eq!(x, Err(EllipticCurveError::InvalidKey), "X448 length {len}");
        }
    }
}

#[test]
fn x448_low_order_and_non_canonical_keys() {
    let secret = x448::SecretKey::from_bytes(&[0x33u8; 56]);
    let mut one = [0u8; 56];
    one[0] = 1;

    for u in [[0u8; 56], one, X448_P_MINUS_ONE] {
        let public = x448::PublicKey::from_bytes(&u);
        assert!(public.is_low_order());
        assert_eq!(secret.ecdh(&public), Err(EllipticCurveError::InvalidSharedSecret));
    }

    let p = hex::decode_array::<56>(
        b"fffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    )
    .unwrap();
    assert_eq!(x448::PublicKey::from_bytes(&p).to_bytes(), [0u8; 56]);
    assert!(x448::PublicKey::from_bytes(&p).is_low_order());
    assert_eq!(
        secret.ecdh(&x448::PublicKey::from_bytes(&p)),
        Err(EllipticCurveError::InvalidSharedSecret)
    );

    let mut p_plus_one = p;
    let mut carry = 1u16;
    for byte in &mut p_plus_one {
        let sum = *byte as u16 + carry;
        *byte = sum as u8;
        carry = sum >> 8;
    }
    assert_eq!(x448::PublicKey::from_bytes(&p_plus_one).to_bytes(), one);
    assert!(x448::PublicKey::from_bytes(&p_plus_one).is_low_order());
}

#[test]
fn ed448_rejects_nontrivial_torsion_cosets() {
    // Valid Ed448 key for seed 0x5a repeated, plus each non-identity
    // small-order point. None of these may import as a public key.
    let mixed_order_keys = [
        "d0b43371512cd50be1b71dc00631da1544681f8378d0baf4869a53ee44215e5ec01459b77a1e5aeb49c39fccb99c14adce00b7e0159d039100",
        "92c8686d9bb70205cc22e73f5d5c6326701b707c71046466ba322b3605ede19d51eddec7053662a24b583df58162c0533d4695cf43591ab880",
        "6d3797926448fdfa33dd18c0a2a39cd98fe48f838efb9b9945cdd4c9f9121e62ae122138fac99d5db4a7c20a7e9d3facc2b96a30bca6e54700",
    ];
    for key in mixed_order_keys {
        let key = hex::decode_array::<57>(key.as_bytes()).unwrap();
        assert_eq!(ed448::PublicKey::from_bytes(&key), Err(EllipticCurveError::InvalidKey));
    }
}

#[test]
fn ed448_rejects_small_order_r() {
    let key = ed448::SecretKey::from_bytes(&[0x5au8; 57]);
    let public_key = key.public_key();
    let message = b"small-order R";

    let mut identity = [0u8; 57];
    identity[0] = 1;
    let mut order_two = [0u8; 57];
    order_two[..56].copy_from_slice(&X448_P_MINUS_ONE);
    let order_four_a = [0u8; 57];
    let mut order_four_b = [0u8; 57];
    order_four_b[56] = 0x80;

    for r in [identity, order_two, order_four_a, order_four_b] {
        for s in [0u8, 1, u8::MAX] {
            let mut signature = [0u8; 114];
            signature[..57].copy_from_slice(&r);
            signature[57] = s;
            assert!(public_key.verify(message, &signature).is_err());
        }
        let mut s_at_limit = [0u8; 114];
        s_at_limit[..57].copy_from_slice(&r);
        // S = L is non-canonical and must be rejected before any point work.
        s_at_limit[57..].copy_from_slice(&ED448_ORDER);
        assert!(public_key.verify(message, &s_at_limit).is_err());
    }
}

#[test]
fn ed448_rejects_torsion_tainted_signature() {
    // A signature that satisfies the cofactored equation (OpenSSL accepts it)
    // but not the cofactorless equation used here.
    let public_key = hex::decode_array::<57>(
        b"2f4bcc8eaed32af41e48e23ff9ce25eabb97e07c872f450b7965ac11badea1a13feba64885e1a514b63c60334663eb5231ff481fea62fc6e80",
    )
    .unwrap();
    let message = b"torsion test";
    let public_key = ed448::PublicKey::from_bytes(&public_key).unwrap();

    let valid = hex::decode_array::<114>(
        b"8ef00351e592745d1a805e97dcb2c102de5d992614bc1de3f78cc1577b4191d5a3fd656d345295880e1c7ad6c862bd4a8d2a928f3d2f26d280fbbd4c1816cc89aa187dd776b85a29e7c461685e3cf03838a397a79dead436fb7a727abd9cddbbea76abf9706912a931ef31a56be917501500",
    )
    .unwrap();
    assert!(public_key.verify(message, &valid).is_ok());

    let torsion_tainted = hex::decode_array::<114>(
        b"710ffcae1a6d8ba2e57fa168234d3efd21a266d9eb43e21c08733ea883be6e2a5c029a92cbad6a77f1e38529379d42b572d56d70c2d0d92d00d6c8d5c1b05bee2d5be8063ea26f11db21b1bf63f104f7742bc23c8830ce3206f34edbbbe2a02ebd00d5f95b49405c8970a5fafc48ac602100",
    )
    .unwrap();
    assert!(public_key.verify(message, &torsion_tainted).is_err());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn ed448_authenticates_messages_larger_than_16_mib() {
    let key = ed448::SecretKey::from_bytes(&[0x5au8; 57]);
    let public_key = key.public_key();
    let mut message = vec![0xa5u8; 16 * 1024 * 1024 + 1];

    let signature = key.sign(&message);
    public_key.verify(&message, &signature).unwrap();

    *message.last_mut().unwrap() ^= 1;
    assert!(public_key.verify(&message, &signature).is_err());
}
