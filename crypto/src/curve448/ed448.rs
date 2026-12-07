use constant_time_eq::constant_time_eq_n;

use super::curve448::{FieldElement, U448};
use crate::{EllipticCurveError, Xof, sha3::Shake256};

pub const SECRET_KEY_SIZE: usize = 57;
pub const PUBLIC_KEY_SIZE: usize = 57;
pub const SIGNATURE_SIZE: usize = 114;
pub const CONTEXT_MAX_SIZE: usize = 255;

/// Order of the prime-order subgroup of edwards448.
const MODULUS_L: U448 = U448::from_limbs([
    0x2378_c292_ab58_44f3,
    0x216c_c272_8dc5_8f55,
    0xc44e_db49_aed6_3690,
    0xffff_ffff_7cca_23e9,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0x3fff_ffff_ffff_ffff,
]);

/// `floor(2^896 / L)`, used for Barrett multiplication modulo `L`.
const BAR_MU_L: [u64; 8] = [
    0xc873_d6d5_4a7b_b0e0,
    0xe933_d8d7_23a7_0aad,
    0xbb12_4b65_129c_96fd,
    0x0000_0008_335d_c163,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0004,
];

/// `2^64 mod L`.
const R64: U448 = U448::from_limbs([0, 1, 0, 0, 0, 0, 0]);

/// `-d = 39081`, used for cheaper multiplication by the curve constant.
const EDWARDS_D_ABS: u64 = 39081;

/// The Ed448 curve constant `d = -39081 mod p`.
#[cfg(test)]
const EDWARDS_D: FieldElement = FieldElement(U448::from_limbs([
    0xffff_ffff_ffff_6756,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_fffe_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
]));

/// The Ed448 base point from RFC 8032 / RFC 7748.
const BASEPOINT: EdwardsPoint = EdwardsPoint {
    x: FieldElement(U448::from_limbs([
        0x2626_a82b_c70c_c05e,
        0x433b_80e1_8b00_938e,
        0x12ae_1af7_2ab6_6511,
        0xea6d_e324_a3d3_a464,
        0x9e14_6570_470f_1767,
        0x221d_15a6_22bf_36da,
        0x4f19_70c6_6bed_0ded,
    ])),
    y: FieldElement(U448::from_limbs([
        0x9808_795b_f230_fa14,
        0xfdbd_132c_4ed7_c8ad,
        0x3ad3_ff1c_e67c_39c4,
        0x8778_9c1e_05a0_c2d7,
        0x4bea_7373_6ca3_9840,
        0x8876_2037_56c9_c762,
        0x693f_4671_6eb6_bc24,
    ])),
    z: FieldElement::ONE,
    t: FieldElement(U448::from_limbs([
        0xeb06_624e_82af_95f3,
        0xf78f_a07d_8566_2d1d,
        0xf179_de90_b5b2_7da1,
        0x60d7_1667_e235_6d58,
        0xc505_6a18_3f84_51d2,
        0xcec3_9d2d_508d_91c9,
        0xc75e_b58a_ee22_1c6c,
    ])),
};

#[cfg(test)]
const BASEPOINT_COMPRESSED: [u8; PUBLIC_KEY_SIZE] = [
    0x14, 0xfa, 0x30, 0xf2, 0x5b, 0x79, 0x08, 0x98, 0xad, 0xc8, 0xd7, 0x4e, 0x2c, 0x13, 0xbd, 0xfd, 0xc4, 0x39, 0x7c,
    0xe6, 0x1c, 0xff, 0xd3, 0x3a, 0xd7, 0xc2, 0xa0, 0x05, 0x1e, 0x9c, 0x78, 0x87, 0x40, 0x98, 0xa3, 0x6c, 0x73, 0x73,
    0xea, 0x4b, 0x62, 0xc7, 0xc9, 0x56, 0x37, 0x20, 0x76, 0x88, 0x24, 0xbc, 0xb6, 0x6e, 0x71, 0x46, 0x3f, 0x69, 0x00,
];

/// Ed448 signing key (RFC 8032).
///
/// # Generating a key
///
/// ```ignore
/// use crypto::curve448::ed448::SecretKey;
///
/// let key = SecretKey::generate().unwrap();
/// let public_key = key.public_key();
/// ```
///
/// # Signing and verification
///
/// ```ignore
/// use crypto::curve448::ed448::SecretKey;
///
/// let key = SecretKey::generate().unwrap();
/// let public_key = key.public_key();
/// let signature = key.sign(b"message");
/// assert!(public_key.verify(b"message", &signature).is_ok());
/// ```
#[derive(Clone)]
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
pub struct SecretKey {
    seed: [u8; SECRET_KEY_SIZE],
    scalar: Scalar,
    prefix: [u8; 57],
    public_point: EdwardsPoint,
    public_bytes: [u8; PUBLIC_KEY_SIZE],
}

/// Secret keys compare by their raw 57-byte seed in constant time.
///
/// The cached scalar, prefix and public point are derived deterministically
/// from the seed, so they do not need to be compared.
impl PartialEq for SecretKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq_n(&self.seed, &other.seed)
    }
}

impl Eq for SecretKey {}

impl SecretKey {
    /// Generates a fresh random secret key.
    ///
    /// Returns [`EllipticCurveError::Random`] when the operating system's
    /// random number generator is unavailable or fails.
    #[cfg(feature = "random")]
    pub fn generate() -> Result<SecretKey, EllipticCurveError> {
        let seed: [u8; SECRET_KEY_SIZE] = crate::random::bytes()?;
        Ok(SecretKey::from_bytes(&seed))
    }

    /// Creates a signing key from a 57-byte RFC 8032 seed.
    pub fn from_bytes(seed: &[u8; SECRET_KEY_SIZE]) -> SecretKey {
        let (scalar, prefix) = expand_secret(seed);
        let public_point = scalar_mul_base(&scalar.0);
        let public_bytes = public_point
            .to_bytes()
            .expect("basepoint multiplication must produce a valid point");
        SecretKey {
            seed: *seed,
            scalar,
            prefix,
            public_point,
            public_bytes,
        }
    }

    #[inline]
    pub fn to_bytes(&self) -> [u8; SECRET_KEY_SIZE] {
        self.seed
    }

    #[inline]
    pub fn public_key(&self) -> PublicKey {
        PublicKey {
            point: self.public_point,
            bytes: self.public_bytes,
        }
    }

    /// Signs `message` with pure Ed448 using an empty context.
    ///
    /// This is equivalent to `sign_with_context(message, b"")`. For the
    /// prehashed Ed448ph variant, use [`sign_ph`](Self::sign_ph).
    pub fn sign(&self, message: &[u8]) -> [u8; SIGNATURE_SIZE] {
        self.sign_inner(message, b"", false)
    }

    /// Signs `message` with pure Ed448 using `context`.
    ///
    /// Ed448 supports context strings directly; they are domain-separated via
    /// RFC 8032 `dom4`. `context` must not exceed [`CONTEXT_MAX_SIZE`] bytes;
    /// longer contexts are rejected with [`EllipticCurveError::InvalidContext`].
    ///
    /// For the prehashed Ed448ph variant, use [`sign_ph`](Self::sign_ph).
    pub fn sign_with_context(
        &self,
        message: &[u8],
        context: &[u8],
    ) -> Result<[u8; SIGNATURE_SIZE], EllipticCurveError> {
        check_context(context)?;
        Ok(self.sign_inner(message, context, false))
    }

    /// Signs `message` with Ed448ph (RFC 8032 prehashed variant).
    ///
    /// `message` is hashed internally with `SHAKE256(message, 64)` before the
    /// Ed448 signature is computed. Use [`sign`](Self::sign) or
    /// [`sign_with_context`](Self::sign_with_context) for pure Ed448, which
    /// signs the message directly.
    ///
    /// `context` must not exceed [`CONTEXT_MAX_SIZE`] bytes.
    #[doc(alias = "Ed448ph")]
    pub fn sign_ph(&self, message: &[u8], context: &[u8]) -> Result<[u8; SIGNATURE_SIZE], EllipticCurveError> {
        check_context(context)?;
        Ok(self.sign_inner(message, context, true))
    }

    fn sign_inner(&self, message: &[u8], context: &[u8], prehash: bool) -> [u8; SIGNATURE_SIZE] {
        let phflag = u8::from(prehash);
        let mut prehash_buf = [0u8; 64];
        let phm: &[u8] = if prehash {
            Shake256::hash(message, &mut prehash_buf);
            &prehash_buf
        } else {
            message
        };

        let mut nonce_buffer = [0u8; 114];
        let mut hasher = Shake256::new();
        absorb_dom(&mut hasher, phflag, context);
        hasher.absorb(&self.prefix);
        hasher.absorb(phm);
        hasher.squeeze(&mut nonce_buffer);
        let mut r = Scalar::reduce_bytes_mod_l(&nonce_buffer);

        let r_point = scalar_mul_base(&r.0);
        let r_bytes = r_point
            .to_bytes()
            .expect("basepoint multiplication must produce a valid point");

        let mut challenge_buffer = [0u8; 114];
        let mut hasher = Shake256::new();
        absorb_dom(&mut hasher, phflag, context);
        hasher.absorb(&r_bytes);
        hasher.absorb(&self.public_bytes);
        hasher.absorb(phm);
        hasher.squeeze(&mut challenge_buffer);
        let k = Scalar::reduce_bytes_mod_l(&challenge_buffer);

        let s = r.add(&k.mul(&self.scalar));

        let mut signature = [0u8; SIGNATURE_SIZE];
        signature[..PUBLIC_KEY_SIZE].copy_from_slice(&r_bytes);
        signature[PUBLIC_KEY_SIZE..].copy_from_slice(&s.to_bytes());

        wipe(&mut r);
        wipe(&mut prehash_buf);
        wipe(&mut nonce_buffer);
        wipe(&mut challenge_buffer);
        signature
    }
}

impl From<&[u8; SECRET_KEY_SIZE]> for SecretKey {
    fn from(bytes: &[u8; SECRET_KEY_SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for SecretKey {
    type Error = EllipticCurveError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self::from_bytes(bytes.try_into().map_err(|_| EllipticCurveError::InvalidKey)?))
    }
}

/// Ed448 public key for signature verification (RFC 8032).
///
/// Decoding is strict: non-canonical encodings, off-curve points, small-order
/// points, and points with a non-zero torsion component are rejected. Honest
/// Ed448 keys are always in the prime-order subgroup and are accepted.
///
/// The subgroup check performed by [`PublicKey::from_bytes`] costs roughly
/// one scalar multiplication. It is intended for keys imported once and used
/// for many verifications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
    point: EdwardsPoint,
    bytes: [u8; PUBLIC_KEY_SIZE],
}

impl PublicKey {
    /// Decodes a public key from its 57-byte encoding.
    ///
    /// The decoder rejects non-canonical `y` coordinates, unused encoding
    /// bits, points not on edwards448, small-order points, and points outside
    /// the prime-order subgroup. The subgroup check costs roughly one scalar
    /// multiplication.
    ///
    /// # Errors
    ///
    /// Returns [`EllipticCurveError::InvalidKey`] when the input is not a
    /// canonical point encoding, does not lie on edwards448, has small order,
    /// or has a non-zero torsion component.
    pub fn from_bytes(key: &[u8; PUBLIC_KEY_SIZE]) -> Result<PublicKey, EllipticCurveError> {
        let point = EdwardsPoint::from_bytes(key).ok_or(EllipticCurveError::InvalidKey)?;
        if point.is_small_order() || !point.is_torsion_free() {
            return Err(EllipticCurveError::InvalidKey);
        }
        Ok(PublicKey {
            point,
            bytes: *key,
        })
    }

    #[inline]
    pub fn to_bytes(&self) -> [u8; PUBLIC_KEY_SIZE] {
        self.bytes
    }

    /// Verifies a pure Ed448 signature with an empty context.
    ///
    /// This is equivalent to `verify_with_context(message, signature, b"")`.
    /// For Ed448ph signatures, use [`verify_ph`](Self::verify_ph).
    ///
    /// Verification uses the cofactorless equation `[S]B = R + [k]A` with a
    /// canonical, on-curve, non-small-order R. Signatures that only satisfy a
    /// cofactored equation are rejected.
    pub fn verify(&self, message: &[u8], signature: &[u8; SIGNATURE_SIZE]) -> Result<(), EllipticCurveError> {
        self.verify_inner(message, signature, b"", false)
    }

    /// Verifies a pure Ed448 signature with `context`.
    ///
    /// Ed448 supports context strings directly; they are domain-separated via
    /// RFC 8032 `dom4`. For Ed448ph signatures, use
    /// [`verify_ph`](Self::verify_ph).
    ///
    /// # Errors
    ///
    /// Returns [`EllipticCurveError::InvalidContext`] when `context` is longer
    /// than [`CONTEXT_MAX_SIZE`], and
    /// [`EllipticCurveError::InvalidSignature`] when the signature is invalid.
    pub fn verify_with_context(
        &self,
        message: &[u8],
        signature: &[u8; SIGNATURE_SIZE],
        context: &[u8],
    ) -> Result<(), EllipticCurveError> {
        check_context(context)?;
        self.verify_inner(message, signature, context, false)
    }

    /// Verifies an Ed448ph signature (RFC 8032 prehashed variant).
    ///
    /// `message` is hashed internally with `SHAKE256(message, 64)` before
    /// verification. Use [`verify`](Self::verify) or
    /// [`verify_with_context`](Self::verify_with_context) for pure Ed448.
    ///
    /// # Errors
    ///
    /// Returns [`EllipticCurveError::InvalidContext`] when `context` is longer
    /// than [`CONTEXT_MAX_SIZE`], and
    /// [`EllipticCurveError::InvalidSignature`] when the signature is invalid.
    #[doc(alias = "Ed448ph")]
    pub fn verify_ph(
        &self,
        message: &[u8],
        signature: &[u8; SIGNATURE_SIZE],
        context: &[u8],
    ) -> Result<(), EllipticCurveError> {
        check_context(context)?;
        self.verify_inner(message, signature, context, true)
    }

    /// Returns `true` when this point is in the prime-order subgroup.
    ///
    /// [`PublicKey::from_bytes`] already enforces this, so the method is
    /// mainly useful for diagnostics and tests.
    #[inline]
    pub fn is_torsion_free(&self) -> bool {
        self.point.is_torsion_free()
    }

    /// Converts this Ed448 public key to the 56-byte little-endian
    /// u-coordinate of the corresponding Curve448 (X448) public key.
    ///
    /// The conversion uses the 4-isogeny map `u = (y/x)^2` between edwards448
    /// and curve448, not the birational map used by Ed25519.
    ///
    /// Returns `None` when `x = 0` (the identity and the order-2 point). Such
    /// keys are already rejected by [`PublicKey::from_bytes`].
    pub fn to_montgomery_u(&self) -> Option<[u8; 56]> {
        self.to_montgomery_field().map(FieldElement::to_bytes)
    }

    pub(crate) fn to_montgomery_field(&self) -> Option<FieldElement> {
        self.point.to_montgomery_u()
    }

    fn verify_inner(
        &self,
        message: &[u8],
        signature: &[u8; SIGNATURE_SIZE],
        context: &[u8],
        prehash: bool,
    ) -> Result<(), EllipticCurveError> {
        let r_bytes: &[u8; PUBLIC_KEY_SIZE] = (&signature[..PUBLIC_KEY_SIZE])
            .try_into()
            .expect("signature length is fixed");
        if !has_canonical_y_encoding(r_bytes) {
            return Err(EllipticCurveError::InvalidSignature);
        }
        // Decode R before doing the expensive scalar multiplications. This
        // rejects off-curve and non-decodable encodings early and matches the
        // RFC 8032 requirement to decode R. Small-order R is also rejected:
        // it cannot contribute a valid cofactorless signature under a
        // torsion-free public key, and rejecting it keeps the verification
        // policy strict.
        let r_point = EdwardsPoint::from_bytes(r_bytes).ok_or(EllipticCurveError::InvalidSignature)?;
        if r_point.is_small_order() {
            return Err(EllipticCurveError::InvalidSignature);
        }

        let s_bytes: &[u8; 57] = (&signature[PUBLIC_KEY_SIZE..])
            .try_into()
            .expect("signature length is fixed");
        let s = Scalar::from_canonical_bytes(s_bytes).ok_or(EllipticCurveError::InvalidSignature)?;

        let phflag = u8::from(prehash);
        let mut prehash_buf = [0u8; 64];
        let phm: &[u8] = if prehash {
            Shake256::hash(message, &mut prehash_buf);
            &prehash_buf
        } else {
            message
        };

        let mut challenge_buffer = [0u8; 114];
        let mut hasher = Shake256::new();
        absorb_dom(&mut hasher, phflag, context);
        hasher.absorb(r_bytes);
        hasher.absorb(&self.bytes);
        hasher.absorb(phm);
        hasher.squeeze(&mut challenge_buffer);
        let k = Scalar::reduce_bytes_mod_l(&challenge_buffer);

        // Verification inputs are public, so a variable-time double-base
        // multiplication is safe and shares the doublings.
        let expected_r = double_scalar_mul_vartime(&s.0, &BASEPOINT, &k.0, &self.point.negate());

        wipe(&mut prehash_buf);
        wipe(&mut challenge_buffer);

        if expected_r.ct_eq(&r_point) {
            Ok(())
        } else {
            Err(EllipticCurveError::InvalidSignature)
        }
    }
}

impl TryFrom<&[u8]> for PublicKey {
    type Error = EllipticCurveError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Self::from_bytes(bytes.try_into().map_err(|_| EllipticCurveError::InvalidKey)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize))]
struct Scalar(U448);

impl Scalar {
    fn from_canonical_bytes(bytes: &[u8; 57]) -> Option<Self> {
        if bytes[56] != 0 {
            return None;
        }
        let value = U448::from_le_slice(&bytes[..56]);
        if value.ct_ge(&MODULUS_L) {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Reduces an arbitrary-length little-endian byte string modulo `L`.
    fn reduce_bytes_mod_l(bytes: &[u8]) -> Self {
        let chunks = bytes.len().div_ceil(8);
        let mut accumulator = U448::ZERO;
        let mut chunk_index = chunks;
        while chunk_index > 0 {
            chunk_index -= 1;
            let start = chunk_index * 8;
            let end = usize::min(start + 8, bytes.len());
            let mut chunk = [0u8; 8];
            chunk[..end - start].copy_from_slice(&bytes[start..end]);
            let chunk = u64::from_le_bytes(chunk);

            accumulator = accumulator.mul_mod_barrett_w::<16>(&R64, &MODULUS_L, &BAR_MU_L);
            accumulator = accumulator.add_mod(&U448::from_u64(chunk), &MODULUS_L);
        }
        Self(accumulator)
    }

    #[inline]
    fn to_bytes(self) -> [u8; 57] {
        let mut bytes = [0u8; 57];
        bytes[..56].copy_from_slice(&self.0.to_le_bytes_fixed::<56>());
        bytes
    }

    #[inline]
    fn add(&self, rhs: &Self) -> Self {
        Self(self.0.add_mod(&rhs.0, &MODULUS_L))
    }

    #[inline]
    fn mul(&self, rhs: &Self) -> Self {
        Self(self.0.mul_mod_barrett_w::<16>(&rhs.0, &MODULUS_L, &BAR_MU_L))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize))]
struct EdwardsPoint {
    x: FieldElement,
    y: FieldElement,
    z: FieldElement,
    t: FieldElement,
}

impl EdwardsPoint {
    #[inline]
    fn identity() -> Self {
        Self {
            x: FieldElement::ZERO,
            y: FieldElement::ONE,
            z: FieldElement::ONE,
            t: FieldElement::ZERO,
        }
    }

    #[inline]
    fn from_affine(x: FieldElement, y: FieldElement) -> Self {
        Self {
            x,
            y,
            z: FieldElement::ONE,
            t: x.mul(y),
        }
    }

    fn from_bytes(bytes: &[u8; PUBLIC_KEY_SIZE]) -> Option<Self> {
        if bytes[56] & 0x7f != 0 {
            return None;
        }

        let sign = (bytes[56] >> 7) != 0;
        let mut y_bytes = [0u8; 56];
        y_bytes.copy_from_slice(&bytes[..56]);
        let y = FieldElement::from_canonical_bytes(&y_bytes)?;

        let y2 = y.square();
        let u = y2.sub(FieldElement::ONE);
        let v = y2.mul_u64(EDWARDS_D_ABS).negate().sub(FieldElement::ONE);
        let mut x = FieldElement::sqrt_ratio(&u, &v)?;

        if x.is_zero() && sign {
            return None;
        }
        if x.is_odd() != sign {
            x = x.negate();
        }
        Some(Self::from_affine(x, y))
    }

    fn to_bytes(self) -> Option<[u8; PUBLIC_KEY_SIZE]> {
        let inv_z = self.z.invert()?;
        let x = self.x.mul(inv_z);
        let y = self.y.mul(inv_z);

        let mut bytes = [0u8; PUBLIC_KEY_SIZE];
        bytes[..56].copy_from_slice(&y.to_bytes());
        if x.is_odd() {
            bytes[56] = 0x80;
        }
        Some(bytes)
    }

    /// Extended-coordinate addition for the untwisted Ed448 curve (`a = 1`).
    #[inline]
    fn add(&self, rhs: &Self) -> Self {
        let a = self.x.mul(rhs.x);
        let b = self.y.mul(rhs.y);
        let c = self.t.mul_u64(EDWARDS_D_ABS).negate().mul(rhs.t);
        let d = self.z.mul(rhs.z);
        let e = self.x.add(self.y).mul(rhs.x.add(rhs.y)).sub(a).sub(b);
        let f = d.sub(c);
        let g = d.add(c);
        let h = b.sub(a);
        Self {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    /// Doubling in extended coordinates for the untwisted curve (`a = 1`).
    ///
    /// Uses the 4M + 4S formula: `C = 2Z^2`, `D = X^2`, and no multiplication
    /// by the curve constant.
    #[inline]
    fn double(&self) -> Self {
        let a = self.x.square();
        let b = self.y.square();
        let z2 = self.z.square();
        let c = z2.add(z2);
        let d = a;
        let e = self.x.add(self.y).square().sub(a).sub(b);
        let g = d.add(b);
        let f = g.sub(c);
        let h = d.sub(b);
        Self {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    #[inline]
    fn negate(&self) -> Self {
        Self {
            x: self.x.negate(),
            y: self.y,
            z: self.z,
            t: self.t.negate(),
        }
    }

    #[inline]
    fn is_identity(&self) -> bool {
        self.x.is_zero() && self.y.ct_eq(&self.z)
    }

    /// Projective point equality: `(X1:Y1:Z1) == (X2:Y2:Z2)`. The points must
    /// have non-zero `Z`.
    #[inline]
    fn ct_eq(&self, rhs: &Self) -> bool {
        self.x.mul(rhs.z).ct_eq(&rhs.x.mul(self.z)) && self.y.mul(rhs.z).ct_eq(&rhs.y.mul(self.z))
    }

    #[cfg(feature = "std")]
    #[inline]
    fn double_n(&self, n: usize) -> Self {
        let mut point = *self;
        let mut i = 0usize;
        while i < n {
            point = point.double();
            i += 1;
        }
        point
    }

    #[inline]
    fn mul_by_cofactor(&self) -> Self {
        self.double().double()
    }

    #[inline]
    fn is_small_order(&self) -> bool {
        self.mul_by_cofactor().is_identity()
    }

    #[inline]
    fn is_torsion_free(&self) -> bool {
        scalar_mul_vartime(self, &MODULUS_L).is_identity()
    }

    fn to_montgomery_u(&self) -> Option<FieldElement> {
        // (y/x)^2 = (Y/X)^2: the projective Z coordinate cancels, so only X
        // needs to be inverted.
        let inv_x = self.x.invert()?;
        Some(self.y.mul(inv_x).square())
    }

    #[inline]
    fn select(a: &Self, b: &Self, choice: bool) -> Self {
        Self {
            x: FieldElement::select(&a.x, &b.x, choice),
            y: FieldElement::select(&a.y, &b.y, choice),
            z: FieldElement::select(&a.z, &b.z, choice),
            t: FieldElement::select(&a.t, &b.t, choice),
        }
    }
}

#[cfg(any(not(feature = "std"), test))]
fn scalar_mul(point: &EdwardsPoint, scalar: &U448) -> EdwardsPoint {
    let mut table = [EdwardsPoint::identity(); 16];
    table[1] = *point;
    let mut i = 2;
    while i < 16 {
        table[i] = table[i - 1].add(point);
        i += 1;
    }
    scalar_mul_table(&table, scalar)
}

/// Number of bits in one comb digit.
#[cfg(feature = "std")]
const COMB_DIGITS: usize = 5;
/// Distance between the bits that form one comb digit.
#[cfg(feature = "std")]
const COMB_STRIDE: usize = 90;
/// Number of comb digits needed for a 448-bit scalar.
#[cfg(feature = "std")]
const COMB_WINDOWS: usize = 90;
/// Number of precomputed comb entries.
#[cfg(feature = "std")]
const COMB_TABLE_SIZE: usize = 1 << COMB_DIGITS;

#[cfg(feature = "std")]
fn comb_digit(scalar: &U448, window: usize) -> usize {
    let mut digit = 0usize;
    let mut j = 0usize;
    while j < COMB_DIGITS {
        // `bit` is branchless; converting the bool to usize keeps the digit
        // extraction independent of the secret scalar bits.
        digit |= (scalar.bit(window + j * COMB_STRIDE) as usize) << j;
        j += 1;
    }
    digit
}

#[cfg(feature = "std")]
fn base_comb_table() -> [EdwardsPoint; COMB_TABLE_SIZE] {
    let mut powers = [EdwardsPoint::identity(); COMB_DIGITS];
    powers[0] = BASEPOINT;
    let mut j = 1;
    while j < COMB_DIGITS {
        powers[j] = powers[j - 1].double_n(COMB_STRIDE);
        j += 1;
    }

    let mut table = [EdwardsPoint::identity(); COMB_TABLE_SIZE];
    let mut t = 1usize;
    while t < COMB_TABLE_SIZE {
        let low_bit = t.trailing_zeros() as usize;
        table[t] = table[t & (t - 1)].add(&powers[low_bit]);
        t += 1;
    }
    table
}

#[cfg(feature = "std")]
fn scalar_mul_base(scalar: &U448) -> EdwardsPoint {
    use std::sync::LazyLock;
    static TABLE: LazyLock<[EdwardsPoint; COMB_TABLE_SIZE]> = LazyLock::new(base_comb_table);

    let table = &*TABLE;
    let mut result = EdwardsPoint::identity();
    let mut window = COMB_WINDOWS;
    while window > 0 {
        window -= 1;
        result = result.double();
        let digit = comb_digit(scalar, window);
        result = result.add(&ct_select_from_table(table, digit));
    }
    result
}

#[cfg(not(feature = "std"))]
#[inline]
fn scalar_mul_base(scalar: &U448) -> EdwardsPoint {
    scalar_mul(&BASEPOINT, scalar)
}

/// Derives the X448 public u-coordinate for a clamped 56-byte scalar.
///
/// The X448 base point is the 4-isogeny image of the Ed448 base point, so the
/// same fixed-base multiplication can be used instead of a Montgomery ladder.
pub(crate) fn base_mul_to_montgomery(scalar: &[u8; 56]) -> FieldElement {
    let scalar = U448::from_le_slice(scalar);
    scalar_mul_base(&scalar).to_montgomery_u().unwrap_or(FieldElement::ZERO)
}

#[cfg(any(not(feature = "std"), test))]
fn scalar_mul_table(table: &[EdwardsPoint; 16], scalar: &U448) -> EdwardsPoint {
    let mut result = EdwardsPoint::identity();
    let mut window = 111usize;
    loop {
        let index = scalar_window(scalar, window);
        let selected = ct_select_from_table(table, index);
        result = result.add(&selected);
        if window == 0 {
            break;
        }
        result = result.double().double().double().double();
        window -= 1;
    }
    result
}

#[inline]
fn ct_select_from_table<const N: usize>(table: &[EdwardsPoint; N], index: usize) -> EdwardsPoint {
    let mut result = table[0];
    let mut i = 1;
    while i < N {
        let diff = i ^ index;
        let choice = ((diff.wrapping_sub(1) >> (usize::BITS - 1)) & 1) != 0;
        result = EdwardsPoint::select(&table[i], &result, choice);
        i += 1;
    }
    result
}

/// Variable-time fixed-window multiplication for public inputs.
#[inline]
fn scalar_mul_vartime(point: &EdwardsPoint, scalar: &U448) -> EdwardsPoint {
    let mut table = [EdwardsPoint::identity(); 16];
    table[1] = *point;
    let mut i = 2;
    while i < 16 {
        table[i] = table[i - 1].add(point);
        i += 1;
    }

    let mut result = EdwardsPoint::identity();
    let mut window = 112usize;
    while window > 0 {
        window -= 1;
        result = result.double().double().double().double();
        let index = scalar_window(scalar, window);
        if index != 0 {
            result = result.add(&table[index]);
        }
    }
    result
}

/// Variable-time double-base multiplication `a * p + b * q` for public inputs.
#[inline]
fn double_scalar_mul_vartime(a: &U448, p: &EdwardsPoint, b: &U448, q: &EdwardsPoint) -> EdwardsPoint {
    let mut p_table = [EdwardsPoint::identity(); 16];
    p_table[1] = *p;
    let mut q_table = [EdwardsPoint::identity(); 16];
    q_table[1] = *q;
    let mut i = 2;
    while i < 16 {
        p_table[i] = p_table[i - 1].add(p);
        q_table[i] = q_table[i - 1].add(q);
        i += 1;
    }

    let mut result = EdwardsPoint::identity();
    let mut window = 112usize;
    while window > 0 {
        window -= 1;
        result = result.double().double().double().double();
        let p_index = scalar_window(a, window);
        if p_index != 0 {
            result = result.add(&p_table[p_index]);
        }
        let q_index = scalar_window(b, window);
        if q_index != 0 {
            result = result.add(&q_table[q_index]);
        }
    }
    result
}

#[inline]
fn scalar_window(scalar: &U448, window: usize) -> usize {
    let bit_pos = window * 4;
    let limb = scalar.limbs[bit_pos / 64];
    ((limb >> (bit_pos % 64)) & 0xf) as usize
}

fn expand_secret(seed: &[u8; SECRET_KEY_SIZE]) -> (Scalar, [u8; 57]) {
    let mut digest = [0u8; 114];
    Shake256::hash(seed, &mut digest);

    digest[0] &= 0xfc;
    digest[55] |= 0x80;
    digest[56] = 0;

    let scalar = Scalar::reduce_bytes_mod_l(&digest[..57]);
    let mut prefix = [0u8; 57];
    prefix.copy_from_slice(&digest[57..]);
    wipe(&mut digest);
    (scalar, prefix)
}

#[inline]
fn check_context(context: &[u8]) -> Result<(), EllipticCurveError> {
    if context.len() > CONTEXT_MAX_SIZE {
        Err(EllipticCurveError::InvalidContext)
    } else {
        Ok(())
    }
}

#[inline]
fn absorb_dom(hasher: &mut Shake256, phflag: u8, context: &[u8]) {
    debug_assert!(context.len() <= CONTEXT_MAX_SIZE);
    hasher.absorb(b"SigEd448");
    hasher.absorb(&[phflag, context.len() as u8]);
    hasher.absorb(context);
}

/// Cheap check that `bytes` has a canonical y-coordinate and zero unused
/// encoding bits. The caller still decodes the point to validate the sign and
/// curve equation.
fn has_canonical_y_encoding(bytes: &[u8; PUBLIC_KEY_SIZE]) -> bool {
    if bytes[56] & 0x7f != 0 {
        return false;
    }
    let mut y = [0u8; 56];
    y.copy_from_slice(&bytes[..56]);
    FieldElement::from_canonical_bytes(&y).is_some()
}

#[inline]
#[cfg(feature = "zeroize")]
fn wipe<T: zeroize::Zeroize>(value: &mut T) {
    value.zeroize();
}

#[inline]
#[cfg(not(feature = "zeroize"))]
fn wipe<T>(_: &mut T) {}

#[cfg(test)]
mod tests {
    use random::{RngExt, thread_rng};

    use super::*;
    use crate::curve448::x448;

    #[test]
    fn secret_key_equality_compares_every_seed_bit() {
        let key = SecretKey::from_bytes(&[0x5au8; SECRET_KEY_SIZE]);
        assert!(key == key.clone());
        assert!(SecretKey::from_bytes(&key.to_bytes()) == key);

        for byte in 0..SECRET_KEY_SIZE {
            for bit in 0..8 {
                let mut other = key.clone();
                other.seed[byte] ^= 1 << bit;
                assert!(key != other, "difference in byte {byte} bit {bit} not detected");
            }
        }
    }

    #[cfg(feature = "zeroize")]
    #[test]
    fn secret_key_zeroize_clears_seed() {
        use zeroize::Zeroize;

        let mut key = SecretKey::from_bytes(&[1u8; SECRET_KEY_SIZE]);
        assert_ne!(key.to_bytes(), [0u8; SECRET_KEY_SIZE]);
        key.zeroize();
        assert_eq!(key.to_bytes(), [0u8; SECRET_KEY_SIZE]);
    }

    #[test]
    fn curve_constant_matches_small_constant_form() {
        assert_eq!(FieldElement::from_u64(EDWARDS_D_ABS).negate(), EDWARDS_D);
    }

    #[test]
    fn basepoint() {
        assert_eq!(BASEPOINT.to_bytes().unwrap(), BASEPOINT_COMPRESSED);
        assert_eq!(BASEPOINT.to_montgomery_u(), Some(FieldElement::from_u64(5)));
        assert!(!BASEPOINT.is_small_order());
        assert!(BASEPOINT.is_torsion_free());
        assert!(BASEPOINT.ct_eq(&BASEPOINT));

        let public_key = PublicKey::from_bytes(&BASEPOINT_COMPRESSED).unwrap();
        let mut five = [0u8; 56];
        five[0] = 5;
        assert_eq!(public_key.to_montgomery_u(), Some(five));
    }

    fn random_u448() -> U448 {
        let mut rng = thread_rng();
        let mut bytes = [0u8; 56];
        let mut i = 0usize;
        while i < 56 {
            bytes[i..i + 8].copy_from_slice(&rng.random::<u64>().to_le_bytes());
            i += 8;
        }
        U448::from_le_slice(&bytes)
    }

    #[cfg(feature = "std")]
    #[test]
    fn fixed_base_comb_matches_generic_scalar_mul() {
        for _ in 0..8 {
            let scalar = random_u448();
            assert!(scalar_mul_base(&scalar).ct_eq(&scalar_mul(&BASEPOINT, &scalar)));
        }
    }

    #[test]
    fn variable_time_scalar_multiplication_matches() {
        for _ in 0..6 {
            let scalar = random_u448();
            let point = BASEPOINT.double().add(&BASEPOINT);
            assert!(scalar_mul_vartime(&point, &scalar).ct_eq(&scalar_mul(&point, &scalar)));

            let a = random_u448();
            let b = random_u448();
            let expected = scalar_mul(&point, &a).add(&scalar_mul(&BASEPOINT, &b));
            assert!(double_scalar_mul_vartime(&a, &point, &b, &BASEPOINT).ct_eq(&expected));
        }
    }

    #[test]
    fn addition_and_doubling_match() {
        let mut point = BASEPOINT;
        for _ in 0..32 {
            assert!(point.double().ct_eq(&point.add(&point)));
            point = point.add(&BASEPOINT);
        }
    }

    #[test]
    fn identity_and_negation() {
        let identity = EdwardsPoint::identity();
        assert!(identity.is_identity());
        assert!(identity.is_small_order());
        assert_eq!(identity.add(&BASEPOINT), BASEPOINT);
        assert_eq!(BASEPOINT.add(&identity), BASEPOINT);
        assert!((BASEPOINT.add(&BASEPOINT.negate())).is_identity());
    }

    #[test]
    fn scalar_encoding_and_reduction() {
        let l = MODULUS_L.to_le_bytes_fixed::<56>();
        let mut l_bytes = [0u8; 57];
        l_bytes[..56].copy_from_slice(&l);
        assert!(Scalar::from_canonical_bytes(&l_bytes).is_none());

        let mut l_minus_one = l_bytes;
        l_minus_one[0] -= 1;
        assert!(Scalar::from_canonical_bytes(&l_minus_one).is_some());

        l_bytes[56] = 1;
        assert!(Scalar::from_canonical_bytes(&l_bytes).is_none());

        assert_eq!(Scalar::reduce_bytes_mod_l(&l).0, U448::ZERO);
        assert_eq!(Scalar::reduce_bytes_mod_l(&l_minus_one).0, MODULUS_L.sub_raw(&U448::ONE).0);

        let mut all_ones = [0xffu8; 114];
        let reduced = Scalar::reduce_bytes_mod_l(&all_ones);
        let expected = hex::decode_array::<56>(
            b"81dee731a93f88112e1dad8707160f80293ea637fb19e320c5b624bb85c972cf17ae447cc4a34bc19c1aaf70d0e4b7bc522029b723f83929",
        )
        .unwrap();
        assert_eq!(reduced.0.to_le_bytes_fixed::<56>(), expected);
        all_ones.fill(0);
    }

    #[test]
    fn constants_and_scalar_reduction_match_reference() {
        assert_eq!(MODULUS_L.bit_len(), 446);
        let mu = MODULUS_L.compute_mu_for_barrett();
        assert_eq!(&mu[..BAR_MU_L.len()], &BAR_MU_L);

        fn reference(bytes: &[u8]) -> U448 {
            let mut accumulator = U448::ZERO;
            let mut chunk_index = bytes.len().div_ceil(8);
            while chunk_index > 0 {
                chunk_index -= 1;
                let start = chunk_index * 8;
                let end = usize::min(start + 8, bytes.len());
                let mut chunk = [0u8; 8];
                chunk[..end - start].copy_from_slice(&bytes[start..end]);
                accumulator = accumulator.mul_mod(&R64, &MODULUS_L);
                accumulator = accumulator.add_mod(&U448::from_u64(u64::from_le_bytes(chunk)), &MODULUS_L);
            }
            accumulator
        }

        let mut rng = thread_rng();
        for len in [0usize, 1, 7, 8, 9, 55, 56, 57, 63, 64, 65, 113, 114, 115, 200] {
            let mut bytes = vec![0u8; len];
            let mut i = 0usize;
            while i < len {
                bytes[i..i + 8.min(len - i)].copy_from_slice(&rng.random::<u64>().to_le_bytes()[..8.min(len - i)]);
                i += 8;
            }
            assert_eq!(Scalar::reduce_bytes_mod_l(&bytes).0, reference(&bytes), "length {len}");
        }
    }

    #[test]
    fn small_order_points_are_detected() {
        let small_order: [[u8; PUBLIC_KEY_SIZE]; 4] = [
            [0u8; PUBLIC_KEY_SIZE],
            {
                let mut bytes = [0u8; PUBLIC_KEY_SIZE];
                bytes[56] = 0x80;
                bytes
            },
            {
                let mut bytes = [0u8; PUBLIC_KEY_SIZE];
                bytes[0] = 1;
                bytes
            },
            {
                let mut bytes = [0u8; PUBLIC_KEY_SIZE];
                let p_minus_one = super::super::curve448::P.sub_raw(&U448::ONE).0;
                bytes[..56].copy_from_slice(&p_minus_one.to_le_bytes_fixed::<56>());
                bytes
            },
        ];

        for encoding in small_order {
            let point = EdwardsPoint::from_bytes(&encoding).expect("encoding must decode");
            assert!(point.is_small_order(), "encoding {encoding:02x?} must be small order");
            assert_eq!(PublicKey::from_bytes(&encoding), Err(EllipticCurveError::InvalidKey));
        }
    }

    #[test]
    fn public_key_validation_rejects_bad_encodings() {
        let p_bytes = super::super::curve448::P.to_le_bytes_fixed::<56>();
        let mut non_canonical = [0u8; PUBLIC_KEY_SIZE];
        non_canonical[..56].copy_from_slice(&p_bytes);
        assert!(PublicKey::from_bytes(&non_canonical).is_err());

        let mut unused_bits = BASEPOINT_COMPRESSED;
        unused_bits[56] = 1;
        assert!(PublicKey::from_bytes(&unused_bits).is_err());

        let mut identity_with_sign = [0u8; PUBLIC_KEY_SIZE];
        identity_with_sign[0] = 1;
        identity_with_sign[56] = 0x80;
        assert!(PublicKey::from_bytes(&identity_with_sign).is_err());
    }

    #[test]
    fn edge_seed_sign_and_verify() {
        for seed in [
            [0x00u8; SECRET_KEY_SIZE],
            [0xffu8; SECRET_KEY_SIZE],
            [0x01u8; SECRET_KEY_SIZE],
        ] {
            let key = SecretKey::from_bytes(&seed);
            let public_key = key.public_key();
            for message in [&b""[..], &b"x"[..], &b"edge seed"[..]] {
                let signature = key.sign(message);
                public_key.verify(message, &signature).unwrap();
                let signature = key.sign_ph(message, b"ctx").unwrap();
                public_key.verify_ph(message, &signature, b"ctx").unwrap();
            }
        }
    }

    #[test]
    fn sign_verify_roundtrip() {
        let seed = [0x5au8; SECRET_KEY_SIZE];
        let key = SecretKey::from_bytes(&seed);
        let public_key = key.public_key();

        for length in [0usize, 1, 32, 255, 1024] {
            let message: Vec<u8> = (0..length).map(|i| (i & 0xff) as u8).collect();
            let signature = key.sign(&message);
            public_key.verify(&message, &signature).unwrap();
            let mut tampered = message.clone();
            tampered.push(1);
            assert!(public_key.verify(&tampered, &signature).is_err());
        }
    }

    #[test]
    fn contexts_and_prehash_are_separated() {
        let key = SecretKey::from_bytes(&[0x42u8; SECRET_KEY_SIZE]);
        let public_key = key.public_key();
        let message = b"context test";

        let plain = key.sign(message);
        let with_context = key.sign_with_context(message, b"foo").unwrap();
        assert!(public_key.verify(message, &plain).is_ok());
        assert!(public_key.verify_with_context(message, &with_context, b"foo").is_ok());
        assert!(public_key.verify(message, &with_context).is_err());
        assert!(public_key.verify_with_context(message, &plain, b"foo").is_err());

        let ph = key.sign_ph(message, b"foo").unwrap();
        assert!(public_key.verify_ph(message, &ph, b"foo").is_ok());
        assert!(public_key.verify_with_context(message, &ph, b"foo").is_err());
        assert!(public_key.verify_ph(message, &plain, b"foo").is_err());

        let long_context = [0u8; CONTEXT_MAX_SIZE + 1];
        assert_eq!(
            key.sign_with_context(message, &long_context),
            Err(EllipticCurveError::InvalidContext)
        );
        assert_eq!(
            public_key.verify_with_context(message, &plain, &long_context),
            Err(EllipticCurveError::InvalidContext)
        );
    }

    #[test]
    fn rejects_signature_malleability() {
        let key = SecretKey::from_bytes(&[0x33u8; SECRET_KEY_SIZE]);
        let public_key = key.public_key();
        let message = b"malleability";
        let signature = key.sign(message);

        let mut l_bytes = [0u8; 57];
        l_bytes[..56].copy_from_slice(&MODULUS_L.to_le_bytes_fixed::<56>());
        for multiplier in [1u32, 2, 4, 8] {
            let mut malleable = signature;
            let mut carry = 0u32;
            let mut i = 0usize;
            while i < 57 {
                let sum = malleable[PUBLIC_KEY_SIZE + i] as u32 + (l_bytes[i] as u32) * multiplier + carry;
                malleable[PUBLIC_KEY_SIZE + i] = sum as u8;
                carry = sum >> 8;
                i += 1;
            }
            assert_eq!(carry, 0);
            assert!(
                public_key.verify(message, &malleable).is_err(),
                "S + {multiplier}L must be rejected"
            );
        }

        let mut top_byte = signature;
        top_byte[113] = 1;
        assert!(public_key.verify(message, &top_byte).is_err());

        let mut bad_r = signature;
        bad_r[0] ^= 1;
        assert!(public_key.verify(message, &bad_r).is_err());
    }

    #[test]
    fn rejects_all_zero_forgery() {
        let all_zero = [0u8; PUBLIC_KEY_SIZE];
        assert_eq!(PublicKey::from_bytes(&all_zero), Err(EllipticCurveError::InvalidKey));
    }

    #[test]
    fn ed448_to_x448_conversion_matches_secret_scalar() {
        let seed = hex::decode_array::<SECRET_KEY_SIZE>(
            b"6c82a562cb808d10d632be89c8513ebf6c929f34ddfa8c9f63c9960ef6e348a3528c8a3fcc2f044e39a3fc5b94492f8f032e7549a20098f95b",
        )
        .unwrap();
        let key = SecretKey::from_bytes(&seed);
        let public_key = key.public_key();
        let x_key = x448::SecretKey::from(&key);
        let x_public_from_ed = x448::PublicKey::try_from(&public_key).unwrap();
        assert_eq!(x_key.public_key().to_bytes(), x_public_from_ed.to_bytes());

        let other = SecretKey::from_bytes(&[0x77u8; SECRET_KEY_SIZE]);
        let other_x = x448::SecretKey::from(&other);
        assert_eq!(
            x_key.ecdh(&other_x.public_key()).unwrap(),
            other_x.ecdh(&x_key.public_key()).unwrap()
        );
    }

    #[test]
    fn ed448_to_x448_known_vectors() {
        let vectors = [
            (
                "010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101010101",
                "e0758a33267939a394fb5ccb202ee851cebc2e89c91ac1289e2bfcddfd9ff9fc5694b0f569d7f7e9da16e1cde9301b29f48128b3cbd1168580",
                "5ef0da613e9f1179d26b04e31ced008b72c7487f650c522cbe9ab91c82e351ab55b21ebaf03b0fc1c6b00b75b878978653bdec064f63952f",
            ),
            (
                "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                "b9a5f530a156f166413bf82aeb0137c42376011583fe53f12ed1530300248e808369d2d0672fd7a25cfb5c0fe1220b508248bb226e7e26dc80",
                "5fe7e269fa99543ec26179fd79ee8197e71a7067cbe0a5e762964bbede17a0eda86a00c0055913a4bfff972edb018a31e4e1934dbccc9406",
            ),
            (
                "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f303132333435363738",
                "18d0a70e42a742dfb561279893385061d7b4dad8f6feed4791eaab66b2f4a4f02fc09462a8bfb1842d0bac60e8a1b3e55ba2407f33226f3800",
                "13e08eff958d70aa3ad2410b5a6788e301a172f68942dbe48da66de2b00c8f1b42755ff13fd510a634d95b283795788ed8406e770f3c4170",
            ),
        ];

        for (seed, expected_public, expected_x448) in vectors {
            let seed = hex::decode_array::<SECRET_KEY_SIZE>(seed.as_bytes()).unwrap();
            let expected_public = hex::decode_array::<PUBLIC_KEY_SIZE>(expected_public.as_bytes()).unwrap();
            let expected_x448 = hex::decode_array::<56>(expected_x448.as_bytes()).unwrap();

            let key = SecretKey::from_bytes(&seed);
            assert_eq!(key.public_key().to_bytes(), expected_public);

            let x_key = x448::SecretKey::from(&key);
            assert_eq!(x_key.public_key().to_bytes(), expected_x448);
            let x_public = x448::PublicKey::try_from(&key.public_key()).unwrap();
            assert_eq!(x_public.to_bytes(), expected_x448);
        }
    }

    #[test]
    fn wycheproof_ed448_vectors() {
        #[derive(json::Decode)]
        struct TestJson {
            #[json(rename = "testGroups")]
            test_groups: Vec<TestGroup>,
        }

        #[derive(json::Decode)]
        struct TestGroup {
            #[json(rename = "publicKey")]
            public_key: PublicKeyJson,
            tests: Vec<TestCase>,
        }

        #[derive(json::Decode)]
        struct PublicKeyJson {
            pk: String,
        }

        #[derive(json::Decode)]
        struct TestCase {
            #[json(rename = "tcId")]
            tc_id: u32,
            msg: String,
            sig: String,
            result: String,
        }

        let data = include_str!("../../testdata/wycheproof/testvectors_v1/ed448_test.json");
        let parsed: TestJson = json::from_str(data).unwrap();

        let mut valid_tested = 0u32;
        let mut invalid_tested = 0u32;
        let mut skipped = 0u32;

        for group in &parsed.test_groups {
            let public_key_bytes = hex::decode_array::<PUBLIC_KEY_SIZE>(group.public_key.pk.as_bytes()).unwrap();
            let public_key = PublicKey::from_bytes(&public_key_bytes);

            for test in &group.tests {
                let message = hex::decode(&test.msg).unwrap();
                if test.sig.len() != SIGNATURE_SIZE * 2 {
                    assert_eq!(test.result, "invalid", "tcId={} truncated/long signature", test.tc_id);
                    skipped += 1;
                    continue;
                }
                let signature = hex::decode_array::<SIGNATURE_SIZE>(test.sig.as_bytes()).unwrap();

                match test.result.as_str() {
                    "valid" => {
                        let public_key = public_key.as_ref().unwrap_or_else(|error| {
                            panic!("wycheproof ed448 tcId={}: valid key rejected: {error:?}", test.tc_id)
                        });
                        public_key.verify(&message, &signature).unwrap_or_else(|error| {
                            panic!("wycheproof ed448 tcId={}: valid signature rejected: {error:?}", test.tc_id)
                        });
                        valid_tested += 1;
                    }
                    "invalid" => {
                        if let Ok(public_key) = &public_key {
                            assert!(
                                public_key.verify(&message, &signature).is_err(),
                                "wycheproof ed448 tcId={}: invalid signature accepted",
                                test.tc_id
                            );
                        }
                        invalid_tested += 1;
                    }
                    other => panic!("wycheproof ed448 tcId={}: unexpected result {other}", test.tc_id),
                }
            }
        }

        assert!(valid_tested > 0);
        assert!(invalid_tested > 0);
        assert!(skipped > 0);
    }

    // --- RFC 8032 vectors ---

    fn check_vector(seed_hex: &str, public_hex: &str, context_hex: &str, message_hex: &str, signature_hex: &str) {
        let seed = hex::decode_array::<SECRET_KEY_SIZE>(seed_hex.as_bytes()).unwrap();
        let expected_public = hex::decode_array::<PUBLIC_KEY_SIZE>(public_hex.as_bytes()).unwrap();
        let context = hex::decode(context_hex).unwrap();
        let message = hex::decode(message_hex).unwrap();
        let expected_signature = hex::decode_array::<SIGNATURE_SIZE>(signature_hex.as_bytes()).unwrap();

        let key = SecretKey::from_bytes(&seed);
        let public_key = key.public_key();
        assert_eq!(public_key.to_bytes(), expected_public);
        let signature = key.sign_with_context(&message, &context).unwrap();
        assert_eq!(signature, expected_signature);
        public_key
            .verify_with_context(&message, &expected_signature, &context)
            .unwrap();
    }

    #[test]
    fn rfc8032_ed448_vectors() {
        check_vector(
            "6c82a562cb808d10d632be89c8513ebf6c929f34ddfa8c9f63c9960ef6e348a3528c8a3fcc2f044e39a3fc5b94492f8f032e7549a20098f95b",
            "5fd7449b59b461fd2ce787ec616ad46a1da1342485a70e1f8a0ea75d80e96778edf124769b46c7061bd6783df1e50f6cd1fa1abeafe8256180",
            "",
            "",
            "533a37f6bbe457251f023c0d88f976ae2dfb504a843e34d2074fd823d41a591f2b233f034f628281f2fd7a22ddd47d7828c59bd0a21bfd3980ff0d2028d4b18a9df63e006c5d1c2d345b925d8dc00b4104852db99ac5c7cdda8530a113a0f4dbb61149f05a7363268c71d95808ff2e652600",
        );
        check_vector(
            "c4eab05d357007c632f3dbb48489924d552b08fe0c353a0d4a1f00acda2c463afbea67c5e8d2877c5e3bc397a659949ef8021e954e0a12274e",
            "43ba28f430cdff456ae531545f7ecd0ac834a55d9358c0372bfa0c6c6798c0866aea01eb00742802b8438ea4cb82169c235160627b4c3a9480",
            "",
            "03",
            "26b8f91727bd62897af15e41eb43c377efb9c610d48f2335cb0bd0087810f4352541b143c4b981b7e18f62de8ccdf633fc1bf037ab7cd779805e0dbcc0aae1cbcee1afb2e027df36bc04dcecbf154336c19f0af7e0a6472905e799f1953d2a0ff3348ab21aa4adafd1d234441cf807c03a00",
        );
        check_vector(
            "c4eab05d357007c632f3dbb48489924d552b08fe0c353a0d4a1f00acda2c463afbea67c5e8d2877c5e3bc397a659949ef8021e954e0a12274e",
            "43ba28f430cdff456ae531545f7ecd0ac834a55d9358c0372bfa0c6c6798c0866aea01eb00742802b8438ea4cb82169c235160627b4c3a9480",
            "666f6f",
            "03",
            "d4f8f6131770dd46f40867d6fd5d5055de43541f8c5e35abbcd001b32a89f7d2151f7647f11d8ca2ae279fb842d607217fce6e042f6815ea000c85741de5c8da1144a6a1aba7f96de42505d7a7298524fda538fccbbb754f578c1cad10d54d0d5428407e85dcbc98a49155c13764e66c3c00",
        );
        check_vector(
            "cd23d24f714274e744343237b93290f511f6425f98e64459ff203e8985083ffdf60500553abc0e05cd02184bdb89c4ccd67e187951267eb328",
            "dcea9e78f35a1bf3499a831b10b86c90aac01cd84b67a0109b55a36e9328b1e365fce161d71ce7131a543ea4cb5f7e9f1d8b00696447001400",
            "",
            "0c3e544074ec63b0265e0c",
            "1f0a8888ce25e8d458a21130879b840a9089d999aaba039eaf3e3afa090a09d389dba82c4ff2ae8ac5cdfb7c55e94d5d961a29fe0109941e00b8dbdeea6d3b051068df7254c0cdc129cbe62db2dc957dbb47b51fd3f213fb8698f064774250a5028961c9bf8ffd973fe5d5c206492b140e00",
        );
        check_vector(
            "258cdd4ada32ed9c9ff54e63756ae582fb8fab2ac721f2c8e676a72768513d939f63dddb55609133f29adf86ec9929dccb52c1c5fd2ff7e21b",
            "3ba16da0c6f2cc1f30187740756f5e798d6bc5fc015d7c63cc9510ee3fd44adc24d8e968b6e46e6f94d19b945361726bd75e149ef09817f580",
            "",
            "64a65f3cdedcdd66811e2915",
            "7eeeab7c4e50fb799b418ee5e3197ff6bf15d43a14c34389b59dd1a7b1b85b4ae90438aca634bea45e3a2695f1270f07fdcdf7c62b8efeaf00b45c2c96ba457eb1a8bf075a3db28e5c24f6b923ed4ad747c3c9e03c7079efb87cb110d3a99861e72003cbae6d6b8b827e4e6c143064ff3c00",
        );
        check_vector(
            "7ef4e84544236752fbb56b8f31a23a10e42814f5f55ca037cdcc11c64c9a3b2949c1bb60700314611732a6c2fea98eebc0266a11a93970100e",
            "b3da079b0aa493a5772029f0467baebee5a8112d9d3a22532361da294f7bb3815c5dc59e176b4d9f381ca0938e13c6c07b174be65dfa578e80",
            "",
            "64a65f3cdedcdd66811e2915e7",
            "6a12066f55331b6c22acd5d5bfc5d71228fbda80ae8dec26bdd306743c5027cb4890810c162c027468675ecf645a83176c0d7323a2ccde2d80efe5a1268e8aca1d6fbc194d3f77c44986eb4ab4177919ad8bec33eb47bbb5fc6e28196fd1caf56b4e7e0ba5519234d047155ac727a1053100",
        );
    }

    #[test]
    fn rfc8032_ed448ph_vectors() {
        let seed = hex::decode_array::<SECRET_KEY_SIZE>(
            b"833fe62409237b9d62ec77587520911e9a759cec1d19755b7da901b96dca3d42ef7822e0d5104127dc05d6dbefde69e3ab2cec7c867c6e2c49",
        )
        .unwrap();
        let expected_public = hex::decode_array::<PUBLIC_KEY_SIZE>(
            b"259b71c19f83ef77a7abd26524cbdb3161b590a48f7d17de3ee0ba9c52beb743c09428a131d6b1b57303d90d8132c276d5ed3d5d01c0f53880",
        )
        .unwrap();
        let key = SecretKey::from_bytes(&seed);
        assert_eq!(key.public_key().to_bytes(), expected_public);

        for (context_hex, expected_signature_hex) in [
            (
                "",
                "822f6901f7480f3d5f562c592994d9693602875614483256505600bbc281ae381f54d6bce2ea911574932f52a4e6cadd78769375ec3ffd1b801a0d9b3f4030cd433964b6457ea39476511214f97469b57dd32dbc560a9a94d00bff07620464a3ad203df7dc7ce360c3cd3696d9d9fab90f00",
            ),
            (
                "666f6f",
                "c32299d46ec8ff02b54540982814dce9a05812f81962b649d528095916a2aa481065b1580423ef927ecf0af5888f90da0f6a9a85ad5dc3f280d91224ba9911a3653d00e484e2ce232521481c8658df304bb7745a73514cdb9bf3e15784ab71284f8d0704a608c54a6b62d97beb511d132100",
            ),
        ] {
            let context = hex::decode(context_hex).unwrap();
            let expected_signature = hex::decode_array::<SIGNATURE_SIZE>(expected_signature_hex.as_bytes()).unwrap();
            let signature = key.sign_ph(b"abc", &context).unwrap();
            assert_eq!(signature, expected_signature);
            key.public_key().verify_ph(b"abc", &signature, &context).unwrap();
        }
    }
}
