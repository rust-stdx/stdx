//! Concrete FIPS 205 parameter sets.

use super::{
    ParameterSet, SlhDsaError,
    hashes::MessageParts,
    hashes_sha2::{Sha2L1, Sha2L35},
    hashes_shake::ShakeHash,
    ops, wipe,
};

macro_rules! define_slh_dsa {
    (
        $sk:ident,
        $pk:ident,
        $pk_size:ident,
        $sk_size:ident,
        $seed_size:ident,
        $sig_size:ident,
        $name:literal,
        $param:expr,
        $n:literal,
        $d:literal,
        $hp:literal,
        $a:literal,
        $k:literal,
        $m:literal,
        $sig:literal,
        $hash:ty,
    ) => {
        #[doc = concat!("Size in bytes of an encoded ", $name, " public key.")]
        pub const $pk_size: usize = 2 * $n;
        #[doc = concat!("Size in bytes of an encoded ", $name, " secret key.")]
        pub const $sk_size: usize = 4 * $n;
        #[doc = concat!("Size in bytes of a ", $name, " seed (SK.seed || SK.prf || PK.seed).")]
        pub const $seed_size: usize = 3 * $n;
        #[doc = concat!("Size in bytes of an encoded ", $name, " signature.")]
        pub const $sig_size: usize = $sig;

        #[doc = concat!("A ", $name, " public key.")]
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct $pk {
            bytes: [u8; $pk_size],
        }

        impl $pk {
            /// Human-readable FIPS 205 parameter-set name.
            pub const NAME: &'static str = $name;
            /// The corresponding [`ParameterSet`] value.
            pub const PARAMETER_SET: ParameterSet = $param;
            /// Size in bytes of an encoded public key.
            pub const SIZE: usize = $pk_size;

            /// Creates a public key from its encoded form.
            ///
            /// Every `2n`-byte string is a structurally valid SLH-DSA public
            /// key; malformed or mismatched keys simply fail verification.
            pub fn from_bytes(bytes: &[u8; $pk_size]) -> Self {
                return Self {
                    bytes: *bytes,
                };
            }

            /// Returns the encoded public key.
            pub fn to_bytes(&self) -> [u8; $pk_size] {
                return self.bytes;
            }

            /// Verifies an exactly sized `signature` over `message` with the
            /// optional context `ctx`.
            ///
            /// Returns [`SlhDsaError::InvalidSignature`] if the signature is
            /// invalid and [`SlhDsaError::ContextTooLong`] if `ctx` exceeds
            /// 255 bytes.
            pub fn verify(&self, message: &[u8], signature: &[u8; $sig_size], ctx: &[u8]) -> Result<(), SlhDsaError> {
                return self.verify_slice(message, signature, ctx);
            }

            /// Verifies a signature supplied as a byte slice.
            ///
            /// The signature length is checked before any byte is read. A
            /// wrong length returns [`SlhDsaError::InvalidSignatureLength`]
            /// without hashing the message. This is the entry point to use for
            /// untrusted network input.
            pub fn verify_slice(&self, message: &[u8], signature: &[u8], ctx: &[u8]) -> Result<(), SlhDsaError> {
                if signature.len() != $sig_size {
                    return Err(SlhDsaError::InvalidSignatureLength);
                }
                let message = MessageParts::pure(message, ctx)?;
                if ops::verify::<$n, $m, $hp, $d, $a, $k, $hash>(&self.bytes, &message, signature) {
                    return Ok(());
                }
                return Err(SlhDsaError::InvalidSignature);
            }
        }

        impl From<&[u8; $pk_size]> for $pk {
            fn from(bytes: &[u8; $pk_size]) -> Self {
                return Self::from_bytes(bytes);
            }
        }

        impl TryFrom<&[u8]> for $pk {
            type Error = SlhDsaError;

            fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
                let bytes: &[u8; $pk_size] = bytes.try_into().map_err(|_| SlhDsaError::InvalidPublicKey)?;
                return Ok(Self::from_bytes(bytes));
            }
        }

        #[doc = concat!("A ", $name, " secret key.")]
        #[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
        pub struct $sk {
            bytes: [u8; $sk_size],
        }

        impl $sk {
            /// Human-readable FIPS 205 parameter-set name.
            pub const NAME: &'static str = $name;
            /// The corresponding [`ParameterSet`] value.
            pub const PARAMETER_SET: ParameterSet = $param;
            /// Size in bytes of an encoded secret key.
            pub const SIZE: usize = $sk_size;
            /// Size in bytes of the seed accepted by [`Self::new`].
            pub const SEED_SIZE: usize = $seed_size;
            /// Size in bytes of a signature produced by this key.
            pub const SIGNATURE_SIZE: usize = $sig_size;

            /// Expands the three FIPS 205 seeds into a secret key.
            ///
            /// `seed` is `SK.seed || SK.prf || PK.seed`, each `n` bytes. This
            /// runs key generation and computes `PK.root`.
            pub fn new(seed: &[u8; $seed_size]) -> Self {
                let sk_seed: &[u8; $n] = seed[..$n].try_into().expect("seed length");
                let sk_prf: &[u8; $n] = seed[$n..2 * $n].try_into().expect("seed length");
                let pk_seed: &[u8; $n] = seed[2 * $n..].try_into().expect("seed length");
                return Self::from_seeds(sk_seed, sk_prf, pk_seed);
            }

            /// Expands the three FIPS 205 seeds into a secret key.
            ///
            /// This is the same as [`Self::new`] with the seeds passed
            /// separately instead of concatenated.
            pub fn from_seeds(sk_seed: &[u8; $n], sk_prf: &[u8; $n], pk_seed: &[u8; $n]) -> Self {
                let mut bytes = [0u8; $sk_size];
                ops::keygen::<$n, $m, $hp, $d, $hash>(sk_seed, sk_prf, pk_seed, &mut bytes);
                return Self {
                    bytes,
                };
            }

            /// Loads a secret key from its full encoded form.
            ///
            /// This does not re-run key generation or validate `PK.root`
            /// against the seeds. A corrupted key produces signatures that do
            /// not verify; callers importing untrusted keys should treat that
            /// as an error.
            pub fn from_bytes(bytes: &[u8; $sk_size]) -> Self {
                return Self {
                    bytes: *bytes,
                };
            }

            /// Returns the full encoded secret key.
            pub fn to_bytes(&self) -> [u8; $sk_size] {
                return self.bytes;
            }

            /// Returns the three-byte seed this key was expanded from.
            pub fn seed(&self) -> &[u8; $seed_size] {
                return self.bytes[..$seed_size].try_into().expect("seed length");
            }

            /// Returns the public key corresponding to this secret key.
            pub fn public_key(&self) -> $pk {
                let mut bytes = [0u8; $pk_size];
                bytes[..$n].copy_from_slice(&self.bytes[2 * $n..3 * $n]);
                bytes[$n..].copy_from_slice(&self.bytes[3 * $n..4 * $n]);
                return $pk {
                    bytes,
                };
            }

            /// Generates a fresh random secret key.
            ///
            /// The three seeds are drawn from one operating-system random
            /// request, matching the reference implementation.
            #[cfg(feature = "random")]
            pub fn generate() -> Result<Self, SlhDsaError> {
                let mut seed: [u8; $seed_size] = crate::random::bytes()?;
                let key = Self::new(&seed);
                wipe(&mut seed);
                return Ok(key);
            }

            /// Signs `message` with a fresh random nonce.
            ///
            /// This is the hedged FIPS 205 variant and the recommended signing
            /// method. `ctx` is the optional FIPS 205 context string and must
            /// be at most 255 bytes. Returns [`SlhDsaError::Random`] if the
            /// operating system's random number generator fails.
            #[cfg(feature = "random")]
            #[inline(never)]
            pub fn sign(&self, message: &[u8], ctx: &[u8]) -> Result<[u8; $sig_size], SlhDsaError> {
                let opt_rand: [u8; $n] = crate::random::bytes()?;
                let mut signature = [0u8; $sig_size];
                self.sign_with_rand_into(&mut signature, message, ctx, &opt_rand)?;
                return Ok(signature);
            }

            /// Signs into caller-owned storage with a fresh random nonce.
            ///
            /// This is the hedged FIPS 205 variant and the recommended
            /// no-copy signing method.
            #[cfg(feature = "random")]
            #[inline(never)]
            pub fn sign_into(
                &self,
                signature: &mut [u8; $sig_size],
                message: &[u8],
                ctx: &[u8],
            ) -> Result<(), SlhDsaError> {
                let opt_rand: [u8; $n] = crate::random::bytes()?;
                return self.sign_with_rand_into(signature, message, ctx, &opt_rand);
            }

            /// Signs deterministically using `PK.seed` as the randomizer.
            ///
            /// This is used by the known-answer tests. It is intentionally not
            /// part of the public API; use [`Self::sign`] or [`Self::sign_into`]
            /// for production signing.
            #[cfg(test)]
            pub(crate) fn sign_deterministic(
                &self,
                message: &[u8],
                ctx: &[u8],
            ) -> Result<[u8; $sig_size], SlhDsaError> {
                let rand: &[u8; $n] = self.bytes[2 * $n..3 * $n].try_into().expect("seed length");
                let mut signature = [0u8; $sig_size];
                self.sign_with_rand_into(&mut signature, message, ctx, rand)?;
                return Ok(signature);
            }

            /// Signs with an explicit FIPS 205 randomizer into caller-owned
            /// storage.
            ///
            /// `rand` is the FIPS 205 `opt_rand` value. For the hedged variant,
            /// it must be `n` bytes of fresh, unpredictable randomness. This
            /// method is intended for callers that supply their own randomness,
            /// for example platforms without an operating-system RNG or custom
            /// RNG integrations.
            ///
            /// # Warning
            ///
            /// Passing `PK.seed` as `rand` produces the deterministic FIPS 205
            /// variant. That variant is standardized and is useful for ACVP and
            /// known-answer test reproduction, but it removes the hedging
            /// against fault and side-channel attacks. Prefer [`Self::sign`] or
            /// [`Self::sign_into`] in production, and do not reuse one key for
            /// both hedged and deterministic signing.
            ///
            /// `ctx` must be at most 255 bytes. On error, `signature` is left
            /// unchanged.
            #[inline(never)]
            pub fn sign_with_rand_into(
                &self,
                signature: &mut [u8; $sig_size],
                message: &[u8],
                ctx: &[u8],
                rand: &[u8; $n],
            ) -> Result<(), SlhDsaError> {
                let message = MessageParts::pure(message, ctx)?;
                ops::sign::<$n, $m, $hp, $d, $a, $k, $hash>(&self.bytes, &message, rand, signature);
                return Ok(());
            }
        }

        impl core::fmt::Debug for $sk {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                return f.debug_struct(stringify!($sk)).finish_non_exhaustive();
            }
        }

        impl From<&[u8; $sk_size]> for $sk {
            fn from(bytes: &[u8; $sk_size]) -> Self {
                return Self::from_bytes(bytes);
            }
        }

        impl TryFrom<&[u8]> for $sk {
            type Error = SlhDsaError;

            fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
                let bytes: &[u8; $sk_size] = bytes.try_into().map_err(|_| SlhDsaError::InvalidSecretKey)?;
                return Ok(Self::from_bytes(bytes));
            }
        }
    };
}

define_slh_dsa!(
    SlhDsaSha2_128sSecretKey,
    SlhDsaSha2_128sPublicKey,
    SLH_DSA_SHA2_128S_PUBLIC_KEY_SIZE,
    SLH_DSA_SHA2_128S_SECRET_KEY_SIZE,
    SLH_DSA_SHA2_128S_SEED_SIZE,
    SLH_DSA_SHA2_128S_SIGNATURE_SIZE,
    "SLH-DSA-SHA2-128s",
    ParameterSet::Sha2_128s,
    16,
    7,
    9,
    12,
    14,
    30,
    7_856,
    Sha2L1<16, 30>,
);

define_slh_dsa!(
    SlhDsaSha2_128fSecretKey,
    SlhDsaSha2_128fPublicKey,
    SLH_DSA_SHA2_128F_PUBLIC_KEY_SIZE,
    SLH_DSA_SHA2_128F_SECRET_KEY_SIZE,
    SLH_DSA_SHA2_128F_SEED_SIZE,
    SLH_DSA_SHA2_128F_SIGNATURE_SIZE,
    "SLH-DSA-SHA2-128f",
    ParameterSet::Sha2_128f,
    16,
    22,
    3,
    6,
    33,
    34,
    17_088,
    Sha2L1<16, 34>,
);

define_slh_dsa!(
    SlhDsaSha2_192sSecretKey,
    SlhDsaSha2_192sPublicKey,
    SLH_DSA_SHA2_192S_PUBLIC_KEY_SIZE,
    SLH_DSA_SHA2_192S_SECRET_KEY_SIZE,
    SLH_DSA_SHA2_192S_SEED_SIZE,
    SLH_DSA_SHA2_192S_SIGNATURE_SIZE,
    "SLH-DSA-SHA2-192s",
    ParameterSet::Sha2_192s,
    24,
    7,
    9,
    14,
    17,
    39,
    16_224,
    Sha2L35<24, 39>,
);

define_slh_dsa!(
    SlhDsaSha2_192fSecretKey,
    SlhDsaSha2_192fPublicKey,
    SLH_DSA_SHA2_192F_PUBLIC_KEY_SIZE,
    SLH_DSA_SHA2_192F_SECRET_KEY_SIZE,
    SLH_DSA_SHA2_192F_SEED_SIZE,
    SLH_DSA_SHA2_192F_SIGNATURE_SIZE,
    "SLH-DSA-SHA2-192f",
    ParameterSet::Sha2_192f,
    24,
    22,
    3,
    8,
    33,
    42,
    35_664,
    Sha2L35<24, 42>,
);

define_slh_dsa!(
    SlhDsaSha2_256sSecretKey,
    SlhDsaSha2_256sPublicKey,
    SLH_DSA_SHA2_256S_PUBLIC_KEY_SIZE,
    SLH_DSA_SHA2_256S_SECRET_KEY_SIZE,
    SLH_DSA_SHA2_256S_SEED_SIZE,
    SLH_DSA_SHA2_256S_SIGNATURE_SIZE,
    "SLH-DSA-SHA2-256s",
    ParameterSet::Sha2_256s,
    32,
    8,
    8,
    14,
    22,
    47,
    29_792,
    Sha2L35<32, 47>,
);

define_slh_dsa!(
    SlhDsaSha2_256fSecretKey,
    SlhDsaSha2_256fPublicKey,
    SLH_DSA_SHA2_256F_PUBLIC_KEY_SIZE,
    SLH_DSA_SHA2_256F_SECRET_KEY_SIZE,
    SLH_DSA_SHA2_256F_SEED_SIZE,
    SLH_DSA_SHA2_256F_SIGNATURE_SIZE,
    "SLH-DSA-SHA2-256f",
    ParameterSet::Sha2_256f,
    32,
    17,
    4,
    9,
    35,
    49,
    49_856,
    Sha2L35<32, 49>,
);

define_slh_dsa!(
    SlhDsaShake_128sSecretKey,
    SlhDsaShake_128sPublicKey,
    SLH_DSA_SHAKE_128S_PUBLIC_KEY_SIZE,
    SLH_DSA_SHAKE_128S_SECRET_KEY_SIZE,
    SLH_DSA_SHAKE_128S_SEED_SIZE,
    SLH_DSA_SHAKE_128S_SIGNATURE_SIZE,
    "SLH-DSA-SHAKE-128s",
    ParameterSet::Shake_128s,
    16,
    7,
    9,
    12,
    14,
    30,
    7_856,
    ShakeHash<16, 30>,
);

define_slh_dsa!(
    SlhDsaShake_128fSecretKey,
    SlhDsaShake_128fPublicKey,
    SLH_DSA_SHAKE_128F_PUBLIC_KEY_SIZE,
    SLH_DSA_SHAKE_128F_SECRET_KEY_SIZE,
    SLH_DSA_SHAKE_128F_SEED_SIZE,
    SLH_DSA_SHAKE_128F_SIGNATURE_SIZE,
    "SLH-DSA-SHAKE-128f",
    ParameterSet::Shake_128f,
    16,
    22,
    3,
    6,
    33,
    34,
    17_088,
    ShakeHash<16, 34>,
);

define_slh_dsa!(
    SlhDsaShake_192sSecretKey,
    SlhDsaShake_192sPublicKey,
    SLH_DSA_SHAKE_192S_PUBLIC_KEY_SIZE,
    SLH_DSA_SHAKE_192S_SECRET_KEY_SIZE,
    SLH_DSA_SHAKE_192S_SEED_SIZE,
    SLH_DSA_SHAKE_192S_SIGNATURE_SIZE,
    "SLH-DSA-SHAKE-192s",
    ParameterSet::Shake_192s,
    24,
    7,
    9,
    14,
    17,
    39,
    16_224,
    ShakeHash<24, 39>,
);

define_slh_dsa!(
    SlhDsaShake_192fSecretKey,
    SlhDsaShake_192fPublicKey,
    SLH_DSA_SHAKE_192F_PUBLIC_KEY_SIZE,
    SLH_DSA_SHAKE_192F_SECRET_KEY_SIZE,
    SLH_DSA_SHAKE_192F_SEED_SIZE,
    SLH_DSA_SHAKE_192F_SIGNATURE_SIZE,
    "SLH-DSA-SHAKE-192f",
    ParameterSet::Shake_192f,
    24,
    22,
    3,
    8,
    33,
    42,
    35_664,
    ShakeHash<24, 42>,
);

define_slh_dsa!(
    SlhDsaShake_256sSecretKey,
    SlhDsaShake_256sPublicKey,
    SLH_DSA_SHAKE_256S_PUBLIC_KEY_SIZE,
    SLH_DSA_SHAKE_256S_SECRET_KEY_SIZE,
    SLH_DSA_SHAKE_256S_SEED_SIZE,
    SLH_DSA_SHAKE_256S_SIGNATURE_SIZE,
    "SLH-DSA-SHAKE-256s",
    ParameterSet::Shake_256s,
    32,
    8,
    8,
    14,
    22,
    47,
    29_792,
    ShakeHash<32, 47>,
);

define_slh_dsa!(
    SlhDsaShake_256fSecretKey,
    SlhDsaShake_256fPublicKey,
    SLH_DSA_SHAKE_256F_PUBLIC_KEY_SIZE,
    SLH_DSA_SHAKE_256F_SECRET_KEY_SIZE,
    SLH_DSA_SHAKE_256F_SEED_SIZE,
    SLH_DSA_SHAKE_256F_SIGNATURE_SIZE,
    "SLH-DSA-SHAKE-256f",
    ParameterSet::Shake_256f,
    32,
    17,
    4,
    9,
    35,
    49,
    49_856,
    ShakeHash<32, 49>,
);
