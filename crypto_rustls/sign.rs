//! Private key loading and signing for rustls.
//!
//! Implements [`rustls::crypto::KeyProvider`] for the private key types this
//! provider supports:
//!
//! * ECDSA on P-384 (PKCS#8 or SEC1) with `ECDSA_NISTP384_SHA384`.
//! * ECDSA on P-521 (PKCS#8 or SEC1) with `ECDSA_NISTP521_SHA512`.
//! * ML-DSA-44/65/87 (PKCS#8, RFC 9881 seed form) with `ML_DSA_44/65/87`.
//!
//! P-256 and Ed25519 certificates are still accepted for verification (see
//! [`crate::verify`]), but P-256 and Ed25519 private keys cannot be used for
//! TLS signing by this provider. The minimum signing curve is P-384.
//!
//! Composite ML-DSA private keys are **not** accepted for TLS signing.
//! `draft-ietf-tls-composite-mldsa-00` still assigns the composite
//! `SignatureScheme` code points `TBD4` (P-384), `TBD5` (P-521) and `TBD8`
//! (Ed448), so there is no interoperable TLS scheme to negotiate.
//!
//! RSA private keys are intentionally **not** supported: the `crypto` crate
//! implements RSA verification only. Serving a certificate with an RSA key
//! returns an error; use an ECDSA P-384/P-521 or ML-DSA certificate instead.
//!
//! # P-521 browser compatibility
//!
//! P-521 signing is standardized in RFC 8446
//! (`ecdsa_secp521r1_sha512`, code point `0x0603`) and works with Firefox, but
//! Chrome and Edge (BoringSSL) do not advertise that signature scheme for
//! certificate verification as of December 2026. A server that presents a
//! P-521 certificate therefore fails the handshake in those browsers. Prefer
//! P-384 for public web deployments and use P-521 only for internal or
//! non-browser peers.

use core::fmt;
use std::sync::Arc;

use crypto::{
    encoding::pkcs8::{
        EcPrivateKey, MlDsaPrivateKey, Pkcs8Error, decode_ec_pkcs8_der, decode_ec_sec1_der, decode_ed25519_pkcs8_der,
        decode_mldsa_pkcs8_der, is_mldsa87_ecdsa_p384_sha512_pkcs8_der, is_mldsa87_ecdsa_p521_sha512_pkcs8_der,
        is_mldsa87_ed448_shake256_pkcs8_der, is_rsa_pkcs8_der,
    },
    mldsa::{MlDsa44SecretKey, MlDsa65SecretKey, MlDsa87SecretKey},
};
use rustls::{
    Error, SignatureAlgorithm, SignatureScheme,
    pki_types::{AlgorithmIdentifier, PrivateKeyDer, SubjectPublicKeyInfoDer, alg_id},
    sign::{Signer, SigningKey, public_key_to_spki},
};

/// The [`rustls::crypto::KeyProvider`] used by this provider.
#[derive(Debug)]
pub(crate) struct Provider;

impl rustls::crypto::KeyProvider for Provider {
    fn load_private_key(&self, key_der: PrivateKeyDer<'static>) -> Result<Arc<dyn SigningKey>, Error> {
        match key_der {
            PrivateKeyDer::Pkcs8(der) => load_pkcs8(der.secret_pkcs8_der()),
            PrivateKeyDer::Sec1(der) => load_sec1(der.secret_sec1_der()),
            PrivateKeyDer::Pkcs1(_) => Err(Error::General(
                "RSA private keys are not supported by crypto_rustls; use an ECDSA P-384/P-521 or ML-DSA key".into(),
            )),
            _ => Err(Error::General("unsupported private key format".into())),
        }
    }
}

fn load_pkcs8(der: &[u8]) -> Result<Arc<dyn SigningKey>, Error> {
    if decode_ed25519_pkcs8_der(der).is_ok() {
        return Err(Error::General(
            "Ed25519 private keys are not supported for TLS signing by crypto_rustls; \
             use an ECDSA P-384/P-521 or ML-DSA key. Ed25519 certificates are still verified."
                .into(),
        ));
    }

    if let Ok(key) = decode_ec_pkcs8_der(der) {
        return match key {
            EcPrivateKey::P256(_) => Err(Error::General(
                "P-256 private keys are not supported for TLS signing by crypto_rustls; \
                 use a P-384/P-521 or ML-DSA key. P-256 certificates are still verified."
                    .into(),
            )),
            EcPrivateKey::P384(key) => Ok(Arc::new(EcdsaSigningKey {
                key,
            })),
            EcPrivateKey::P521(key) => Ok(Arc::new(EcdsaSigningKey {
                key,
            })),
        };
    }

    if is_rsa_pkcs8_der(der) {
        return Err(Error::General(
            "RSA private keys are not supported by crypto_rustls; use an ECDSA P-384/P-521 or ML-DSA key".into(),
        ));
    }

    if is_mldsa87_ed448_shake256_pkcs8_der(der) {
        return Err(Error::General(
            "ML-DSA-87+Ed448+SHAKE256 private keys cannot be used for TLS handshakes until \
             a SignatureScheme code point is assigned (draft-ietf-tls-composite-mldsa-00 uses TBD8)"
                .into(),
        ));
    }

    if is_mldsa87_ecdsa_p384_sha512_pkcs8_der(der) {
        return Err(Error::General(
            "ML-DSA-87+ECDSA-P384+SHA512 private keys cannot be used for TLS handshakes until \
             a SignatureScheme code point is assigned (draft-ietf-tls-composite-mldsa-00 uses TBD4)"
                .into(),
        ));
    }

    if is_mldsa87_ecdsa_p521_sha512_pkcs8_der(der) {
        return Err(Error::General(
            "ML-DSA-87+ECDSA-P521+SHA512 private keys cannot be used for TLS handshakes until \
             a SignatureScheme code point is assigned (draft-ietf-tls-composite-mldsa-00 uses TBD5)"
                .into(),
        ));
    }

    match decode_mldsa_pkcs8_der(der) {
        Ok(key) => Ok(Arc::new(MlDsaSigningKey::from(key))),
        Err(Pkcs8Error::MlDsaExpandedKeyNotSupported) => Err(Error::General(
            "ML-DSA private keys stored in expanded form are not supported; \
             provide a seed-form key (RFC 9881)"
                .into(),
        )),
        Err(_) => Err(Error::General(
            "could not parse private key as ECDSA P-384/P-521 or ML-DSA".into(),
        )),
    }
}

fn load_sec1(der: &[u8]) -> Result<Arc<dyn SigningKey>, Error> {
    match decode_ec_sec1_der(der) {
        Ok(EcPrivateKey::P256(_)) => Err(Error::General(
            "P-256 private keys are not supported for TLS signing by crypto_rustls; \
             use a P-384/P-521 or ML-DSA key. P-256 certificates are still verified."
                .into(),
        )),
        Ok(EcPrivateKey::P384(key)) => Ok(Arc::new(EcdsaSigningKey {
            key,
        })),
        Ok(EcPrivateKey::P521(key)) => Ok(Arc::new(EcdsaSigningKey {
            key,
        })),
        Err(_) => Err(Error::General(
            "could not parse SEC1 private key; only ECDSA P-384/P-521 are supported".into(),
        )),
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ECDSA
////////////////////////////////////////////////////////////////////////////////////////////////////

/// An ECDSA curve usable as a signing key.
///
/// This is a local trait, so it can be implemented directly on the (foreign)
/// `crypto` secret-key types. The generic [`EcdsaSigningKey`] implements both
/// rustls's [`SigningKey`] and [`Signer`] for any implementor.
trait EcdsaKey: Clone + Send + Sync + 'static {
    /// The uncompressed SEC1 public-key encoding.
    type PublicBytes: AsRef<[u8]> + Send + Sync + 'static;
    /// The raw `r || s` signature encoding.
    type RawSignature: AsRef<[u8]> + Send + Sync + 'static;

    /// Length of one scalar (`r` or `s`) in bytes.
    const SCALAR_LEN: usize;
    /// The TLS signature scheme this key signs with.
    const SCHEME: SignatureScheme;
    /// The SPKI `AlgorithmIdentifier` of the public key.
    const SPKI_ALG_ID: AlgorithmIdentifier;

    /// Returns the uncompressed SEC1 public-key encoding.
    fn public_bytes(&self) -> Self::PublicBytes;

    /// Signs `message` with the curve's hash, returning the raw `r || s` form.
    fn sign_raw(&self, message: &[u8]) -> Result<Self::RawSignature, Error>;
}

impl EcdsaKey for crypto::p384::SecretKey {
    type PublicBytes = [u8; 97];
    type RawSignature = [u8; 96];

    const SCALAR_LEN: usize = 48;
    const SCHEME: SignatureScheme = SignatureScheme::ECDSA_NISTP384_SHA384;
    const SPKI_ALG_ID: AlgorithmIdentifier = alg_id::ECDSA_P384;

    fn public_bytes(&self) -> [u8; 97] {
        self.public_key().to_bytes()
    }

    fn sign_raw(&self, message: &[u8]) -> Result<[u8; 96], Error> {
        self.sign(message)
            .map_err(|_| Error::General("ECDSA signing failed".into()))
    }
}

impl EcdsaKey for crypto::p521::SecretKey {
    type PublicBytes = [u8; 133];
    type RawSignature = [u8; 132];

    const SCALAR_LEN: usize = 66;
    const SCHEME: SignatureScheme = SignatureScheme::ECDSA_NISTP521_SHA512;
    const SPKI_ALG_ID: AlgorithmIdentifier = alg_id::ECDSA_P521;

    fn public_bytes(&self) -> [u8; 133] {
        self.public_key().to_bytes()
    }

    fn sign_raw(&self, message: &[u8]) -> Result<[u8; 132], Error> {
        self.sign(message)
            .map_err(|_| Error::General("ECDSA signing failed".into()))
    }
}

/// An ECDSA signing key for a curve `K`, usable as both a [`SigningKey`] and a
/// [`Signer`].
struct EcdsaSigningKey<K: EcdsaKey> {
    key: K,
}

impl<K: EcdsaKey> Clone for EcdsaSigningKey<K> {
    fn clone(&self) -> Self {
        Self {
            key: self.key.clone(),
        }
    }
}

impl<K: EcdsaKey> fmt::Debug for EcdsaSigningKey<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct(core::any::type_name::<K>()).finish_non_exhaustive()
    }
}

impl<K: EcdsaKey> SigningKey for EcdsaSigningKey<K> {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        if offered.contains(&K::SCHEME) {
            Some(Box::new(self.clone()))
        } else {
            None
        }
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(public_key_to_spki(&K::SPKI_ALG_ID, self.key.public_bytes()))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        SignatureAlgorithm::ECDSA
    }
}

impl<K: EcdsaKey> Signer for EcdsaSigningKey<K> {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        let raw = self.key.sign_raw(message)?;
        let raw = raw.as_ref();
        Ok(crypto::encoding::ecdsa::encode_signature_der(
            &raw[..K::SCALAR_LEN],
            &raw[K::SCALAR_LEN..],
        ))
    }

    fn scheme(&self) -> SignatureScheme {
        K::SCHEME
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA
////////////////////////////////////////////////////////////////////////////////////////////////////

/// The three supported ML-DSA private key types.
///
/// The expanded key material is large, so each variant is boxed; the signing
/// key wraps it in an [`Arc`] so signers can share it.
#[allow(clippy::large_enum_variant)]
enum MlDsaKey {
    Dsa44(MlDsa44SecretKey),
    Dsa65(MlDsa65SecretKey),
    Dsa87(MlDsa87SecretKey),
}

impl MlDsaKey {
    fn scheme(&self) -> SignatureScheme {
        match self {
            MlDsaKey::Dsa44(_) => SignatureScheme::ML_DSA_44,
            MlDsaKey::Dsa65(_) => SignatureScheme::ML_DSA_65,
            MlDsaKey::Dsa87(_) => SignatureScheme::ML_DSA_87,
        }
    }

    fn alg_id(&self) -> AlgorithmIdentifier {
        match self {
            MlDsaKey::Dsa44(_) => alg_id::ML_DSA_44,
            MlDsaKey::Dsa65(_) => alg_id::ML_DSA_65,
            MlDsaKey::Dsa87(_) => alg_id::ML_DSA_87,
        }
    }

    fn public_key(&self) -> Vec<u8> {
        match self {
            MlDsaKey::Dsa44(key) => key.public_key().to_bytes().to_vec(),
            MlDsaKey::Dsa65(key) => key.public_key().to_bytes().to_vec(),
            MlDsaKey::Dsa87(key) => key.public_key().to_bytes().to_vec(),
        }
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        // RFC 9881 and the TLS 1.3 ML-DSA profile require the pure ML-DSA
        // variant with an empty FIPS 204 context string.
        let signature = match self {
            MlDsaKey::Dsa44(key) => key.sign(message, b"").map(|sig| sig.to_vec()),
            MlDsaKey::Dsa65(key) => key.sign(message, b"").map(|sig| sig.to_vec()),
            MlDsaKey::Dsa87(key) => key.sign(message, b"").map(|sig| sig.to_vec()),
        };
        signature.map_err(|_| Error::General("ML-DSA signing failed".into()))
    }
}

struct MlDsaSigningKey {
    key: Arc<MlDsaKey>,
}

impl From<MlDsaPrivateKey> for MlDsaSigningKey {
    fn from(key: MlDsaPrivateKey) -> Self {
        let key = match key {
            MlDsaPrivateKey::Dsa44(key) => MlDsaKey::Dsa44(key),
            MlDsaPrivateKey::Dsa65(key) => MlDsaKey::Dsa65(key),
            MlDsaPrivateKey::Dsa87(key) => MlDsaKey::Dsa87(key),
        };
        Self {
            key: Arc::new(key),
        }
    }
}

impl fmt::Debug for MlDsaSigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MlDsaSigningKey")
            .field("scheme", &self.key.scheme())
            .finish_non_exhaustive()
    }
}

impl SigningKey for MlDsaSigningKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let scheme = self.key.scheme();
        if offered.contains(&scheme) {
            Some(Box::new(MlDsaSigner {
                key: Arc::clone(&self.key),
                scheme,
            }))
        } else {
            None
        }
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(public_key_to_spki(&self.key.alg_id(), self.key.public_key()))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        // ML-DSA has no dedicated member in the legacy `SignatureAlgorithm`
        // enum; rustls' own provider reports `Unknown(0)` as well.
        SignatureAlgorithm::Unknown(0)
    }
}

struct MlDsaSigner {
    key: Arc<MlDsaKey>,
    scheme: SignatureScheme,
}

impl fmt::Debug for MlDsaSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MlDsaSigner").field("scheme", &self.scheme).finish()
    }
}

impl Signer for MlDsaSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        self.key.sign(message)
    }

    fn scheme(&self) -> SignatureScheme {
        self.scheme
    }
}

#[cfg(test)]
mod tests {
    use crypto::encoding::pkcs8::{
        encode_ed25519_pkcs8_der, encode_p256_pkcs8_der, encode_p384_pkcs8_der, encode_p521_pkcs8_der,
    };
    use rustls::{
        crypto::KeyProvider,
        pki_types::{PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer},
    };

    use super::*;

    fn pkcs8(bytes: Vec<u8>) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(bytes))
    }

    #[test]
    fn rejects_p256_pkcs8_keys_with_a_clear_error() {
        let key = crypto::p256::SecretKey::generate().unwrap();
        let der = encode_p256_pkcs8_der(&key).unwrap().to_vec();
        let error = Provider.load_private_key(pkcs8(der)).unwrap_err();
        let message = format!("{error}");
        assert!(message.contains("P-256"), "unexpected error: {message}");
        assert!(
            message.contains("still verified"),
            "error should explain that P-256 verification remains supported: {message}"
        );
    }

    #[test]
    fn rejects_p256_sec1_keys_with_a_clear_error() {
        // OpenSSL-generated P-256 SEC1 (RFC 5915) key.
        let der = hex::decode(
            "307702010104208fbd48feea9dd12cc421af50e516f39896e5974440bfcb07cdaacfad8f205c52\
             a00a06082a8648ce3d030107a144034200045afbd380cca888a56cd88b51a996a1d7b66381ab\
             2f12bc7b7067cbd6023705056964ace7065f01ac011f1229a51ac8b1715dc2455595652b82\
             8f7a2faffe9c41",
        )
        .unwrap();
        let error = Provider
            .load_private_key(PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der)))
            .unwrap_err();
        let message = format!("{error}");
        assert!(message.contains("P-256"), "unexpected error: {message}");
        assert!(
            message.contains("still verified"),
            "error should explain that P-256 verification remains supported: {message}"
        );
    }

    #[test]
    fn loads_and_signs_with_ecdsa_p384() {
        let key = crypto::p384::SecretKey::generate().unwrap();
        let public = key.public_key().to_bytes();
        let der = encode_p384_pkcs8_der(&key).to_vec();

        let loaded = Provider.load_private_key(pkcs8(der)).unwrap();
        let signer = loaded.choose_scheme(&[SignatureScheme::ECDSA_NISTP384_SHA384]).unwrap();

        let message = b"handshake signature";
        let signature = signer.sign(message).unwrap();
        assert!(
            crate::verify::ECDSA_P384_SHA384
                .verify_signature(&public, message, &signature)
                .is_ok()
        );
    }

    #[test]
    fn loads_and_signs_with_ecdsa_p521() {
        let key = crypto::p521::SecretKey::generate().unwrap();
        let public = key.public_key().to_bytes();
        let der = crypto::encoding::pkcs8::encode_p521_pkcs8_der(&key).to_vec();

        let loaded = Provider.load_private_key(pkcs8(der)).unwrap();
        assert_eq!(loaded.algorithm(), SignatureAlgorithm::ECDSA);

        let signer = loaded.choose_scheme(&[SignatureScheme::ECDSA_NISTP521_SHA512]).unwrap();
        assert_eq!(signer.scheme(), SignatureScheme::ECDSA_NISTP521_SHA512);

        let message = b"handshake signature";
        let signature = signer.sign(message).unwrap();
        assert!(
            crate::verify::ECDSA_P521_SHA512
                .verify_signature(&public, message, &signature)
                .is_ok()
        );
    }

    #[test]
    fn ecdsa_p384_rfc6979_signatures() {
        // RFC 6979 Appendix A.2.6, SHA-384 signatures. The RFC lists high-s
        // values; the provider's canonical low-s values are used here.
        let private = hex::decode_array::<48>(
            b"6b9d3dad2e1b8c1c05b19875b6659f4de23c3b667bf297ba9aa47740787137d8\
              96d5724e4c70a825f872c9ea60d2edf5",
        )
        .unwrap();
        let key = crypto::p384::SecretKey::from_bytes(&private).unwrap();
        let der = encode_p384_pkcs8_der(&key).to_vec();
        let signer = Provider
            .load_private_key(pkcs8(der))
            .unwrap()
            .choose_scheme(&[SignatureScheme::ECDSA_NISTP384_SHA384])
            .unwrap();

        let sample = hex::decode_array::<96>(
            b"94edbb92a5ecb8aad4736e56c691916b3f88140666ce9fa73d64c4ea95ad133c\
              81a648152e44acf96e36dd1e80fabe46\
              6610b514ea0e87315e01bf24d9fcec70ecf18bf5e69dbad9a727ea302393848f\
              b4f04c6cd0423fdc7169525094629eab",
        )
        .unwrap();
        assert_eq!(
            signer.sign(b"sample").unwrap(),
            crypto::encoding::ecdsa::encode_signature_der(&sample[..48], &sample[48..])
        );

        let test = hex::decode_array::<96>(
            b"8203b63d3c853e8d77227fb377bcf7b7b772e97892a80f36ab775d509d7a5feb\
              0542a7f0812998da8f1dd3ca3cf023db\
              222f89fbb72bd275bc50ba507c9031b21741f94b7a1649e444e71e6edcfe09fe\
              eda66eae426701132db096e8860a83ce",
        )
        .unwrap();
        assert_eq!(
            signer.sign(b"test").unwrap(),
            crypto::encoding::ecdsa::encode_signature_der(&test[..48], &test[48..])
        );
    }

    #[test]
    fn ecdsa_p521_rfc6979_signatures() {
        // RFC 6979 Appendix A.2.7, SHA-512 signatures. These are already the
        // canonical low-s values emitted by the provider.
        let private = hex::decode_array::<66>(
            b"00fad06daa62ba3b25d2fb40133da757205de67f5bb0018fee8c86e1b68c7e75c\
              aa896eb32f1f47c70855836a6d16fcc1466f6d8fbec67db89ec0c08b0e996b83\
              538",
        )
        .unwrap();
        let key = crypto::p521::SecretKey::from_bytes(&private).unwrap();
        let der = encode_p521_pkcs8_der(&key).to_vec();
        let signer = Provider
            .load_private_key(pkcs8(der))
            .unwrap()
            .choose_scheme(&[SignatureScheme::ECDSA_NISTP521_SHA512])
            .unwrap();

        let sample = hex::decode_array::<132>(
            b"00c328fafcbd79dd77850370c46325d987cb525569fb63c5d3bc53950e6d4c5f17\
              4e25a1ee9017b5d450606add152b534931d7d4e8455cc91f9b15bf05ec36e377f\
              a00617cce7cf5064806c467f678d3b4080d6f1cc50af26ca209417308281b68af\
              282623eaa63e5b5c0723d8b8c37ff0777b1a20f8ccb1dccc43997f1ee0e44da4a\
              67a",
        )
        .unwrap();
        assert_eq!(
            signer.sign(b"sample").unwrap(),
            crypto::encoding::ecdsa::encode_signature_der(&sample[..66], &sample[66..])
        );

        let test = hex::decode_array::<132>(
            b"013e99020abf5cee7525d16b69b229652ab6bdf2affcaef38773b4b7d08725f10\
              cdb93482fdcc54edcee91eca4166b2a7c6265ef0ce2bd7051b7cef945babd47ee\
              6d00042ffec398b558634c67b6ad86e931cfe39915831747f97d879529f067081\
              875e0871c978df9bb9587cc2b53e229002daeeea20ec39fefe7398bf4a1c06353\
              8726",
        )
        .unwrap();
        assert_eq!(
            signer.sign(b"test").unwrap(),
            crypto::encoding::ecdsa::encode_signature_der(&test[..66], &test[66..])
        );
    }

    #[test]
    fn loads_sec1_p521_private_key() {
        // OpenSSL 3.5 P-521 SEC1 (RFC 5915) key; the same fixture used by the
        // crypto crate's PKCS#8 tests.
        let sec1 = hex::decode(
            "3081dc020101044200888aea1b6e1012db9e44f9d4eb3df4e0843d0803c4c29c4ddb34149ce1adc6315708d975ab27e81e31dbd2296cc742d1be85f3ac02fbd7fbca2a230a73d4912bcba00706052b81040023a18189038186000400f51d32d74db70fc56b4bbd0569a5b08de9387f95262d369b280743a2475a991a2fc9521932de17da0af973c91b434b49772523573b2b64650387b90b28ad1b122801c202d075477278388f2fa2c2a718dba014bc12a2e08788e1c1e00f45be12a17526cb5fd9a64648375bafa4c71f047a25f8356aa9123be5ca8525a45053e91e0002",
        )
        .unwrap();
        let loaded = Provider
            .load_private_key(PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(sec1)))
            .unwrap();
        assert!(
            loaded
                .choose_scheme(&[SignatureScheme::ECDSA_NISTP521_SHA512])
                .is_some()
        );
    }

    #[test]
    fn rejects_ed25519_pkcs8_keys_with_a_clear_error() {
        let key = crypto::curve25519::ed25519::SecretKey::generate().unwrap();
        let der = encode_ed25519_pkcs8_der(&key).to_vec();
        let error = Provider.load_private_key(pkcs8(der)).unwrap_err();
        let message = format!("{error}");
        assert!(message.contains("Ed25519"), "unexpected error: {message}");
        assert!(
            message.contains("still verified"),
            "error should explain that verification remains supported: {message}"
        );
    }

    #[test]
    fn loads_sec1_private_key() {
        // OpenSSL-generated P-384 SEC1 (RFC 5915) key from the crypto crate's
        // test corpus.
        let sec1 = hex::decode(
            "3081a4020101043078eff649cf18e8211af8581aa79c9f3271decb2d416a18b96c4efe305ccba836f34b68cb2138798bf3d07ee6ffb306dca00706052b81040022a164036200049fd48843177dcffdded82c7946bc174bbc14e672bb3f8dfad3b27814b686eb366a2ccdd8e898b397355ae71a09bad802c92f5a4d11a844e28dfa763b5450ff0ae67fa555698cb02121d0457acf44d9ee5d09307fdf1b58f0089d6b43e32c9500",
        )
        .unwrap();
        let loaded = Provider
            .load_private_key(PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(sec1)))
            .unwrap();
        assert!(
            loaded
                .choose_scheme(&[SignatureScheme::ECDSA_NISTP384_SHA384])
                .is_some()
        );
    }

    #[test]
    fn rejects_composite_mldsa87_ed448_keys() {
        let key = crypto::mldsa::MlDsa87Ed448Shake256SecretKey::new(&[7u8; 89]);
        let der = crypto::encoding::pkcs8::encode_mldsa87_ed448_shake256_pkcs8_der(&key);
        let error = Provider.load_private_key(pkcs8(der.to_vec())).unwrap_err();
        assert!(format!("{error}").contains("SignatureScheme"), "unexpected error: {error}");
    }

    #[test]
    fn rejects_composite_mldsa87_ecdsa_keys() {
        let key = crypto::mldsa::MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&[7u8; 32], &[1u8; 48]).unwrap();
        let der = crypto::encoding::pkcs8::encode_mldsa87_ecdsa_p384_sha512_pkcs8_der(&key);
        let error = Provider.load_private_key(pkcs8(der.to_vec())).unwrap_err();
        assert!(format!("{error}").contains("TBD4"), "unexpected error: {error}");

        let key = crypto::mldsa::MlDsa87EcdsaP521Sha512SecretKey::from_seeds(&[7u8; 32], &[1u8; 66]).unwrap();
        let der = crypto::encoding::pkcs8::encode_mldsa87_ecdsa_p521_sha512_pkcs8_der(&key);
        let error = Provider.load_private_key(pkcs8(der.to_vec())).unwrap_err();
        assert!(format!("{error}").contains("TBD5"), "unexpected error: {error}");
    }

    #[test]
    fn rejects_rsa_pkcs1_keys() {
        let der = PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(vec![0x30, 0x00]));
        assert!(Provider.load_private_key(der).is_err());
    }

    #[test]
    fn rejects_rsa_pkcs8_keys_with_a_clear_error() {
        // A minimal PKCS#8 PrivateKeyInfo carrying the rsaEncryption OID and
        // the customary NULL parameters.
        let der = hex::decode("3016020100300d06092a864886f70d010101050004023000").unwrap();
        let err = Provider.load_private_key(pkcs8(der)).unwrap_err();
        assert!(format!("{err}").contains("RSA"), "{err}");
    }

    #[test]
    fn rejects_unparseable_pkcs8() {
        assert!(Provider.load_private_key(pkcs8(vec![0x30, 0x00])).is_err());
    }

    #[test]
    fn choose_scheme_respects_offers() {
        let key = crypto::p384::SecretKey::generate().unwrap();
        let der = encode_p384_pkcs8_der(&key).to_vec();
        let loaded = Provider.load_private_key(pkcs8(der)).unwrap();
        assert!(
            loaded
                .choose_scheme(&[SignatureScheme::ECDSA_NISTP256_SHA256])
                .is_none()
        );
        assert!(
            loaded
                .choose_scheme(&[
                    SignatureScheme::ECDSA_NISTP256_SHA256,
                    SignatureScheme::ECDSA_NISTP384_SHA384
                ])
                .is_some()
        );
    }

    #[test]
    fn loads_and_signs_with_mldsa() {
        use crypto::encoding::pkcs8::{encode_mldsa44_pkcs8_der, encode_mldsa65_pkcs8_der, encode_mldsa87_pkcs8_der};

        use crate::verify::{ML_DSA_44, ML_DSA_65, ML_DSA_87};

        let seed = [3u8; 32];
        let message = b"ml-dsa handshake signature";

        let key = crypto::mldsa::MlDsa44SecretKey::new(&seed);
        let public = key.public_key().to_bytes();
        let der = encode_mldsa44_pkcs8_der(&key).to_vec();
        let loaded = Provider.load_private_key(pkcs8(der)).unwrap();
        assert_eq!(loaded.algorithm(), SignatureAlgorithm::Unknown(0));
        let signer = loaded.choose_scheme(&[SignatureScheme::ML_DSA_44]).unwrap();
        assert_eq!(signer.scheme(), SignatureScheme::ML_DSA_44);
        let signature = signer.sign(message).unwrap();
        assert!(ML_DSA_44.verify_signature(&public, message, &signature).is_ok());

        let key = crypto::mldsa::MlDsa65SecretKey::new(&seed);
        let public = key.public_key().to_bytes();
        let der = encode_mldsa65_pkcs8_der(&key).to_vec();
        let loaded = Provider.load_private_key(pkcs8(der)).unwrap();
        let signer = loaded.choose_scheme(&[SignatureScheme::ML_DSA_65]).unwrap();
        let signature = signer.sign(message).unwrap();
        assert!(ML_DSA_65.verify_signature(&public, message, &signature).is_ok());

        let key = crypto::mldsa::MlDsa87SecretKey::new(&seed);
        let public = key.public_key().to_bytes();
        let der = encode_mldsa87_pkcs8_der(&key).to_vec();
        let loaded = Provider.load_private_key(pkcs8(der)).unwrap();
        let signer = loaded.choose_scheme(&[SignatureScheme::ML_DSA_87]).unwrap();
        let signature = signer.sign(message).unwrap();
        assert!(ML_DSA_87.verify_signature(&public, message, &signature).is_ok());
    }

    #[test]
    fn mldsa_choose_scheme_respects_offers() {
        use crypto::encoding::pkcs8::encode_mldsa65_pkcs8_der;

        let key = crypto::mldsa::MlDsa65SecretKey::new(&[3u8; 32]);
        let loaded = Provider
            .load_private_key(pkcs8(encode_mldsa65_pkcs8_der(&key).to_vec()))
            .unwrap();

        assert!(loaded.choose_scheme(&[SignatureScheme::ED25519]).is_none());
        assert!(loaded.choose_scheme(&[SignatureScheme::ML_DSA_44]).is_none());
        assert!(
            loaded
                .choose_scheme(&[SignatureScheme::ED25519, SignatureScheme::ML_DSA_65])
                .is_some()
        );
    }
}
