//! Known-answer and interoperability tests for the JWT signing algorithms.
//!
//! Sources:
//!
//! * RFC 6979 Appendix A.2.5, A.2.6 and A.2.7 (deterministic ECDSA).
//!   <https://www.rfc-editor.org/rfc/rfc6979>
//! * NIST CAVP FIPS 186-4 ECDSA test vectors (`SigVer.rsp` from
//!   `186-4ecdsatestvectors.zip`). The P-256/SHA-256, P-384/SHA-384 and
//!   P-521/SHA-512 groups are vendored in `jwt/testdata/nist-ecdsa-sigver.json`.
//!   <https://csrc.nist.gov/projects/cryptographic-algorithm-validation-program/digital-signatures>
//! * Google Wycheproof test vectors, already vendored under
//!   `crypto/testdata/wycheproof/testvectors_v1/` (Apache-2.0).
//!   <https://github.com/google/wycheproof>
//! * `lestrrat-go/jwx` ES384 compact JWT interop vector (MIT licensed).
//!   <https://github.com/lestrrat-go/jwx/blob/develop/v2/jws/jws_test.go>
//!
//! RFC 7520 (the JOSE Cookbook) does not contain an ES384 example, so the
//! official ECDSA coverage here is RFC 6979 plus the NIST CAVP vectors.
#![cfg(all(feature = "std", not(target_arch = "wasm32")))]

use std::path::Path;

use crypto::{
    curve448::ed448,
    curve25519::ed25519,
    mldsa::{MlDsa44PublicKey, MlDsa65PublicKey, MlDsa87PublicKey},
    p256, p384, p521,
};
use jwt::{Algorithm, Jwk, Key, RsaPublicKey, SecretKey, Signer, TokenType, Verifier, VerifyOptions};

fn wycheproof(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crypto/testdata/wycheproof/testvectors_v1")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
}

fn hex_bytes(text: &str) -> Vec<u8> {
    hex::decode(text).unwrap()
}

fn fixed<const N: usize>(text: &str) -> [u8; N] {
    hex::decode_array::<N>(text.as_bytes()).unwrap()
}

/// Decodes a big-endian integer whose leading zeroes may have been omitted.
fn padded<const N: usize>(text: &str) -> [u8; N] {
    let bytes = if text.len().is_multiple_of(2) {
        hex::decode(text).unwrap()
    } else {
        hex::decode(format!("0{text}")).unwrap()
    };
    assert!(bytes.len() <= N, "integer does not fit in {N} bytes");
    let mut out = [0u8; N];
    out[N - bytes.len()..].copy_from_slice(&bytes);
    out
}

fn check_result(expected: &str, safe: bool, context: impl core::fmt::Display) {
    match expected {
        "valid" => assert!(safe, "{context}: expected signature to verify"),
        "invalid" => assert!(!safe, "{context}: expected signature to be rejected"),
        "acceptable" => {}
        other => panic!("{context}: unknown Wycheproof result {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// RFC 6979 deterministic ECDSA vectors
// ---------------------------------------------------------------------------

#[test]
fn rfc6979_p256_verification() {
    let public = p256::PublicKey::from_x_y(
        &fixed::<32>("60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB6"),
        &fixed::<32>("7903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299"),
    )
    .unwrap();

    for (message, r, s) in [
        (
            b"sample".as_slice(),
            "EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716",
            "F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8",
        ),
        (
            b"test".as_slice(),
            "F1ABB023518351CD71D881567B1EA663ED3EFCF6C5132B354F28D3B0B7D38367",
            "019F4113742A2B14BD25926B49C649155F267E60D3814B4C0CC84250E46F0083",
        ),
    ] {
        let mut signature = [0u8; 64];
        signature[..32].copy_from_slice(&fixed::<32>(r));
        signature[32..].copy_from_slice(&fixed::<32>(s));
        Verifier::verify(&public, message, &signature).unwrap();
    }
}

#[test]
fn rfc6979_p384_signing() {
    let secret = p384::SecretKey::from_bytes(&fixed::<48>(
        "6B9D3DAD2E1B8C1C05B19875B6659F4DE23C3B667BF297BA9AA47740787137D896D5724E4C70A825F872C9EA60D2EDF5",
    ))
    .unwrap();

    // The RFC 6979 signatures are not canonical low-s; `crypto` emits the
    // low-s counterpart, so `s` is `n - s` for both messages.
    for (message, expected) in [
        (
            b"sample".as_slice(),
            "94EDBB92A5ECB8AAD4736E56C691916B3F88140666CE9FA73D64C4EA95AD133C\
             81A648152E44ACF96E36DD1E80FABE466610B514EA0E87315E01BF24D9FCEC70\
             ECF18BF5E69DBAD9A727EA302393848FB4F04C6CD0423FDC7169525094629EAB",
        ),
        (
            b"test".as_slice(),
            "8203B63D3C853E8D77227FB377BCF7B7B772E97892A80F36AB775D509D7A5FEB\
             0542A7F0812998DA8F1DD3CA3CF023DB222F89FBB72BD275BC50BA507C9031B2\
             1741F94B7A1649E444E71E6EDCFE09FEEDA66EAE426701132DB096E8860A83CE",
        ),
    ] {
        let signature = Signer::sign(&secret, message).unwrap();
        assert_eq!(signature.as_ref(), &fixed::<96>(expected)[..]);
        Verifier::verify(&secret.public_key(), message, signature.as_ref()).unwrap();
    }
}

#[test]
fn rfc6979_p521_signing() {
    let secret = p521::SecretKey::from_bytes(&padded::<66>(
        "0FAD06DAA62BA3B25D2FB40133DA757205DE67F5BB0018FEE8C86E1B68C7E75CAA896EB32F1F47C70855836A6D16FCC\
         1466F6D8FBEC67DB89EC0C08B0E996B83538",
    ))
    .unwrap();

    for (message, r, s) in [
        (
            b"sample".as_slice(),
            "0C328FAFCBD79DD77850370C46325D987CB525569FB63C5D3BC53950E6D4C5F174E25A1EE9017B5D450606ADD152B534\
             931D7D4E8455CC91F9B15BF05EC36E377FA",
            "0617CCE7CF5064806C467F678D3B4080D6F1CC50AF26CA209417308281B68AF282623EAA63E5B5C0723D8B8C37FF0777\
             B1A20F8CCB1DCCC43997F1EE0E44DA4A67A",
        ),
        (
            b"test".as_slice(),
            "13E99020ABF5CEE7525D16B69B229652AB6BDF2AFFCAEF38773B4B7D08725F10CDB93482FDCC54EDCEE91ECA4166B2A7\
             C6265EF0CE2BD7051B7CEF945BABD47EE6D",
            // RFC 6979 gives the high-s form; `crypto` emits the canonical
            // low-s counterpart `n - s`.
            "00042FFEC398B558634C67B6AD86E931CFE39915831747F97D879529F067081875E0871C978DF9BB9587CC2B53E22900\
             2DAEEEA20EC39FEFE7398BF4A1C063538726",
        ),
    ] {
        let mut expected = [0u8; 132];
        expected[..66].copy_from_slice(&padded::<66>(r));
        expected[66..].copy_from_slice(&padded::<66>(s));

        let signature = Signer::sign(&secret, message).unwrap();
        assert_eq!(signature.as_ref(), &expected[..]);
        Verifier::verify(&secret.public_key(), message, signature.as_ref()).unwrap();
    }
}

// ---------------------------------------------------------------------------
// NIST CAVP FIPS 186-4 ECDSA SigVer
// ---------------------------------------------------------------------------

#[test]
fn nist_cavp_ecdsa_sigver() {
    const VECTORS: &str = include_str!("../testdata/nist-ecdsa-sigver.json");
    let data: json::Value<'_> = json::from_str(VECTORS).unwrap();

    let mut total_valid = 0u32;
    let mut total_invalid = 0u32;

    for group in data["groups"].as_array().unwrap() {
        let curve = group["curve"].as_str().unwrap();
        let mut valid = 0u32;
        let mut invalid = 0u32;

        for (index, test) in group["tests"].as_array().unwrap().iter().enumerate() {
            let message = hex_bytes(test["msg"].as_str().unwrap());
            let expected = test["valid"].as_bool().unwrap();

            let safe = match curve {
                "P-256" => {
                    let public = p256::PublicKey::from_x_y(
                        &padded::<32>(test["qx"].as_str().unwrap()),
                        &padded::<32>(test["qy"].as_str().unwrap()),
                    )
                    .unwrap();
                    let mut signature = [0u8; 64];
                    signature[..32].copy_from_slice(&padded::<32>(test["r"].as_str().unwrap()));
                    signature[32..].copy_from_slice(&padded::<32>(test["s"].as_str().unwrap()));
                    Verifier::verify(&public, &message, &signature).is_ok()
                }
                "P-384" => {
                    let public = p384::PublicKey::from_x_y(
                        &padded::<48>(test["qx"].as_str().unwrap()),
                        &padded::<48>(test["qy"].as_str().unwrap()),
                    )
                    .unwrap();
                    let mut signature = [0u8; 96];
                    signature[..48].copy_from_slice(&padded::<48>(test["r"].as_str().unwrap()));
                    signature[48..].copy_from_slice(&padded::<48>(test["s"].as_str().unwrap()));
                    Verifier::verify(&public, &message, &signature).is_ok()
                }
                "P-521" => {
                    let public = p521::PublicKey::from_x_y(
                        &padded::<66>(test["qx"].as_str().unwrap()),
                        &padded::<66>(test["qy"].as_str().unwrap()),
                    )
                    .unwrap();
                    let mut signature = [0u8; 132];
                    signature[..66].copy_from_slice(&padded::<66>(test["r"].as_str().unwrap()));
                    signature[66..].copy_from_slice(&padded::<66>(test["s"].as_str().unwrap()));
                    Verifier::verify(&public, &message, &signature).is_ok()
                }
                other => panic!("unexpected NIST curve {other}"),
            };

            if expected {
                assert!(safe, "NIST CAVP {curve} case {index}: expected valid signature");
                valid += 1;
            } else {
                assert!(!safe, "NIST CAVP {curve} case {index}: expected invalid signature");
                invalid += 1;
            }
        }

        assert!(valid > 0, "NIST CAVP {curve}: no valid vectors");
        assert!(invalid > 0, "NIST CAVP {curve}: no invalid vectors");
        total_valid += valid;
        total_invalid += invalid;
    }

    assert!(total_valid > 0 && total_invalid > 0);
}

// ---------------------------------------------------------------------------
// Wycheproof ECDSA P1363 (raw r || s, exactly the JOSE encoding)
// ---------------------------------------------------------------------------

fn ecdsa_p1363_vectors<V: Verifier>(file: &str, parse: impl Fn(&[u8]) -> Option<V>) {
    let text = wycheproof(file);
    let data: json::Value<'_> = json::from_str(&text).unwrap();

    let mut valid = 0u32;
    let mut invalid = 0u32;

    for group in data["testGroups"].as_array().unwrap() {
        let public = hex_bytes(group["publicKey"]["uncompressed"].as_str().unwrap());
        let public = parse(&public).unwrap_or_else(|| panic!("{file}: invalid public key"));

        for test in group["tests"].as_array().unwrap() {
            let message = hex_bytes(test["msg"].as_str().unwrap());
            let signature = hex_bytes(test["sig"].as_str().unwrap());
            let tc_id = test["tcId"].as_u64().unwrap();
            let safe = Verifier::verify(&public, &message, &signature).is_ok();
            let result = test["result"].as_str().unwrap();
            check_result(result, safe, format_args!("{file} tcId={tc_id}"));
            match result {
                "valid" => valid += 1,
                "invalid" => invalid += 1,
                _ => {}
            }
        }
    }

    assert!(valid > 0, "{file}: no valid vectors");
    assert!(invalid > 0, "{file}: no invalid vectors");
}

#[test]
fn wycheproof_ecdsa_p256_p1363() {
    ecdsa_p1363_vectors("ecdsa_secp256r1_sha256_p1363_test.json", |bytes| {
        p256::PublicKey::from_bytes(bytes).ok()
    });
}

#[test]
fn wycheproof_ecdsa_p384_p1363() {
    ecdsa_p1363_vectors("ecdsa_secp384r1_sha384_p1363_test.json", |bytes| {
        p384::PublicKey::from_bytes(bytes).ok()
    });
}

#[test]
fn wycheproof_ecdsa_p521_p1363() {
    ecdsa_p1363_vectors("ecdsa_secp521r1_sha512_p1363_test.json", |bytes| {
        p521::PublicKey::from_bytes(bytes).ok()
    });
}

#[test]
fn key_p384_verifies_wycheproof() {
    let text = wycheproof("ecdsa_secp384r1_sha384_p1363_test.json");
    let data: json::Value<'_> = json::from_str(&text).unwrap();

    for group in data["testGroups"].as_array().unwrap() {
        let bytes = hex_bytes(group["publicKey"]["uncompressed"].as_str().unwrap());
        let public = p384::PublicKey::from_bytes(&bytes).unwrap();
        let jwk = Jwk::from(&public);
        let key = Key::try_from(&jwk).unwrap();
        assert_eq!(Verifier::algorithm(&key), Algorithm::ES384);

        for test in group["tests"].as_array().unwrap() {
            let message = hex_bytes(test["msg"].as_str().unwrap());
            let signature = hex_bytes(test["sig"].as_str().unwrap());
            let safe = Verifier::verify(&key, &message, &signature).is_ok();
            check_result(
                test["result"].as_str().unwrap(),
                safe,
                format_args!("Key::P384Public tcId={}", test["tcId"].as_u64().unwrap()),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Wycheproof EdDSA
// ---------------------------------------------------------------------------

fn eddsa_vectors<V: Verifier>(file: &str, parse: impl Fn(&[u8]) -> Option<V>) {
    let text = wycheproof(file);
    let data: json::Value<'_> = json::from_str(&text).unwrap();

    let mut valid = 0u32;
    let mut invalid = 0u32;

    for group in data["testGroups"].as_array().unwrap() {
        let public = hex_bytes(group["publicKey"]["pk"].as_str().unwrap());
        let Some(public) = parse(&public) else {
            // Wycheproof includes groups with deliberately invalid public keys.
            // Those cannot be represented by the JWT key types, so skip them.
            continue;
        };

        for test in group["tests"].as_array().unwrap() {
            let message = hex_bytes(test["msg"].as_str().unwrap());
            let signature = hex_bytes(test["sig"].as_str().unwrap());
            let tc_id = test["tcId"].as_u64().unwrap();
            let safe = Verifier::verify(&public, &message, &signature).is_ok();
            let result = test["result"].as_str().unwrap();
            check_result(result, safe, format_args!("{file} tcId={tc_id}"));
            match result {
                "valid" => valid += 1,
                "invalid" => invalid += 1,
                _ => {}
            }
        }
    }

    assert!(valid > 0, "{file}: no valid vectors");
    assert!(invalid > 0, "{file}: no invalid vectors");
}

#[test]
fn wycheproof_ed25519() {
    eddsa_vectors("ed25519_test.json", |bytes| {
        let bytes: [u8; 32] = bytes.try_into().ok()?;
        ed25519::PublicKey::from_bytes(&bytes).ok()
    });
}

#[test]
fn wycheproof_ed448() {
    eddsa_vectors("ed448_test.json", |bytes| {
        let bytes: [u8; 57] = bytes.try_into().ok()?;
        ed448::PublicKey::from_bytes(&bytes).ok()
    });
}

// ---------------------------------------------------------------------------
// Wycheproof HMAC
// ---------------------------------------------------------------------------

fn hmac_vectors(file: &str, algorithm: Algorithm, tag_len: usize) {
    let text = wycheproof(file);
    let data: json::Value<'_> = json::from_str(&text).unwrap();

    let mut valid = 0u32;
    let mut invalid = 0u32;
    let mut skipped = 0u32;

    for group in data["testGroups"].as_array().unwrap() {
        for test in group["tests"].as_array().unwrap() {
            let key = hex_bytes(test["key"].as_str().unwrap());
            let tag = hex_bytes(test["tag"].as_str().unwrap());

            // JWT requires HMAC keys of at least 16 bytes and does not support
            // truncated tags. Wycheproof includes both; skip cases that do not
            // map onto an HS* algorithm.
            if key.len() < 16 || tag.len() != tag_len {
                skipped += 1;
                continue;
            }

            let message = hex_bytes(test["msg"].as_str().unwrap());
            let key = SecretKey::new(algorithm, &key);
            let tc_id = test["tcId"].as_u64().unwrap();
            let safe = Verifier::verify(&key, &message, &tag).is_ok();
            let result = test["result"].as_str().unwrap();
            check_result(result, safe, format_args!("{file} tcId={tc_id}"));

            if safe {
                let produced = Signer::sign(&key, &message).unwrap();
                assert_eq!(produced.as_ref(), tag.as_slice(), "{file} tcId={tc_id}: MAC mismatch");
            }

            match result {
                "valid" => valid += 1,
                "invalid" => invalid += 1,
                _ => {}
            }
        }
    }

    assert!(valid > 0, "{file}: no valid vectors");
    assert!(invalid > 0, "{file}: no invalid vectors");
    assert!(
        skipped > 0,
        "{file}: expected some short-key or truncated-tag cases to be skipped"
    );
}

#[test]
fn wycheproof_hmac_sha256() {
    hmac_vectors("hmac_sha256_test.json", Algorithm::HS256, 32);
}

#[test]
fn wycheproof_hmac_sha384() {
    hmac_vectors("hmac_sha384_test.json", Algorithm::HS384, 48);
}

#[test]
fn wycheproof_hmac_sha512() {
    hmac_vectors("hmac_sha512_test.json", Algorithm::HS512, 64);
}

// ---------------------------------------------------------------------------
// Wycheproof ML-DSA
// ---------------------------------------------------------------------------

fn mldsa_vectors<V: Verifier>(file: &str, parse: impl Fn(&[u8]) -> Option<V>) {
    let text = wycheproof(file);
    let data: json::Value<'_> = json::from_str(&text).unwrap();

    let mut valid = 0u32;
    let mut invalid = 0u32;
    let mut skipped_context = 0u32;

    for group in data["testGroups"].as_array().unwrap() {
        let public = hex_bytes(group["publicKey"].as_str().unwrap());
        let Some(public) = parse(&public) else {
            continue;
        };

        for test in group["tests"].as_array().unwrap() {
            // JWS has no ML-DSA context string, so only the vectors with an
            // absent or empty context apply to this crate.
            if let Some(ctx) = test["ctx"].as_str()
                && !ctx.is_empty()
            {
                skipped_context += 1;
                continue;
            }

            let message = hex_bytes(test["msg"].as_str().unwrap());
            let signature = hex_bytes(test["sig"].as_str().unwrap());
            let tc_id = test["tcId"].as_u64().unwrap();
            let safe = Verifier::verify(&public, &message, &signature).is_ok();
            let result = test["result"].as_str().unwrap();
            check_result(result, safe, format_args!("{file} tcId={tc_id}"));
            match result {
                "valid" => valid += 1,
                "invalid" => invalid += 1,
                _ => {}
            }
        }
    }

    assert!(valid > 0, "{file}: no valid vectors");
    assert!(invalid > 0, "{file}: no invalid vectors");
    assert!(skipped_context > 0, "{file}: expected non-empty-context vectors to be skipped");
}

#[test]
fn wycheproof_mldsa44() {
    mldsa_vectors("mldsa_44_verify_test.json", |bytes| MlDsa44PublicKey::try_from(bytes).ok());
}

#[test]
fn wycheproof_mldsa65() {
    mldsa_vectors("mldsa_65_verify_test.json", |bytes| MlDsa65PublicKey::try_from(bytes).ok());
}

#[test]
fn wycheproof_mldsa87() {
    mldsa_vectors("mldsa_87_verify_test.json", |bytes| MlDsa87PublicKey::try_from(bytes).ok());
}

// ---------------------------------------------------------------------------
// Wycheproof RSA PKCS#1 v1.5 and PSS
// ---------------------------------------------------------------------------

fn rsa_vectors(file: &str, algorithm: Algorithm) {
    let text = wycheproof(file);
    let data: json::Value<'_> = json::from_str(&text).unwrap();

    let mut valid = 0u32;
    let mut invalid = 0u32;

    for group in data["testGroups"].as_array().unwrap() {
        let public = hex_bytes(group["publicKeyAsn"].as_str().unwrap());
        let public = RsaPublicKey::from_pkcs1_der(&public, algorithm).unwrap();

        for test in group["tests"].as_array().unwrap() {
            let message = hex_bytes(test["msg"].as_str().unwrap());
            let signature = hex_bytes(test["sig"].as_str().unwrap());
            let tc_id = test["tcId"].as_u64().unwrap();
            let safe = Verifier::verify(&public, &message, &signature).is_ok();
            let result = test["result"].as_str().unwrap();
            check_result(result, safe, format_args!("{file} tcId={tc_id}"));
            match result {
                "valid" => valid += 1,
                "invalid" => invalid += 1,
                _ => {}
            }
        }
    }

    assert!(valid > 0, "{file}: no valid vectors");
    assert!(invalid > 0, "{file}: no invalid vectors");
}

#[test]
fn wycheproof_rsa_pkcs1() {
    rsa_vectors("rsa_signature_2048_sha256_test.json", Algorithm::RS256);
    rsa_vectors("rsa_signature_2048_sha384_test.json", Algorithm::RS384);
    rsa_vectors("rsa_signature_2048_sha512_test.json", Algorithm::RS512);
}

#[test]
fn wycheproof_rsa_pss() {
    rsa_vectors("rsa_pss_2048_sha256_mgf1_32_test.json", Algorithm::PS256);
    rsa_vectors("rsa_pss_2048_sha384_mgf1_48_test.json", Algorithm::PS384);
    rsa_vectors("rsa_pss_4096_sha512_mgf1_64_test.json", Algorithm::PS512);
}

// ---------------------------------------------------------------------------
// Independent implementation interop
// ---------------------------------------------------------------------------

/// ES384 compact JWT from `lestrrat-go/jwx` (`TestDecode_ES384Compact_NoSigTrim`).
const JWX_ES384_TOKEN: &str = concat!(
    "eyJhbGciOiJFUzM4NCIsInR5cCI6IkpXVCIsImtpZCI6IjE5MzFmZTQ0YmFhMWNhZTkyZWUzNzYzOTQ0",
    "MDU1OGMwODdlMTRlNjk5ZWU5NjVhM2Q1OGU1MmU2NGY4MDE0NWIifQ.",
    "eyJpc3MiOiJicmt0LWNsaS0xLjAuN3ByZTEiLCJpYXQiOjE0ODQ2OTU1MjAsImp0aSI6IjgxYjczY2Y3In0.",
    "DdFi0KmPHSv4PfIMGcWGMSRLmZsfRPQ3muLFW6Ly2HpiLFFQWZ0VEanyrFV263wjlp3udfedgw_vrBLz3XC8CkbvCo_xeHMzaTr_yfhjoheSj8gWRLwB-22rOnUX_M0A"
);

const JWX_ES384_JWK: &str = r#"{
    "kty": "EC",
    "kid": "1931fe44baa1cae92ee37639440558c087e14e699ee965a3d58e52e64f80145b",
    "use": "sig",
    "alg": "ES384",
    "crv": "P-384",
    "x": "YHVZ4gc1RDoqxKm4NzaN_Y1r7R7h3RM3JMteC478apSKUiLVb4UNytqWaLoE6ygH",
    "y": "CRKSqP-aYTIsqJfg_wZEEYUayUR5JhZaS2m4NLk2t1DfXZgfApAJ2lBO0vWKnUMp"
}"#;

#[test]
fn jwx_es384_compact_interop() {
    let jwk: Jwk = json::from_str(JWX_ES384_JWK).unwrap();
    let key = Key::try_from(&jwk).unwrap();
    assert!(matches!(key, Key::P384Public(_)));

    let header = jwt::parse_header(JWX_ES384_TOKEN).unwrap();
    assert_eq!(header.alg, Algorithm::ES384);
    assert_eq!(header.typ, TokenType::JWT);

    let options = VerifyOptions {
        exp: false,
        nbf: false,
        clock: None,
        ..Default::default()
    };
    let claims: json::OwnedValue = jwt::parse_and_verify(&key, &header, JWX_ES384_TOKEN, &options).unwrap();
    assert_eq!(claims["iss"].as_str(), Some("brkt-cli-1.0.7pre1"));
    assert_eq!(claims["jti"].as_str(), Some("81b73cf7"));

    // The same token verifies through the concrete P-384 public key.
    let public = p384::PublicKey::try_from(&jwk).unwrap();
    let claims: json::OwnedValue = jwt::parse_and_verify(&public, &header, JWX_ES384_TOKEN, &options).unwrap();
    assert_eq!(claims["iss"].as_str(), Some("brkt-cli-1.0.7pre1"));
}
