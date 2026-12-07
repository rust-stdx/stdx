#[cfg(feature = "random")]
use alloc::boxed::Box;

use constant_time_eq::constant_time_eq;
#[cfg(feature = "random")]
use crypto::mldsa::{
    MlDsa44Ed25519Sha512SecretKey, MlDsa44SecretKey, MlDsa65Ed25519Sha512SecretKey, MlDsa65SecretKey,
    MlDsa87Ed448Shake256SecretKey, MlDsa87SecretKey,
};
use crypto::{
    Hash, Hasher,
    curve448::ed448,
    curve25519::ed25519,
    hmac::Hmac,
    mldsa::{
        ML_DSA_44_SIGNATURE_SIZE, ML_DSA_65_SIGNATURE_SIZE, ML_DSA_87_SIGNATURE_SIZE, MlDsa44Ed25519Sha512PublicKey,
        MlDsa44PublicKey, MlDsa65Ed25519Sha512PublicKey, MlDsa65PublicKey, MlDsa87Ed448Shake256PublicKey,
        MlDsa87Ed448Shake256Signature, MlDsa87PublicKey,
    },
    p256, p384, p521, rsa,
    sha2::{Sha256, Sha384, Sha512},
};

use crate::{Algorithm, EcCurve, Error, Jwk, JwkCrypto, OkpCurve};

pub(crate) const SIGNATURE_MAX_SIZE: usize = 4741; // ML-DSA-87-Ed448

pub trait Signer {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error>;
    fn algorithm(&self) -> Algorithm;
}

pub trait Verifier {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error>;
    fn algorithm(&self) -> Algorithm;
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Signature
////////////////////////////////////////////////////////////////////////////////////////////////////

#[derive(Clone, Copy)]
pub struct Signature {
    value: [u8; SIGNATURE_MAX_SIZE],
    length: usize,
}

impl core::ops::Deref for Signature {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        &self.value[..self.length]
    }
}

impl AsRef<[u8]> for Signature {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        &self.value[..self.length]
    }
}

impl TryFrom<&[u8]> for Signature {
    type Error = Error;

    #[inline]
    fn try_from(signature: &[u8]) -> Result<Self, Self::Error> {
        let length = signature.len();
        if length > SIGNATURE_MAX_SIZE {
            return Err(Error::InvalidSignature);
        }

        let mut value = [0u8; SIGNATURE_MAX_SIZE];
        value[..length].copy_from_slice(signature);

        return Ok(Signature {
            value,
            length,
        });
    }
}

impl<const N: usize> TryFrom<[u8; N]> for Signature {
    type Error = Error;

    #[inline]
    fn try_from(signature: [u8; N]) -> Result<Self, Self::Error> {
        signature.as_slice().try_into()
    }
}

impl<const N: usize> TryFrom<&[u8; N]> for Signature {
    type Error = Error;

    #[inline]
    fn try_from(signature: &[u8; N]) -> Result<Self, Self::Error> {
        signature.as_slice().try_into()
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// key
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A JWK decoded into a concrete cryptographic key.
///
/// This is the entry point when the key type is only known at runtime, for example after fetching
/// a JWKS document. [`Key::try_from`] inspects the JWK's `kty` (and `crv`) to select the right
/// variant, so callers do not need to know in advance whether the key is RSA, EC, OKP, ...
///
/// When a JWK carries both public and secret material (for example one produced from a secret
/// key), the secret variant is preferred where one exists (P-384, P-521, Ed448 and the ML-DSA
/// variants). Ed25519 and P-256 are verification-only: an Ed25519 or P-256 JWK always decodes
/// to [`Key::Ed25519Public`] or [`Key::P256Public`], even when it also contains private key
/// material.
///
/// `Key` implements both [`Signer`] and [`Verifier`], so a decoded key can be passed directly to
/// [`sign`] or [`parse_and_verify`]. Public-only keys return [`Error::InvalidKey`] when signing.
///
/// # Errors
///
/// [`Key::try_from`] returns [`Error::InvalidKey`] if the JWK's key material is inconsistent with
/// its declared algorithm, if the curve or algorithm is unsupported, or if the underlying key
/// bytes are invalid.
///
/// [`sign`]: crate::sign
/// [`parse_and_verify`]: crate::parse_and_verify
#[allow(clippy::large_enum_variant)] // ML-DSA-44 secret keys are large by nature; larger ML-DSA and composite secrets are boxed
pub enum Key<'a> {
    /// Symmetric key for the `HS256`, `HS384`, and `HS512` algorithms.
    Secret(SecretKey<'a>),

    /// Ed25519 public key for `EdDSA` verification.
    ///
    /// Ed25519 signing is not supported by this crate.
    Ed25519Public(ed25519::PublicKey),

    /// Ed448 public key for `Ed448`.
    Ed448Public(ed448::PublicKey),

    /// Ed448 secret key for `Ed448`.
    Ed448Secret(ed448::SecretKey),

    /// P-256 public key for `ES256` verification.
    ///
    /// P-256 signing is not supported by this crate.
    P256Public(p256::PublicKey),

    /// P-384 public key for `ES384`.
    P384Public(p384::PublicKey),

    /// P-384 secret key for `ES384`.
    P384Secret(p384::SecretKey),

    /// P-521 public key for `ES512`.
    P521Public(p521::PublicKey),

    /// P-521 secret key for `ES512`.
    P521Secret(p521::SecretKey),

    /// RSA public key for the `RS*` and `PS*` algorithms.
    Rsa(RsaPublicKey),

    /// ML-DSA-44 public key for `ML-DSA-44`.
    MlDsa44Public(MlDsa44PublicKey),

    /// ML-DSA-44 secret key for `ML-DSA-44`.
    ///
    /// Only available with the `random` feature, because signing needs a random number generator.
    #[cfg(feature = "random")]
    MlDsa44Secret(MlDsa44SecretKey),

    /// ML-DSA-65 public key for `ML-DSA-65`.
    MlDsa65Public(MlDsa65PublicKey),

    /// ML-DSA-65 secret key for `ML-DSA-65`.
    ///
    /// Boxed because an expanded ML-DSA-65 secret key is roughly 50 KiB, which would otherwise
    /// inflate every [`Key`] value and overflow the stack in debug builds.
    ///
    /// Only available with the `random` feature, because signing needs a random number generator.
    #[cfg(feature = "random")]
    MlDsa65Secret(Box<MlDsa65SecretKey>),

    /// ML-DSA-87 public key for `ML-DSA-87`.
    MlDsa87Public(MlDsa87PublicKey),

    /// ML-DSA-87 secret key for `ML-DSA-87`.
    ///
    /// Boxed because an expanded ML-DSA-87 secret key is roughly 82 KiB, which would otherwise
    /// inflate every [`Key`] value and overflow the stack in debug builds.
    ///
    /// Only available with the `random` feature, because signing needs a random number generator.
    #[cfg(feature = "random")]
    MlDsa87Secret(Box<MlDsa87SecretKey>),

    /// Composite ML-DSA-44 + Ed25519 public key for `ML-DSA-44-Ed25519`.
    MlDsa44Ed25519Public(MlDsa44Ed25519Sha512PublicKey),

    /// Composite ML-DSA-44 + Ed25519 secret key for `ML-DSA-44-Ed25519`.
    ///
    /// Boxed because the expanded secret key is roughly 31 KiB.
    ///
    /// Only available with the `random` feature, because signing needs a random number generator.
    #[cfg(feature = "random")]
    MlDsa44Ed25519Secret(Box<MlDsa44Ed25519Sha512SecretKey>),

    /// Composite ML-DSA-65 + Ed25519 public key for `ML-DSA-65-Ed25519`.
    MlDsa65Ed25519Public(MlDsa65Ed25519Sha512PublicKey),

    /// Composite ML-DSA-65 + Ed25519 secret key for `ML-DSA-65-Ed25519`.
    ///
    /// Boxed because the expanded secret key is roughly 50 KiB.
    ///
    /// Only available with the `random` feature, because signing needs a random number generator.
    #[cfg(feature = "random")]
    MlDsa65Ed25519Secret(Box<MlDsa65Ed25519Sha512SecretKey>),

    /// Composite ML-DSA-87 + Ed448 public key for `ML-DSA-87-Ed448`.
    MlDsa87Ed448Public(MlDsa87Ed448Shake256PublicKey),

    /// Composite ML-DSA-87 + Ed448 secret key for `ML-DSA-87-Ed448`.
    ///
    /// Boxed because the expanded secret key is roughly 82 KiB.
    ///
    /// Only available with the `random` feature, because signing needs a random number generator.
    #[cfg(feature = "random")]
    MlDsa87Ed448Secret(Box<MlDsa87Ed448Shake256SecretKey>),
}

impl<'a> TryFrom<&'a Jwk> for Key<'a> {
    type Error = Error;

    fn try_from(jwk: &'a Jwk) -> Result<Self, Self::Error> {
        match &jwk.crypto {
            JwkCrypto::Oct {
                ..
            } => Ok(Key::Secret(SecretKey::try_from(jwk)?)),
            JwkCrypto::Okp {
                curve: OkpCurve::Ed25519,
                ..
            } => Ok(Key::Ed25519Public(ed25519::PublicKey::try_from(jwk)?)),
            JwkCrypto::Okp {
                curve: OkpCurve::Ed448,
                d: Some(_),
                ..
            } => Ok(Key::Ed448Secret(ed448::SecretKey::try_from(jwk)?)),
            JwkCrypto::Okp {
                curve: OkpCurve::Ed448,
                ..
            } => Ok(Key::Ed448Public(ed448::PublicKey::try_from(jwk)?)),
            JwkCrypto::Ec {
                curve: EcCurve::P256, ..
            } => Ok(Key::P256Public(p256::PublicKey::try_from(jwk)?)),
            JwkCrypto::Ec {
                curve: EcCurve::P384,
                d: Some(_),
                ..
            } => Ok(Key::P384Secret(p384::SecretKey::try_from(jwk)?)),
            JwkCrypto::Ec {
                curve: EcCurve::P384, ..
            } => Ok(Key::P384Public(p384::PublicKey::try_from(jwk)?)),
            JwkCrypto::Ec {
                curve: EcCurve::P521,
                d: Some(_),
                ..
            } => Ok(Key::P521Secret(p521::SecretKey::try_from(jwk)?)),
            JwkCrypto::Ec {
                curve: EcCurve::P521, ..
            } => Ok(Key::P521Public(p521::PublicKey::try_from(jwk)?)),
            JwkCrypto::Rsa {
                ..
            } => Ok(Key::Rsa(RsaPublicKey::try_from(jwk)?)),
            JwkCrypto::Akp {
                private_key: Some(_), ..
            } => match jwk.algorithm {
                #[cfg(feature = "random")]
                Algorithm::MlDsa44 => Ok(Key::MlDsa44Secret(MlDsa44SecretKey::try_from(jwk)?)),
                #[cfg(feature = "random")]
                Algorithm::MlDsa65 => Ok(Key::MlDsa65Secret(alloc::boxed::Box::new(MlDsa65SecretKey::try_from(jwk)?))),
                #[cfg(feature = "random")]
                Algorithm::MlDsa87 => Ok(Key::MlDsa87Secret(alloc::boxed::Box::new(MlDsa87SecretKey::try_from(jwk)?))),
                #[cfg(feature = "random")]
                Algorithm::MlDsa44Ed25519 => Ok(Key::MlDsa44Ed25519Secret(alloc::boxed::Box::new(
                    MlDsa44Ed25519Sha512SecretKey::try_from(jwk)?,
                ))),
                #[cfg(feature = "random")]
                Algorithm::MlDsa65Ed25519 => Ok(Key::MlDsa65Ed25519Secret(alloc::boxed::Box::new(
                    MlDsa65Ed25519Sha512SecretKey::try_from(jwk)?,
                ))),
                #[cfg(feature = "random")]
                Algorithm::MlDsa87Ed448 => Ok(Key::MlDsa87Ed448Secret(alloc::boxed::Box::new(
                    MlDsa87Ed448Shake256SecretKey::try_from(jwk)?,
                ))),
                _ => Err(Error::InvalidKey),
            },
            JwkCrypto::Akp {
                private_key: None, ..
            } => match jwk.algorithm {
                Algorithm::MlDsa44 => Ok(Key::MlDsa44Public(MlDsa44PublicKey::try_from(jwk)?)),
                Algorithm::MlDsa65 => Ok(Key::MlDsa65Public(MlDsa65PublicKey::try_from(jwk)?)),
                Algorithm::MlDsa87 => Ok(Key::MlDsa87Public(MlDsa87PublicKey::try_from(jwk)?)),
                Algorithm::MlDsa44Ed25519 => {
                    Ok(Key::MlDsa44Ed25519Public(MlDsa44Ed25519Sha512PublicKey::try_from(jwk)?))
                }
                Algorithm::MlDsa65Ed25519 => {
                    Ok(Key::MlDsa65Ed25519Public(MlDsa65Ed25519Sha512PublicKey::try_from(jwk)?))
                }
                Algorithm::MlDsa87Ed448 => Ok(Key::MlDsa87Ed448Public(MlDsa87Ed448Shake256PublicKey::try_from(jwk)?)),
                _ => Err(Error::InvalidKey),
            },
        }
    }
}

impl Key<'_> {
    /// Returns the JOSE algorithm associated with the key.
    fn jose_algorithm(&self) -> Algorithm {
        match self {
            Key::Secret(key) => Signer::algorithm(key),
            Key::Ed25519Public(_) => Algorithm::EdDSA,
            Key::Ed448Public(_) | Key::Ed448Secret(_) => Algorithm::Ed448,
            Key::P256Public(_) => Algorithm::ES256,
            Key::P384Public(_) | Key::P384Secret(_) => Algorithm::ES384,
            Key::P521Public(_) | Key::P521Secret(_) => Algorithm::ES512,
            Key::Rsa(key) => Verifier::algorithm(key),
            Key::MlDsa44Public(_) => Algorithm::MlDsa44,
            #[cfg(feature = "random")]
            Key::MlDsa44Secret(_) => Algorithm::MlDsa44,
            Key::MlDsa65Public(_) => Algorithm::MlDsa65,
            #[cfg(feature = "random")]
            Key::MlDsa65Secret(_) => Algorithm::MlDsa65,
            Key::MlDsa87Public(_) => Algorithm::MlDsa87,
            #[cfg(feature = "random")]
            Key::MlDsa87Secret(_) => Algorithm::MlDsa87,
            Key::MlDsa44Ed25519Public(_) => Algorithm::MlDsa44Ed25519,
            #[cfg(feature = "random")]
            Key::MlDsa44Ed25519Secret(_) => Algorithm::MlDsa44Ed25519,
            Key::MlDsa65Ed25519Public(_) => Algorithm::MlDsa65Ed25519,
            #[cfg(feature = "random")]
            Key::MlDsa65Ed25519Secret(_) => Algorithm::MlDsa65Ed25519,
            Key::MlDsa87Ed448Public(_) => Algorithm::MlDsa87Ed448,
            #[cfg(feature = "random")]
            Key::MlDsa87Ed448Secret(_) => Algorithm::MlDsa87Ed448,
        }
    }

    /// Returns true if the Key is a secret key that can be used for signing.
    pub fn is_secret_key(&self) -> bool {
        match self {
            Key::Secret(_) | Key::Ed448Secret(_) | Key::P384Secret(_) | Key::P521Secret(_) => true,
            #[cfg(feature = "random")]
            Key::MlDsa44Secret(_)
            | Key::MlDsa65Secret(_)
            | Key::MlDsa87Secret(_)
            | Key::MlDsa44Ed25519Secret(_)
            | Key::MlDsa65Ed25519Secret(_)
            | Key::MlDsa87Ed448Secret(_) => true,
            _ => false,
        }
    }
}

impl Signer for Key<'_> {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        match self {
            Key::Secret(key) => Signer::sign(key, message),
            Key::Ed448Secret(key) => Signer::sign(key, message),
            Key::P384Secret(key) => Signer::sign(key, message),
            Key::P521Secret(key) => Signer::sign(key, message),
            #[cfg(feature = "random")]
            Key::MlDsa44Secret(key) => Signer::sign(key, message),
            #[cfg(feature = "random")]
            Key::MlDsa65Secret(key) => Signer::sign(key.as_ref(), message),
            #[cfg(feature = "random")]
            Key::MlDsa87Secret(key) => Signer::sign(key.as_ref(), message),
            #[cfg(feature = "random")]
            Key::MlDsa44Ed25519Secret(key) => Signer::sign(key.as_ref(), message),
            #[cfg(feature = "random")]
            Key::MlDsa65Ed25519Secret(key) => Signer::sign(key.as_ref(), message),
            #[cfg(feature = "random")]
            Key::MlDsa87Ed448Secret(key) => Signer::sign(key.as_ref(), message),
            _ => Err(Error::InvalidKey),
        }
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        self.jose_algorithm()
    }
}

impl Verifier for Key<'_> {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        match self {
            Key::Secret(key) => Verifier::verify(key, message, signature),
            Key::Ed25519Public(key) => Verifier::verify(key, message, signature),
            Key::Ed448Public(key) => Verifier::verify(key, message, signature),
            Key::Ed448Secret(key) => Verifier::verify(&key.public_key(), message, signature),
            Key::P256Public(key) => Verifier::verify(key, message, signature),
            Key::P384Public(key) => Verifier::verify(key, message, signature),
            Key::P384Secret(key) => Verifier::verify(&key.public_key(), message, signature),
            Key::P521Public(key) => Verifier::verify(key, message, signature),
            Key::P521Secret(key) => Verifier::verify(&key.public_key(), message, signature),
            Key::Rsa(key) => Verifier::verify(key, message, signature),
            Key::MlDsa44Public(key) => Verifier::verify(key, message, signature),
            #[cfg(feature = "random")]
            Key::MlDsa44Secret(key) => Verifier::verify(&key.public_key(), message, signature),
            Key::MlDsa65Public(key) => Verifier::verify(key, message, signature),
            #[cfg(feature = "random")]
            Key::MlDsa65Secret(key) => Verifier::verify(&key.public_key(), message, signature),
            Key::MlDsa87Public(key) => Verifier::verify(key, message, signature),
            #[cfg(feature = "random")]
            Key::MlDsa87Secret(key) => Verifier::verify(&key.public_key(), message, signature),
            Key::MlDsa44Ed25519Public(key) => Verifier::verify(key, message, signature),
            #[cfg(feature = "random")]
            Key::MlDsa44Ed25519Secret(key) => Verifier::verify(&key.public_key(), message, signature),
            Key::MlDsa65Ed25519Public(key) => Verifier::verify(key, message, signature),
            #[cfg(feature = "random")]
            Key::MlDsa65Ed25519Secret(key) => Verifier::verify(&key.public_key(), message, signature),
            Key::MlDsa87Ed448Public(key) => Verifier::verify(key, message, signature),
            #[cfg(feature = "random")]
            Key::MlDsa87Ed448Secret(key) => Verifier::verify(&key.public_key(), message, signature),
        }
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        self.jose_algorithm()
    }
}

impl core::fmt::Debug for Key<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Key::Secret(_) => "Key::Secret",
            Key::Ed25519Public(_) => "Key::Ed25519Public",
            Key::Ed448Public(_) => "Key::Ed448Public",
            Key::Ed448Secret(_) => "Key::Ed448Secret",
            Key::P256Public(_) => "Key::P256Public",
            Key::P384Public(_) => "Key::P384Public",
            Key::P384Secret(_) => "Key::P384Secret",
            Key::P521Public(_) => "Key::P521Public",
            Key::P521Secret(_) => "Key::P521Secret",
            Key::Rsa(_) => "Key::Rsa",
            Key::MlDsa44Public(_) => "Key::MlDsa44Public",
            #[cfg(feature = "random")]
            Key::MlDsa44Secret(_) => "Key::MlDsa44Secret",
            Key::MlDsa65Public(_) => "Key::MlDsa65Public",
            #[cfg(feature = "random")]
            Key::MlDsa65Secret(_) => "Key::MlDsa65Secret",
            Key::MlDsa87Public(_) => "Key::MlDsa87Public",
            #[cfg(feature = "random")]
            Key::MlDsa87Secret(_) => "Key::MlDsa87Secret",
            Key::MlDsa44Ed25519Public(_) => "Key::MlDsa44Ed25519Public",
            #[cfg(feature = "random")]
            Key::MlDsa44Ed25519Secret(_) => "Key::MlDsa44Ed25519Secret",
            Key::MlDsa65Ed25519Public(_) => "Key::MlDsa65Ed25519Public",
            #[cfg(feature = "random")]
            Key::MlDsa65Ed25519Secret(_) => "Key::MlDsa65Ed25519Secret",
            Key::MlDsa87Ed448Public(_) => "Key::MlDsa87Ed448Public",
            #[cfg(feature = "random")]
            Key::MlDsa87Ed448Secret(_) => "Key::MlDsa87Ed448Secret",
        })
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Secret key (HMAC)
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A symmetric secret key used with the `HS256`, `HS384`, and `HS512` algorithms.
///
/// The key is borrowed, so it must outlive any signing or verification.
///
/// Signing and verification fail with [`Error::InvalidKey`] if `algorithm` is not one of the
/// supported HMAC algorithms, or if the HMAC key is shorter than 16 bytes (128 bits).
pub struct SecretKey<'a> {
    pub(crate) key: &'a [u8],
    pub(crate) algorithm: Algorithm,
}

impl<'a> SecretKey<'a> {
    /// Creates a new [`SecretKey`] for `algorithm`.
    #[inline(always)]
    pub fn new(algorithm: Algorithm, key: &'a [u8]) -> Self {
        Self {
            key,
            algorithm,
        }
    }

    /// Computes the message authentication code of `message`.
    fn mac(&self, message: &[u8]) -> Result<Hash, Error> {
        match self.algorithm {
            Algorithm::HS256 => self.hmac::<Sha256>(message),
            Algorithm::HS384 => self.hmac::<Sha384>(message),
            Algorithm::HS512 => self.hmac::<Sha512>(message),
            _ => Err(Error::InvalidKey),
        }
    }

    /// Computes the HMAC of `message` with `H`, requiring at least a 128-bit key.
    fn hmac<H: Hasher>(&self, message: &[u8]) -> Result<Hash, Error> {
        if self.key.len() < 16 {
            return Err(Error::InvalidKey);
        }

        Ok(Hmac::<H>::mac(self.key, message))
    }
}

impl Signer for SecretKey<'_> {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return self.mac(message)?.as_ref().try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        self.algorithm
    }
}

impl Verifier for SecretKey<'_> {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let mac = self.mac(message)?;
        return match constant_time_eq(mac.as_ref(), signature) {
            true => Ok(()),
            false => Err(Error::InvalidSignature),
        };
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        self.algorithm
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Ed25519 (verification only)
////////////////////////////////////////////////////////////////////////////////////////////////////

impl Verifier for ed25519::PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature = signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return ed25519::PublicKey::verify(self, message, &signature).map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::EdDSA
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Ed448
////////////////////////////////////////////////////////////////////////////////////////////////////

impl Signer for ed448::SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return ed448::SecretKey::sign(self, message).as_ref().try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::Ed448
    }
}

impl Verifier for ed448::PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature = signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return ed448::PublicKey::verify(self, message, &signature).map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::Ed448
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// P-256 (verification only)
////////////////////////////////////////////////////////////////////////////////////////////////////

impl Verifier for p256::PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature = signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return p256::PublicKey::verify(self, message, &signature).map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::ES256
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// P-384
////////////////////////////////////////////////////////////////////////////////////////////////////

impl Signer for p384::SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return p384::SecretKey::sign(self, message)
            .map_err(|err| Error::Unspecified(alloc::format!("error signing message: {err:?}")))?
            .as_ref()
            .try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::ES384
    }
}

impl Verifier for p384::PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature = signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return p384::PublicKey::verify(self, message, &signature).map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::ES384
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// P-521
////////////////////////////////////////////////////////////////////////////////////////////////////

impl Signer for p521::SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return p521::SecretKey::sign(self, message)
            .map_err(|err| Error::Unspecified(alloc::format!("error signing message: {err:?}")))?
            .as_ref()
            .try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::ES512
    }
}

impl Verifier for p521::PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature = signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return p521::PublicKey::verify(self, message, &signature).map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::ES512
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-44
////////////////////////////////////////////////////////////////////////////////////////////////////

#[cfg(feature = "random")]
impl Signer for MlDsa44SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return MlDsa44SecretKey::sign(self, message, b"")
            .map_err(|_| Error::InvalidSignature)?
            .as_ref()
            .try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa44
    }
}

impl Verifier for MlDsa44PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature: &[u8; ML_DSA_44_SIGNATURE_SIZE] = signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return MlDsa44PublicKey::verify(self, message, signature, b"").map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa44
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-65
////////////////////////////////////////////////////////////////////////////////////////////////////

#[cfg(feature = "random")]
impl Signer for MlDsa65SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return MlDsa65SecretKey::sign(self, message, b"")
            .map_err(|_| Error::InvalidSignature)?
            .as_ref()
            .try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa65
    }
}

impl Verifier for MlDsa65PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature: &[u8; ML_DSA_65_SIGNATURE_SIZE] = signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return MlDsa65PublicKey::verify(self, message, signature, b"").map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa65
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// ML-DSA-87
////////////////////////////////////////////////////////////////////////////////////////////////////

#[cfg(feature = "random")]
impl Signer for MlDsa87SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return MlDsa87SecretKey::sign(self, message, b"")
            .map_err(|_| Error::InvalidSignature)?
            .as_ref()
            .try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa87
    }
}

impl Verifier for MlDsa87PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature: &[u8; ML_DSA_87_SIGNATURE_SIZE] = signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return MlDsa87PublicKey::verify(self, message, signature, b"").map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa87
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Composite ML-DSA-44 + Ed25519
////////////////////////////////////////////////////////////////////////////////////////////////////

#[cfg(feature = "random")]
impl Signer for MlDsa44Ed25519Sha512SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return MlDsa44Ed25519Sha512SecretKey::sign(self, message, b"")
            .map_err(|_| Error::InvalidSignature)?
            .as_ref()
            .try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa44Ed25519
    }
}

impl Verifier for MlDsa44Ed25519Sha512PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature: &[u8; MlDsa44Ed25519Sha512PublicKey::SIGNATURE_SIZE] =
            signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return MlDsa44Ed25519Sha512PublicKey::verify(self, message, signature, b"")
            .map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa44Ed25519
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Composite ML-DSA-65 + Ed25519
////////////////////////////////////////////////////////////////////////////////////////////////////

#[cfg(feature = "random")]
impl Signer for MlDsa65Ed25519Sha512SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return MlDsa65Ed25519Sha512SecretKey::sign(self, message, b"")
            .map_err(|_| Error::InvalidSignature)?
            .as_ref()
            .try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa65Ed25519
    }
}

impl Verifier for MlDsa65Ed25519Sha512PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature: &[u8; MlDsa65Ed25519Sha512PublicKey::SIGNATURE_SIZE] =
            signature.try_into().map_err(|_| Error::InvalidSignature)?;
        return MlDsa65Ed25519Sha512PublicKey::verify(self, message, signature, b"")
            .map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa65Ed25519
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Composite ML-DSA-87 + Ed448
////////////////////////////////////////////////////////////////////////////////////////////////////

#[cfg(feature = "random")]
impl Signer for MlDsa87Ed448Shake256SecretKey {
    fn sign(&self, message: &[u8]) -> Result<Signature, Error> {
        return MlDsa87Ed448Shake256SecretKey::sign(self, message, b"")
            .map_err(|_| Error::InvalidSignature)?
            .as_bytes()
            .try_into();
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa87Ed448
    }
}

impl Verifier for MlDsa87Ed448Shake256PublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        let signature: &[u8; MlDsa87Ed448Shake256PublicKey::SIGNATURE_SIZE] =
            signature.try_into().map_err(|_| Error::InvalidSignature)?;
        let signature =
            MlDsa87Ed448Shake256Signature::try_from(signature.as_slice()).map_err(|_| Error::InvalidSignature)?;
        return MlDsa87Ed448Shake256PublicKey::verify(self, message, &signature, b"")
            .map_err(|_| Error::InvalidSignature);
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        Algorithm::MlDsa87Ed448
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// RSA
////////////////////////////////////////////////////////////////////////////////////////////////////

/// An RSA public key for JWT verification, supporting both PKCS#1 v1.5 and RSA-PSS signatures.
///
/// The algorithm is stored alongside the key because a bare [`rsa::PublicKey`] cannot tell
/// whether it must verify `RS*` (PKCS#1 v1.5) or `PS*` (RSA-PSS) signatures, nor which hash to use.
///
/// # Algorithms
///
/// | Variant   | JWT Algorithm | Scheme          | Hash     |
/// |-----------|---------------|-----------------|----------|
/// | RS256     | `RS256`       | PKCS#1 v1.5     | SHA-256  |
/// | RS384     | `RS384`       | PKCS#1 v1.5     | SHA-384  |
/// | RS512     | `RS512`       | PKCS#1 v1.5     | SHA-512  |
/// | PS256     | `PS256`       | RSA-PSS         | SHA-256  |
/// | PS384     | `PS384`       | RSA-PSS         | SHA-384  |
/// | PS512     | `PS512`       | RSA-PSS         | SHA-512  |
///
/// Signing is not supported — this key type is verification-only.
///
/// # Constructors
///
/// * `RsaPublicKey::from_n_e` — build from raw modulus and exponent bytes (useful with JWK)
/// * [`RsaPublicKey::from_pkcs1_der`] — parse from PKCS#1 DER `SEQUENCE { INTEGER n, INTEGER e }`
///
/// # Errors
///
/// Returns [`Error::InvalidKey`] if the algorithm is not an RSA variant or
/// if the underlying RSA key parsing fails. Returns [`Error::InvalidSignature`]
/// on verification failures.
pub struct RsaPublicKey {
    pub(crate) key: rsa::PublicKey,
    pub(crate) alg: Algorithm,
}

impl RsaPublicKey {
    /// Build an RSA public key from raw modulus `n` and public exponent `e`
    /// (both big-endian byte slices).
    ///
    /// This is useful when importing keys from JWK format where `n` and `e`
    /// are base64url-encoded big-endian byte values.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidKey`] if `alg` is not an RSA algorithm
    /// or if the modulus/exponent bytes describe an invalid RSA key.
    pub(crate) fn from_n_e(alg: Algorithm, n: &[u8], e: &[u8]) -> Result<Self, Error> {
        if !matches!(
            alg,
            Algorithm::RS256
                | Algorithm::RS384
                | Algorithm::RS512
                | Algorithm::PS256
                | Algorithm::PS384
                | Algorithm::PS512
        ) {
            return Err(Error::InvalidKey);
        }
        let key = rsa::PublicKey::from_n_e(n, e).map_err(|_| Error::InvalidKey)?;
        Ok(RsaPublicKey {
            key,
            alg,
        })
    }

    /// Parse an RSA public key from PKCS#1 DER bytes.
    ///
    /// The input is the raw `SEQUENCE { INTEGER n, INTEGER e }` inside the
    /// `SubjectPublicKeyInfo` BIT STRING.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidKey`] if `alg` is not an RSA algorithm
    /// or if the DER bytes do not encode a valid RSA public key.
    pub fn from_pkcs1_der(pkcs1_der: &[u8], alg: Algorithm) -> Result<Self, Error> {
        if !matches!(
            alg,
            Algorithm::RS256
                | Algorithm::RS384
                | Algorithm::RS512
                | Algorithm::PS256
                | Algorithm::PS384
                | Algorithm::PS512
        ) {
            return Err(Error::InvalidKey);
        }
        let key = rsa::PublicKey::from_pkcs1_der(pkcs1_der).map_err(|_| Error::InvalidKey)?;
        Ok(RsaPublicKey {
            key,
            alg,
        })
    }
}

impl Verifier for RsaPublicKey {
    fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), Error> {
        match self.alg {
            Algorithm::RS256 => {
                let digest = Sha256::hash(message);
                self.key
                    .verify_pkcs1_v1_5(signature, digest.as_ref(), rsa::DIGEST_INFO_SHA256_PREFIX)
            }
            Algorithm::RS384 => {
                let digest = Sha384::hash(message);
                self.key
                    .verify_pkcs1_v1_5(signature, digest.as_ref(), rsa::DIGEST_INFO_SHA384_PREFIX)
            }
            Algorithm::RS512 => {
                let digest = Sha512::hash(message);
                self.key
                    .verify_pkcs1_v1_5(signature, digest.as_ref(), rsa::DIGEST_INFO_SHA512_PREFIX)
            }
            Algorithm::PS256 => self.key.verify_pss::<Sha256>(signature, message, Sha256::OUTPUT_SIZE),
            Algorithm::PS384 => self.key.verify_pss::<Sha384>(signature, message, Sha384::OUTPUT_SIZE),
            Algorithm::PS512 => self.key.verify_pss::<Sha512>(signature, message, Sha512::OUTPUT_SIZE),
            _ => return Err(Error::InvalidKey),
        }
        .map_err(|_| Error::InvalidSignature)
    }

    #[inline(always)]
    fn algorithm(&self) -> Algorithm {
        self.alg
    }
}
