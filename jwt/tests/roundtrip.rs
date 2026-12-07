#![cfg(feature = "std")]

use crypto::{
    curve448::ed448,
    curve25519::ed25519,
    mldsa::{
        MlDsa44Ed25519Sha512PublicKey, MlDsa44Ed25519Sha512SecretKey, MlDsa44PublicKey, MlDsa44SecretKey,
        MlDsa65Ed25519Sha512PublicKey, MlDsa65Ed25519Sha512SecretKey, MlDsa65PublicKey, MlDsa65SecretKey,
        MlDsa87Ed448Shake256PublicKey, MlDsa87Ed448Shake256SecretKey, MlDsa87PublicKey, MlDsa87SecretKey,
    },
    p256, p384, p521,
};
use jwt::*;
use small_collections::SmallString;

fn claims() -> json::OwnedValue {
    json::json!({ "sub": "user123", "exp": 9999999999_u64, "nbf": 0_u64 }).into()
}

fn assert_sign_verify<V: Verifier>(signing_key: &dyn Signer, verifying_key: &V, alg: Algorithm) {
    let header = Header {
        alg,
        ..Default::default()
    };
    let token = sign(signing_key, &header, &claims()).unwrap();
    let parsed_header = parse_header(&token).unwrap();
    assert_eq!(parsed_header.alg, alg);

    let verified: json::OwnedValue =
        parse_and_verify(verifying_key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));
}

#[test]
fn ed448_roundtrip() {
    let secret_key = ed448::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::Ed448);
}

#[test]
fn p384_roundtrip() {
    let secret_key = p384::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::ES384);
}

#[test]
fn p521_roundtrip() {
    let secret_key = p521::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::ES512);
}

fn sign_p256(secret_key: &p256::SecretKey, header: &Header, claims: &json::OwnedValue) -> String {
    let header_base64 = base64::encode(json::to_string(header).as_bytes(), base64::Alphabet::UrlNoPadding);
    let claims_base64 = base64::encode(json::to_string(claims).as_bytes(), base64::Alphabet::UrlNoPadding);
    let signing_input = format!("{header_base64}.{claims_base64}");
    let signature = secret_key.sign(signing_input.as_bytes()).unwrap();
    format!("{signing_input}.{}", base64::encode(signature, base64::Alphabet::UrlNoPadding))
}

#[test]
fn p256_verification_only() {
    let secret_key = p256::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    let header = Header {
        alg: Algorithm::ES256,
        ..Default::default()
    };

    // P-256 signing is no longer exposed by JWT, but externally produced ES256
    // tokens must still verify.
    let token = sign_p256(&secret_key, &header, &claims());
    let parsed_header = parse_header(&token).unwrap();
    let verified: json::OwnedValue =
        parse_and_verify(&public_key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));

    // A JWK containing private P-256 material still decodes as a public key and
    // can verify, but cannot sign.
    let mut jwk = Jwk::from(&public_key);
    if let JwkCrypto::Ec {
        d, ..
    } = &mut jwk.crypto
    {
        *d = Some(secret_key.to_bytes().into());
    }
    let key = Key::try_from(&jwk).unwrap();
    assert!(matches!(key, Key::P256Public(_)));
    assert!(!key.is_secret_key());
    parse_and_verify::<json::OwnedValue>(&key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert!(matches!(sign(&key, &header, &claims()), Err(Error::InvalidKey)));
}

fn sign_ed25519(secret_key: &ed25519::SecretKey, header: &Header, claims: &json::OwnedValue) -> String {
    let header_base64 = base64::encode(json::to_string(header).as_bytes(), base64::Alphabet::UrlNoPadding);
    let claims_base64 = base64::encode(json::to_string(claims).as_bytes(), base64::Alphabet::UrlNoPadding);
    let signing_input = format!("{header_base64}.{claims_base64}");
    let signature = secret_key.sign(signing_input.as_bytes());
    format!("{signing_input}.{}", base64::encode(signature, base64::Alphabet::UrlNoPadding))
}

#[test]
fn ed25519_verification_only() {
    let secret_key = ed25519::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    let header = Header {
        alg: Algorithm::EdDSA,
        ..Default::default()
    };

    // Ed25519 signing is no longer exposed by JWT, but externally produced
    // Ed25519 tokens must still verify.
    let token = sign_ed25519(&secret_key, &header, &claims());
    let parsed_header = parse_header(&token).unwrap();
    let verified: json::OwnedValue =
        parse_and_verify(&public_key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));

    // A JWK containing private Ed25519 material still decodes as a public key
    // and can verify, but cannot sign.
    let mut jwk = Jwk::from(&public_key);
    if let JwkCrypto::Okp {
        d, ..
    } = &mut jwk.crypto
    {
        *d = Some(secret_key.to_bytes().into());
    }
    let key = Key::try_from(&jwk).unwrap();
    assert!(matches!(key, Key::Ed25519Public(_)));
    assert!(!key.is_secret_key());
    parse_and_verify::<json::OwnedValue>(&key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert!(matches!(sign(&key, &header, &claims()), Err(Error::InvalidKey)));
}

#[test]
fn p384_public_verify() {
    let secret_key = p384::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    let header = Header {
        alg: Algorithm::ES384,
        ..Default::default()
    };
    let token = sign(&secret_key, &header, &claims()).unwrap();

    let parsed_header = parse_header(&token).unwrap();
    assert_eq!(parsed_header.alg, Algorithm::ES384);

    let verified: json::OwnedValue =
        parse_and_verify(&public_key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));
}

#[test]
fn p384_tampered_token_is_rejected() {
    let secret_key = p384::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    let header = Header {
        alg: Algorithm::ES384,
        ..Default::default()
    };
    let token = sign(&secret_key, &header, &claims()).unwrap();

    let mut tampered = token.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });

    let parsed_header = parse_header(&tampered).unwrap();
    let result: Result<json::OwnedValue, _> =
        parse_and_verify(&public_key, &parsed_header, &tampered, &VerifyOptions::default());
    assert!(result.is_err());
}

#[test]
fn hmac_sha256_roundtrip() {
    let key = [7u8; 32];
    let signing_key = SecretKey::new(Algorithm::HS256, &key);
    assert_sign_verify(&signing_key, &signing_key, Algorithm::HS256);
}

#[test]
fn hmac_sha384_roundtrip() {
    let key = [7u8; 32];
    let signing_key = SecretKey::new(Algorithm::HS384, &key);
    assert_sign_verify(&signing_key, &signing_key, Algorithm::HS384);
}

#[test]
fn hmac_sha512_roundtrip() {
    let key = [7u8; 32];
    let signing_key = SecretKey::new(Algorithm::HS512, &key);
    assert_sign_verify(&signing_key, &signing_key, Algorithm::HS512);
}

#[test]
fn hmac_short_key_is_rejected() {
    let key = [7u8; 8];
    let header = Header {
        alg: Algorithm::HS256,
        ..Default::default()
    };

    assert!(matches!(
        sign(&SecretKey::new(Algorithm::HS256, &key), &header, &claims()),
        Err(Error::InvalidKey)
    ));
}

#[test]
fn non_mac_algorithm_is_rejected() {
    let key = [7u8; 32];
    let header = Header {
        alg: Algorithm::ES256,
        ..Default::default()
    };

    assert!(matches!(
        sign(&SecretKey::new(Algorithm::ES256, &key), &header, &claims()),
        Err(Error::InvalidKey)
    ));
}

#[test]
fn mldsa44_roundtrip() {
    let secret_key = MlDsa44SecretKey::new(&[1u8; 32]);
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::MlDsa44);
}

#[test]
fn mldsa65_roundtrip() {
    let secret_key = MlDsa65SecretKey::new(&[2u8; 32]);
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::MlDsa65);
}

#[test]
fn mldsa87_roundtrip() {
    let secret_key = MlDsa87SecretKey::new(&[3u8; 32]);
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::MlDsa87);
}

#[test]
fn mldsa44_ed25519_roundtrip() {
    let secret_key = MlDsa44Ed25519Sha512SecretKey::new(&[4u8; 64]);
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::MlDsa44Ed25519);
}

#[test]
fn mldsa65_ed25519_roundtrip() {
    let secret_key = MlDsa65Ed25519Sha512SecretKey::new(&[5u8; 64]);
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::MlDsa65Ed25519);
}

#[test]
fn mldsa87_ed448_roundtrip() {
    let secret_key = MlDsa87Ed448Shake256SecretKey::new(&[6u8; 89]);
    let public_key = secret_key.public_key();
    assert_sign_verify(&secret_key, &public_key, Algorithm::MlDsa87Ed448);
}

#[test]
fn tampered_token_is_rejected() {
    let secret_key = ed448::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();
    let header = Header {
        alg: Algorithm::Ed448,
        ..Default::default()
    };
    let token = sign(&secret_key, &header, &claims()).unwrap();

    let mut tampered = token.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });

    let parsed_header = parse_header(&tampered).unwrap();
    let result: Result<json::OwnedValue, _> =
        parse_and_verify(&public_key, &parsed_header, &tampered, &VerifyOptions::default());
    assert!(result.is_err());
}

#[test]
fn jwk_roundtrip_ed25519() {
    let secret_key = ed25519::SecretKey::generate().unwrap();

    let public_jwk = Jwk::from(&secret_key.public_key());
    assert_eq!(public_jwk.algorithm, Algorithm::EdDSA);
    let json = json::to_string(&public_jwk);
    assert!(json.contains(r#""crv":"Ed25519""#), "{json}");

    let public_key = ed25519::PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let decoded: Jwk = json::from_str(&json).unwrap();
    let public_key = ed25519::PublicKey::try_from(&decoded).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());
}

#[test]
fn jwk_roundtrip_ed448() {
    let secret_key = ed448::SecretKey::generate().unwrap();

    let public_jwk = Jwk::from(&secret_key.public_key());
    assert_eq!(public_jwk.algorithm, Algorithm::Ed448);
    let json = json::to_string(&public_jwk);
    assert!(json.contains(r#""crv":"Ed448""#), "{json}");

    let public_key = ed448::PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let decoded: Jwk = json::from_str(&json).unwrap();
    assert_eq!(decoded.algorithm, Algorithm::Ed448);
    let public_key = ed448::PublicKey::try_from(&decoded).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_key2 = ed448::SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.to_bytes(), secret_key.to_bytes());
}

#[test]
fn jwk_roundtrip_p256() {
    let secret_key = p256::SecretKey::generate().unwrap();

    let public_jwk = Jwk::from(&secret_key.public_key());
    assert_eq!(public_jwk.algorithm, Algorithm::ES256);
    let json = json::to_string(&public_jwk);
    assert!(json.contains(r#""crv":"P-256""#), "{json}");

    let public_key = p256::PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let decoded: Jwk = json::from_str(&json).unwrap();
    let public_key = p256::PublicKey::try_from(&decoded).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());
}

#[test]
fn jwk_roundtrip_p384() {
    let secret_key = p384::SecretKey::generate().unwrap();

    let public_jwk = Jwk::from(&secret_key.public_key());
    assert_eq!(public_jwk.algorithm, Algorithm::ES384);

    let json = json::to_string(&public_jwk);
    assert!(json.contains(r#""crv":"P-384""#), "{json}");
    assert!(!json.contains(r#""d":"#), "{json}");

    let public_key = p384::PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_json = json::to_string(&secret_jwk);
    assert!(secret_json.contains(r#""crv":"P-384""#), "{secret_json}");
    assert!(secret_json.contains(r#""d":"#), "{secret_json}");

    let secret_key2 = p384::SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.to_bytes(), secret_key.to_bytes());

    let decoded: Jwk = json::from_str(&secret_json).unwrap();
    let secret_key3 = p384::SecretKey::try_from(&decoded).unwrap();
    assert_eq!(secret_key3.to_bytes(), secret_key.to_bytes());
}

#[test]
fn jwk_roundtrip_p521() {
    let secret_key = p521::SecretKey::generate().unwrap();

    let public_jwk = Jwk::from(&secret_key.public_key());
    assert_eq!(public_jwk.algorithm, Algorithm::ES512);

    let json = json::to_string(&public_jwk);
    assert!(json.contains(r#""crv":"P-521""#), "{json}");

    let public_key = p521::PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_key2 = p521::SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.to_bytes(), secret_key.to_bytes());
}

#[test]
fn jwk_roundtrip_oct() {
    let key = [7u8; 32];
    let message = b"message";

    for algorithm in [Algorithm::HS256, Algorithm::HS384, Algorithm::HS512] {
        let jwk = Jwk::from(&SecretKey::new(algorithm, &key));
        assert_eq!(jwk.algorithm, algorithm);

        let signature = SecretKey::new(algorithm, &key).sign(message).unwrap();
        let recovered = SecretKey::try_from(&jwk).unwrap();
        assert!(recovered.verify(message, signature.as_ref()).is_ok(), "{algorithm}");
    }
}

#[test]
fn jwk_roundtrip_mldsa44() {
    let secret_key = MlDsa44SecretKey::new(&[1u8; 32]);

    let public_jwk = Jwk::from(&secret_key.public_key());
    let public_key = MlDsa44PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_key2 = MlDsa44SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.public_key().to_bytes(), secret_key.public_key().to_bytes());

    let json = json::to_string(&secret_jwk);
    assert!(json.contains(r#""kty":"AKP""#), "{json}");
    assert!(json.contains(r#""alg":"ML-DSA-44""#), "{json}");
    assert!(json.contains(r#""pub":"#), "{json}");
    assert!(json.contains(r#""priv":"#), "{json}");
}

#[test]
fn jwk_roundtrip_mldsa65() {
    let secret_key = MlDsa65SecretKey::new(&[2u8; 32]);

    let public_jwk = Jwk::from(&secret_key.public_key());
    let public_key = MlDsa65PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_key2 = MlDsa65SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.public_key().to_bytes(), secret_key.public_key().to_bytes());

    let json = json::to_string(&secret_jwk);
    assert!(json.contains(r#""kty":"AKP""#), "{json}");
    assert!(json.contains(r#""alg":"ML-DSA-65""#), "{json}");
}

#[test]
fn jwk_roundtrip_mldsa87() {
    let secret_key = MlDsa87SecretKey::new(&[3u8; 32]);

    let public_jwk = Jwk::from(&secret_key.public_key());
    let public_key = MlDsa87PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_key2 = MlDsa87SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.public_key().to_bytes(), secret_key.public_key().to_bytes());

    let json = json::to_string(&secret_jwk);
    assert!(json.contains(r#""kty":"AKP""#), "{json}");
    assert!(json.contains(r#""alg":"ML-DSA-87""#), "{json}");
    assert!(json.contains(r#""pub":"#), "{json}");
    assert!(json.contains(r#""priv":"#), "{json}");
}

#[test]
fn jwk_roundtrip_mldsa44_ed25519() {
    let secret_key = MlDsa44Ed25519Sha512SecretKey::new(&[4u8; 64]);

    let public_jwk = Jwk::from(&secret_key.public_key());
    let public_key = MlDsa44Ed25519Sha512PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_key2 = MlDsa44Ed25519Sha512SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.public_key().to_bytes(), secret_key.public_key().to_bytes());

    let json = json::to_string(&secret_jwk);
    assert!(json.contains(r#""kty":"AKP""#), "{json}");
    assert!(json.contains(r#""alg":"ML-DSA-44-Ed25519""#), "{json}");
    assert!(json.contains(r#""pub":"#), "{json}");
    assert!(json.contains(r#""priv":"#), "{json}");

    let decoded: Jwk = json::from_str(&json).unwrap();
    assert_eq!(decoded.algorithm, Algorithm::MlDsa44Ed25519);
    let decoded_key = MlDsa44Ed25519Sha512SecretKey::try_from(&decoded).unwrap();
    assert_eq!(decoded_key.public_key().to_bytes(), secret_key.public_key().to_bytes());
}

#[test]
fn jwk_roundtrip_mldsa65_ed25519() {
    let secret_key = MlDsa65Ed25519Sha512SecretKey::new(&[5u8; 64]);

    let public_jwk = Jwk::from(&secret_key.public_key());
    let public_key = MlDsa65Ed25519Sha512PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_key2 = MlDsa65Ed25519Sha512SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.public_key().to_bytes(), secret_key.public_key().to_bytes());

    let json = json::to_string(&secret_jwk);
    assert!(json.contains(r#""alg":"ML-DSA-65-Ed25519""#), "{json}");
}

#[test]
fn jwk_roundtrip_mldsa87_ed448() {
    let secret_key = MlDsa87Ed448Shake256SecretKey::new(&[6u8; 89]);

    let public_jwk = Jwk::from(&secret_key.public_key());
    let public_key = MlDsa87Ed448Shake256PublicKey::try_from(&public_jwk).unwrap();
    assert_eq!(public_key.to_bytes(), secret_key.public_key().to_bytes());

    let secret_jwk = Jwk::from(&secret_key);
    let secret_key2 = MlDsa87Ed448Shake256SecretKey::try_from(&secret_jwk).unwrap();
    assert_eq!(secret_key2.public_key().to_bytes(), secret_key.public_key().to_bytes());

    let json = json::to_string(&secret_jwk);
    assert!(json.contains(r#""alg":"ML-DSA-87-Ed448""#), "{json}");
    assert!(json.contains(r#""pub":"#), "{json}");
    assert!(json.contains(r#""priv":"#), "{json}");
}

#[test]
fn jwk_wrong_algorithm_is_rejected() {
    let secret_key = ed25519::SecretKey::generate().unwrap();
    let jwk = Jwk::from(&secret_key.public_key());

    assert!(SecretKey::try_from(&jwk).is_err());
}

#[test]
fn algorithm_display_roundtrips() {
    for alg in [
        Algorithm::HS256,
        Algorithm::HS384,
        Algorithm::HS512,
        Algorithm::EdDSA,
        Algorithm::Ed448,
        Algorithm::ES256,
        Algorithm::ES384,
        Algorithm::ES512,
        Algorithm::MlDsa44,
        Algorithm::MlDsa65,
        Algorithm::MlDsa87,
        Algorithm::MlDsa44Ed25519,
        Algorithm::MlDsa65Ed25519,
        Algorithm::MlDsa87Ed448,
        Algorithm::RS256,
        Algorithm::RS384,
        Algorithm::RS512,
        Algorithm::PS256,
        Algorithm::PS384,
        Algorithm::PS512,
    ] {
        assert_eq!(alg.to_string().parse::<Algorithm>().unwrap(), alg);
    }
}

fn assert_key_roundtrip(signing_key: &dyn Signer, jwk: &Jwk, alg: Algorithm) {
    let key = Key::try_from(jwk).unwrap();
    assert_eq!(Verifier::algorithm(&key), alg);
    assert_eq!(Signer::algorithm(&key), alg);

    let header = Header {
        alg,
        ..Default::default()
    };
    let token = sign(signing_key, &header, &claims()).unwrap();
    let parsed_header = parse_header(&token).unwrap();
    let verified: json::OwnedValue = parse_and_verify(&key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));
}

#[test]
fn key_decodes_ed25519() {
    let secret_key = ed25519::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();

    let public_jwk = Jwk::from(&public_key);
    let key = Key::try_from(&public_jwk).unwrap();
    assert!(matches!(key, Key::Ed25519Public(_)));
    assert_eq!(Verifier::algorithm(&key), Algorithm::EdDSA);
    assert!(!key.is_secret_key());

    let header = Header {
        alg: Algorithm::EdDSA,
        ..Default::default()
    };
    let token = sign_ed25519(&secret_key, &header, &claims());
    let parsed_header = parse_header(&token).unwrap();
    let verified: json::OwnedValue = parse_and_verify(&key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));

    // Private Ed25519 material is ignored for signing but does not prevent
    // the public key from being recovered.
    let mut jwk = Jwk::from(&public_key);
    if let JwkCrypto::Okp {
        d, ..
    } = &mut jwk.crypto
    {
        *d = Some(secret_key.to_bytes().into());
    }
    assert!(matches!(Key::try_from(&jwk).unwrap(), Key::Ed25519Public(_)));
}

#[test]
fn key_decodes_ed448() {
    let secret_key = ed448::SecretKey::generate().unwrap();

    assert!(matches!(Key::try_from(&Jwk::from(&secret_key)).unwrap(), Key::Ed448Secret(_)));
    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key.public_key())).unwrap(),
        Key::Ed448Public(_)
    ));

    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key), Algorithm::Ed448);
    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key.public_key()), Algorithm::Ed448);
}

#[test]
fn key_decodes_p256() {
    let secret_key = p256::SecretKey::generate().unwrap();
    let public_key = secret_key.public_key();

    let public_jwk = Jwk::from(&public_key);
    let key = Key::try_from(&public_jwk).unwrap();
    assert!(matches!(key, Key::P256Public(_)));
    assert_eq!(Verifier::algorithm(&key), Algorithm::ES256);
    assert!(!key.is_secret_key());

    let header = Header {
        alg: Algorithm::ES256,
        ..Default::default()
    };
    let token = sign_p256(&secret_key, &header, &claims());
    let parsed_header = parse_header(&token).unwrap();
    let verified: json::OwnedValue = parse_and_verify(&key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));

    // Private P-256 material is ignored for signing but does not prevent the
    // public key from being recovered.
    let mut jwk = Jwk::from(&public_key);
    if let JwkCrypto::Ec {
        d, ..
    } = &mut jwk.crypto
    {
        *d = Some(secret_key.to_bytes().into());
    }
    assert!(matches!(Key::try_from(&jwk).unwrap(), Key::P256Public(_)));
}

#[test]
fn key_decodes_p384() {
    let secret_key = p384::SecretKey::generate().unwrap();

    let public_jwk = Jwk::from(&secret_key.public_key());
    let public_key = Key::try_from(&public_jwk).unwrap();
    assert!(matches!(public_key, Key::P384Public(_)));
    assert_eq!(Verifier::algorithm(&public_key), Algorithm::ES384);
    assert!(!public_key.is_secret_key());

    let secret_jwk = Jwk::from(&secret_key);
    let key = Key::try_from(&secret_jwk).unwrap();
    assert!(matches!(key, Key::P384Secret(_)));
    assert_eq!(Verifier::algorithm(&key), Algorithm::ES384);
    assert_eq!(Signer::algorithm(&key), Algorithm::ES384);
    assert!(key.is_secret_key());

    let header = Header {
        alg: Algorithm::ES384,
        ..Default::default()
    };
    let token = sign(&key, &header, &claims()).unwrap();
    let parsed_header = parse_header(&token).unwrap();
    let verified: json::OwnedValue = parse_and_verify(&key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));

    let verified: json::OwnedValue =
        parse_and_verify(&public_key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));

    let wrong_header = Header {
        alg: Algorithm::ES512,
        ..Default::default()
    };
    assert!(matches!(sign(&key, &wrong_header, &claims()), Err(Error::InvalidKey)));
}

#[test]
fn key_malformed_p384_secret_is_rejected() {
    let jwk = Jwk {
        kid: Default::default(),
        r#use: KeyUse::Sign,
        algorithm: Algorithm::ES384,
        crypto: JwkCrypto::Ec {
            curve: EcCurve::P384,
            x: small_collections::SmallVec::from_slice(&[0u8; 48]),
            y: small_collections::SmallVec::from_slice(&[0u8; 48]),
            d: Some(small_collections::SmallVec::from_slice(&[0u8; 32])),
        },
    };

    assert!(matches!(Key::try_from(&jwk), Err(Error::InvalidKey)));
    assert!(p384::SecretKey::try_from(&jwk).is_err());
}

#[test]
fn key_decodes_p521() {
    let secret_key = p521::SecretKey::generate().unwrap();

    assert!(matches!(Key::try_from(&Jwk::from(&secret_key)).unwrap(), Key::P521Secret(_)));
    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key.public_key())).unwrap(),
        Key::P521Public(_)
    ));

    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key), Algorithm::ES512);
    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key.public_key()), Algorithm::ES512);
}

#[test]
fn key_decodes_oct() {
    let key_bytes = [7u8; 32];

    for algorithm in [Algorithm::HS256, Algorithm::HS384, Algorithm::HS512] {
        let secret_key = SecretKey::new(algorithm, &key_bytes);
        let jwk = Jwk::from(&secret_key);

        assert!(matches!(Key::try_from(&jwk).unwrap(), Key::Secret(_)));
        assert_key_roundtrip(&secret_key, &jwk, algorithm);
    }
}

#[test]
fn key_decodes_mldsa44() {
    let secret_key = MlDsa44SecretKey::new(&[1u8; 32]);

    assert!(matches!(Key::try_from(&Jwk::from(&secret_key)).unwrap(), Key::MlDsa44Secret(_)));
    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key.public_key())).unwrap(),
        Key::MlDsa44Public(_)
    ));

    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key), Algorithm::MlDsa44);
    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key.public_key()), Algorithm::MlDsa44);
}

#[test]
fn key_decodes_mldsa65() {
    let secret_key = MlDsa65SecretKey::new(&[2u8; 32]);

    assert!(matches!(Key::try_from(&Jwk::from(&secret_key)).unwrap(), Key::MlDsa65Secret(_)));
    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key.public_key())).unwrap(),
        Key::MlDsa65Public(_)
    ));

    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key), Algorithm::MlDsa65);
    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key.public_key()), Algorithm::MlDsa65);
}

#[test]
fn key_decodes_mldsa87() {
    let secret_key = MlDsa87SecretKey::new(&[3u8; 32]);

    assert!(matches!(Key::try_from(&Jwk::from(&secret_key)).unwrap(), Key::MlDsa87Secret(_)));
    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key.public_key())).unwrap(),
        Key::MlDsa87Public(_)
    ));

    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key), Algorithm::MlDsa87);
    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key.public_key()), Algorithm::MlDsa87);
}

#[test]
fn key_decodes_mldsa44_ed25519() {
    let secret_key = MlDsa44Ed25519Sha512SecretKey::new(&[4u8; 64]);

    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key)).unwrap(),
        Key::MlDsa44Ed25519Secret(_)
    ));
    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key.public_key())).unwrap(),
        Key::MlDsa44Ed25519Public(_)
    ));

    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key), Algorithm::MlDsa44Ed25519);
    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key.public_key()), Algorithm::MlDsa44Ed25519);
}

#[test]
fn key_decodes_mldsa65_ed25519() {
    let secret_key = MlDsa65Ed25519Sha512SecretKey::new(&[5u8; 64]);

    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key)).unwrap(),
        Key::MlDsa65Ed25519Secret(_)
    ));
    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key.public_key())).unwrap(),
        Key::MlDsa65Ed25519Public(_)
    ));

    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key), Algorithm::MlDsa65Ed25519);
    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key.public_key()), Algorithm::MlDsa65Ed25519);
}

#[test]
fn key_decodes_mldsa87_ed448() {
    let secret_key = MlDsa87Ed448Shake256SecretKey::new(&[6u8; 89]);

    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key)).unwrap(),
        Key::MlDsa87Ed448Secret(_)
    ));
    assert!(matches!(
        Key::try_from(&Jwk::from(&secret_key.public_key())).unwrap(),
        Key::MlDsa87Ed448Public(_)
    ));

    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key), Algorithm::MlDsa87Ed448);
    assert_key_roundtrip(&secret_key, &Jwk::from(&secret_key.public_key()), Algorithm::MlDsa87Ed448);
}

#[test]
fn key_enum_size_is_bounded() {
    assert!(
        core::mem::size_of::<Key<'_>>() < 32 * 1024,
        "Key grew to {} bytes; box any large new variant",
        core::mem::size_of::<Key<'_>>()
    );
}

#[test]
fn key_secret_signs_and_verifies() {
    let secret_key = ed448::SecretKey::generate().unwrap();
    let jwk = Jwk::from(&secret_key);
    let key = Key::try_from(&jwk).unwrap();

    let header = Header {
        alg: Algorithm::Ed448,
        ..Default::default()
    };
    let token = sign(&key, &header, &claims()).unwrap();
    let parsed_header = parse_header(&token).unwrap();
    let verified: json::OwnedValue = parse_and_verify(&key, &parsed_header, &token, &VerifyOptions::default()).unwrap();
    assert_eq!(verified["sub"].as_str(), Some("user123"));
}

#[test]
fn key_public_only_cannot_sign() {
    let secret_key = ed25519::SecretKey::generate().unwrap();
    let jwk = Jwk::from(&secret_key.public_key());
    let key = Key::try_from(&jwk).unwrap();

    let header = Header {
        alg: Algorithm::EdDSA,
        ..Default::default()
    };
    assert!(matches!(sign(&key, &header, &claims()), Err(Error::InvalidKey)));
}

#[test]
fn key_malformed_ec_key_is_rejected() {
    // A P-521 JWK whose coordinates are too short to be valid affine values
    // must be rejected instead of silently truncated.
    let jwk = Jwk {
        kid: Default::default(),
        r#use: KeyUse::Sign,
        algorithm: Algorithm::ES512,
        crypto: JwkCrypto::Ec {
            curve: EcCurve::P521,
            x: small_collections::SmallVec::from_slice(&[0u8; 32]),
            y: small_collections::SmallVec::from_slice(&[0u8; 32]),
            d: None,
        },
    };

    assert!(matches!(Key::try_from(&jwk), Err(Error::InvalidKey)));
}

#[test]
fn key_malformed_ed448_key_is_rejected() {
    // An Ed448 JWK whose public key is Ed25519-sized must not be truncated.
    let jwk = Jwk {
        kid: Default::default(),
        r#use: KeyUse::Sign,
        algorithm: Algorithm::Ed448,
        crypto: JwkCrypto::Okp {
            curve: OkpCurve::Ed448,
            x: small_collections::SmallVec::from_slice(&[0u8; 32]),
            d: None,
        },
    };

    assert!(matches!(Key::try_from(&jwk), Err(Error::InvalidKey)));
    assert!(ed448::PublicKey::try_from(&jwk).is_err());
}

#[test]
fn key_malformed_composite_key_is_rejected() {
    let jwk = Jwk {
        kid: Default::default(),
        r#use: KeyUse::Sign,
        algorithm: Algorithm::MlDsa65Ed25519,
        crypto: JwkCrypto::Akp {
            pub_key: small_collections::SmallVec::from_slice(&[0u8; 4]),
            private_key: None,
        },
    };

    assert!(matches!(Key::try_from(&jwk), Err(Error::InvalidKey)));
    assert!(MlDsa65Ed25519Sha512PublicKey::try_from(&jwk).is_err());
}

#[test]
fn key_akp_with_wrong_algorithm_is_rejected() {
    let jwk = Jwk {
        kid: Default::default(),
        r#use: KeyUse::Sign,
        algorithm: Algorithm::ES256,
        crypto: JwkCrypto::Akp {
            pub_key: small_collections::SmallVec::from_slice(&[0u8; 4]),
            private_key: None,
        },
    };

    assert!(matches!(Key::try_from(&jwk), Err(Error::InvalidKey)));
}

// ---------------------------------------------------------------------------
// Wire-format regressions: `SmallString` must serialize as a plain JSON
// string, never as a tagged enum exposing its inline/heap representation.
// ---------------------------------------------------------------------------

#[test]
fn header_serializes_small_strings_as_plain_json_strings() {
    let header = Header {
        alg: Algorithm::EdDSA,
        cty: Some(SmallString::from_str("JWT")),
        kid: Some(SmallString::from_str("key-1")),
        x5t: Some(SmallString::from_str("thumbprint")),
        x5t_s256: Some(SmallString::from_str("sha256-thumbprint")),
        ..Default::default()
    };

    let json = json::to_string(&header);
    assert!(json.contains(r#""cty":"JWT""#), "{json}");
    assert!(json.contains(r#""kid":"key-1""#), "{json}");
    assert!(json.contains(r#""x5t":"thumbprint""#), "{json}");
    assert!(json.contains(r#""x5t#S256":"sha256-thumbprint""#), "{json}");
    assert!(!json.contains("Inline"), "{json}");
    assert!(!json.contains("Heap"), "{json}");

    let back: Header = json::from_str(&json).unwrap();
    assert_eq!(back, header);
}

#[test]
fn registered_claims_serialize_small_strings_as_plain_json_strings() {
    let claims = RegisteredClaims {
        iss: Some(SmallString::from_str("issuer")),
        sub: Some(SmallString::from_str("subject")),
        aud: Some(SmallString::from_str("audience")),
        exp: Some(9_999_999_999),
        nbf: None,
        iat: None,
        jti: Some(SmallString::from_str("id-1")),
    };

    let json = json::to_string(&claims);
    assert!(json.contains(r#""iss":"issuer""#), "{json}");
    assert!(json.contains(r#""sub":"subject""#), "{json}");
    assert!(json.contains(r#""aud":"audience""#), "{json}");
    assert!(json.contains(r#""jti":"id-1""#), "{json}");
    assert!(!json.contains("Inline"), "{json}");

    let back: RegisteredClaims = json::from_str(&json).unwrap();
    assert_eq!(back, claims);
}

#[test]
fn jwk_kid_serializes_as_plain_json_string() {
    let secret_key = p256::SecretKey::generate().unwrap();
    let mut public_jwk = Jwk::from(&secret_key.public_key());
    public_jwk.kid = SmallString::from_str("kid-123");

    let json = json::to_string(&public_jwk);
    assert!(json.contains(r#""kid":"kid-123""#), "{json}");
    assert!(!json.contains("Inline"), "{json}");
}

// ---------------------------------------------------------------------------
// Time-check arithmetic at the edges of the clock range.
// ---------------------------------------------------------------------------

struct FixedClock(u64);

impl Clock for FixedClock {
    fn now(&self) -> u64 {
        self.0
    }
}

#[test]
fn exp_check_does_not_underflow_before_the_epoch() {
    // A clock at the Unix epoch and a non-zero drift used to make
    // `now - drift` underflow, panicking in overflow-checks builds.
    let secret = [7u8; 32];
    let key = SecretKey::new(Algorithm::HS256, &secret);
    let header = Header {
        alg: Algorithm::HS256,
        ..Default::default()
    };
    let token = sign(&key, &header, &json::json!({ "exp": 1u64 })).unwrap();
    let parsed = parse_header(&token).unwrap();

    let clock = FixedClock(0);
    let options = VerifyOptions {
        allowed_time_drift: core::time::Duration::from_secs(30),
        exp: true,
        nbf: false,
        clock: Some(&clock),
        ..Default::default()
    };

    // The token is not expired: `exp` is after the saturated lower bound.
    let verified: json::OwnedValue = parse_and_verify(&key, &parsed, &token, &options).unwrap();
    assert_eq!(verified["exp"].as_u64(), Some(1));
}

#[test]
fn nbf_check_does_not_overflow_near_u64_max() {
    // A clock near `u64::MAX` plus a drift used to wrap `now + drift` to a
    // tiny value, which rejected every token (and panicked with overflow
    // checks enabled).
    let secret = [7u8; 32];
    let key = SecretKey::new(Algorithm::HS256, &secret);
    let header = Header {
        alg: Algorithm::HS256,
        ..Default::default()
    };
    let token = sign(&key, &header, &json::json!({ "nbf": 1u64 })).unwrap();
    let parsed = parse_header(&token).unwrap();

    let clock = FixedClock(u64::MAX);
    let options = VerifyOptions {
        allowed_time_drift: core::time::Duration::from_secs(30),
        exp: false,
        nbf: true,
        clock: Some(&clock),
        ..Default::default()
    };

    let verified: json::OwnedValue = parse_and_verify(&key, &parsed, &token, &options).unwrap();
    assert_eq!(verified["nbf"].as_u64(), Some(1));
}
