#![cfg(all(feature = "alloc", feature = "random"))]

use cose::{
    Algorithm, Curve, Error, Header, HeaderValue, KeyBuilder, KeyType, Label, Sign1, Sign1Builder, VerifyOptions,
    YCoordinate,
};
use crypto::{curve448::ed448, mldsa::MlDsa44Ed25519Sha512SecretKey, p256};

fn key() -> (ed448::SecretKey, ed448::PublicKey) {
    let secret = ed448::SecretKey::generate().unwrap();
    let public = secret.public_key();
    (secret, public)
}

#[test]
fn crit_must_be_understood() {
    let (secret, public) = key();
    let protected = Header::builder()
        .algorithm(Algorithm::Ed448)
        .critical(Label::from(100))
        .value(Label::from(100), HeaderValue::Text("private"))
        .build_protected()
        .unwrap();
    let token = Sign1Builder::new()
        .protected(protected)
        .payload(b"hello")
        .sign(&secret)
        .unwrap();
    let message = Sign1::from_slice(&token).unwrap();

    assert!(matches!(
        message.verify(&public, b"", &VerifyOptions::default()),
        Err(Error::UnknownCriticalHeader)
    ));

    let understood = [Label::from(100)];
    message
        .verify(
            &public,
            b"",
            &VerifyOptions {
                understood_header_labels: &understood,
                ..Default::default()
            },
        )
        .unwrap();
}

#[test]
fn crit_without_matching_parameter_is_rejected() {
    let result = Header::builder()
        .algorithm(Algorithm::Ed448)
        .critical(Label::from(100))
        .build_protected();
    assert!(matches!(result, Err(Error::InvalidHeader)));
}

#[test]
fn crit_in_unprotected_is_rejected() {
    let result = Header::builder().critical(Label::from(100)).build_unprotected();
    assert!(matches!(result, Err(Error::CriticalHeaderNotProtected)));
}

#[test]
fn duplicate_across_buckets_is_rejected() {
    let protected = Header::builder().algorithm(Algorithm::Ed448).build_protected().unwrap();
    let unprotected = Header::builder()
        .algorithm(Algorithm::Ed448)
        .build_unprotected()
        .unwrap();
    assert!(matches!(cose::Headers::new(protected, unprotected), Err(Error::DuplicateLabel)));
}

#[test]
fn require_protected_alg() {
    let (secret, public) = key();
    let unprotected = Header::builder()
        .algorithm(Algorithm::Ed448)
        .build_unprotected()
        .unwrap();
    let token = Sign1Builder::new()
        .unprotected(unprotected)
        .payload(b"hello")
        .sign(&secret)
        .unwrap();
    let message = Sign1::from_slice(&token).unwrap();
    message.verify(&public, b"", &VerifyOptions::default()).unwrap();
    assert!(matches!(
        message.verify(
            &public,
            b"",
            &VerifyOptions {
                require_protected_alg: true,
                ..Default::default()
            }
        ),
        Err(Error::AlgorithmNotProtected)
    ));
}

#[test]
fn allowed_algorithms() {
    let (secret, public) = key();
    let protected = Header::builder().algorithm(Algorithm::Ed448).build_protected().unwrap();
    let token = Sign1Builder::new()
        .protected(protected)
        .payload(b"hello")
        .sign(&secret)
        .unwrap();
    let message = Sign1::from_slice(&token).unwrap();
    let allowed = [Algorithm::ES256];
    assert!(matches!(
        message.verify(
            &public,
            b"",
            &VerifyOptions {
                allowed_algorithms: Some(&allowed),
                ..Default::default()
            }
        ),
        Err(Error::AlgorithmNotAllowed(_))
    ));
}

#[test]
fn wrong_tag_and_trailing_bytes() {
    let (secret, _) = key();
    let protected = Header::builder().algorithm(Algorithm::Ed448).build_protected().unwrap();
    let token = Sign1Builder::new()
        .protected(protected)
        .payload(b"hello")
        .sign(&secret)
        .unwrap();

    // Change the tag from 18 (0xd2) to 98 (0xd8 0x62) by replacing the first byte.
    let mut wrong = token.clone();
    wrong[0] = 0xd8;
    wrong.insert(1, 0x62);
    assert!(matches!(Sign1::from_slice(&wrong), Err(Error::WrongTag { .. })));

    let mut trailing = token;
    trailing.push(0);
    assert!(matches!(Sign1::from_slice(&trailing), Err(Error::TrailingBytes)));
}

#[test]
fn compressed_and_private_only_ec2_keys() {
    let secret = p256::SecretKey::generate().unwrap();
    let public = secret.public_key();
    let (x, y) = public.x_y();
    let sign = y[31] & 1 == 1;
    let mut key_buf = [0u8; 128];
    let key = KeyBuilder::new(KeyType::Ec2)
        .algorithm(Algorithm::ESP256)
        .ec2(Curve::P256, &x, YCoordinate::Sign(sign))
        .build_into(&mut key_buf)
        .unwrap();
    let recovered = p256::PublicKey::try_from(&key).unwrap();
    assert_eq!(recovered.to_bytes(), public.to_bytes());

    let mut key_buf = [0u8; 128];
    let key = KeyBuilder::new(KeyType::Ec2)
        .algorithm(Algorithm::ESP256)
        .ec2_private(Curve::P256, &secret.to_bytes())
        .build_into(&mut key_buf)
        .unwrap();
    let recovered = p256::PublicKey::try_from(&key).unwrap();
    assert_eq!(recovered.to_bytes(), public.to_bytes());
}

#[test]
fn empty_cose_key_is_rejected() {
    assert!(matches!(CoseKey::from_slice(&[]), Err(Error::InvalidStructure)));
}

use cose::CoseKey;

#[test]
fn header_builder_bytes() {
    let header = Header::builder()
        .algorithm(Algorithm::ES256)
        .key_id(b"11")
        .build_unprotected()
        .unwrap();
    assert_eq!(header.as_bytes(), hex::decode("A2012604423131").unwrap());
}

#[test]
fn ed448_and_composite_algorithm_identifiers() {
    assert_eq!(Algorithm::Ed448.as_i64(), -53);
    assert_eq!(Algorithm::from_i64(-53), Algorithm::Ed448);
    assert_eq!(Algorithm::Ed448.name(), Some("Ed448"));
    assert_eq!("Ed448".parse::<Algorithm>().unwrap(), Algorithm::Ed448);

    assert_eq!(Curve::Ed448.as_i64(), 7);
    assert_eq!(Curve::from_i64(7), Curve::Ed448);
    assert_eq!(Curve::Ed448.name(), Some("Ed448"));
    assert_eq!(Curve::Ed448.key_size(), Some(57));

    assert_eq!(Algorithm::MlDsa44Ed25519.as_i64(), -58);
    assert_eq!(Algorithm::from_i64(-58), Algorithm::MlDsa44Ed25519);
    assert_eq!(Algorithm::MlDsa44Ed25519.name(), Some("ML-DSA-44-Ed25519"));
    assert_eq!("ML-DSA-44-Ed25519".parse::<Algorithm>().unwrap(), Algorithm::MlDsa44Ed25519);

    assert!(Algorithm::Ed448.is_signature());
    assert!(Algorithm::MlDsa44Ed25519.is_signature());
    assert_eq!(Algorithm::Ed448.signature_len(), Some(114));
    assert_eq!(Algorithm::MlDsa44Ed25519.signature_len(), Some(2484));
}

#[test]
fn ed448_key_validation_rejects_wrong_sizes_and_points() {
    let secret = ed448::SecretKey::generate().unwrap();
    let public = secret.public_key();
    let mut short = [0u8; 32];
    short.copy_from_slice(&public.to_bytes()[..32]);

    let key = KeyBuilder::new(KeyType::Okp)
        .algorithm(Algorithm::Ed448)
        .okp(Curve::Ed448, &short)
        .build();
    assert!(matches!(key, Err(Error::InvalidKey)));

    let key = KeyBuilder::new(KeyType::Okp)
        .algorithm(Algorithm::Ed448)
        .okp(Curve::Ed448, &[0u8; 57])
        .build();
    assert!(matches!(key, Err(Error::InvalidKey)));

    let key = KeyBuilder::new(KeyType::Okp)
        .algorithm(Algorithm::Ed25519)
        .okp(Curve::Ed448, &public.to_bytes())
        .build();
    assert!(matches!(key, Err(Error::UnsupportedAlgorithm(_))));
}

#[test]
fn composite_key_validation_rejects_wrong_sizes() {
    let secret = MlDsa44Ed25519Sha512SecretKey::new(&[4u8; 64]);
    let public = secret.public_key();

    let key = KeyBuilder::new(KeyType::Akp)
        .algorithm(Algorithm::MlDsa44Ed25519)
        .akp(Algorithm::MlDsa44Ed25519, &public.to_bytes()[..32])
        .build();
    assert!(matches!(key, Err(Error::InvalidKey)));

    let key = KeyBuilder::new(KeyType::Akp)
        .algorithm(Algorithm::MlDsa44Ed25519)
        .akp_private(Algorithm::MlDsa44Ed25519, &[0u8; 32])
        .build();
    assert!(matches!(key, Err(Error::InvalidKey)));
}
