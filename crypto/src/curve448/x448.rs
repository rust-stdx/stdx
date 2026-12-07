use constant_time_eq::{constant_time_eq, constant_time_eq_n};

use super::{curve448::FieldElement, ed448};
use crate::{EllipticCurveError, sha3::Shake256};

pub const KEY_SIZE: usize = 56;
pub const SHARED_SECRET_SIZE: usize = 56;

const A24_U64: u64 = 39081;

#[cfg(test)]
const BASEPOINT_U: [u8; KEY_SIZE] = {
    let mut u = [0u8; KEY_SIZE];
    u[0] = 5;
    u
};

/// Canonical u-coordinates of the low-order points on Curve448.
///
/// The Curve448 cofactor is 4, so the only low-order u-coordinates are `0`,
/// `1`, and `p - 1`. Non-canonical encodings are reduced by
/// [`FieldElement::from_relaxed_bytes`] before the comparison.
const LOW_ORDER_U: [[u8; KEY_SIZE]; 3] = [
    [0u8; KEY_SIZE],
    {
        let mut u = [0u8; KEY_SIZE];
        u[0] = 1;
        u
    },
    [
        0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff,
    ],
];

/// X448 Diffie-Hellman key exchange private key (RFC 7748).
///
/// # Generating a key
///
/// ```ignore
/// use crypto::curve448::x448::SecretKey;
///
/// let alice = SecretKey::generate().unwrap();
/// let bob = SecretKey::generate().unwrap();
/// ```
///
/// # Diffie-Hellman key exchange
///
/// ```ignore
/// use crypto::curve448::x448::SecretKey;
///
/// let alice = SecretKey::generate().unwrap();
/// let bob = SecretKey::generate().unwrap();
/// let alice_shared = alice.ecdh(&bob.public_key()).unwrap();
/// let bob_shared = bob.ecdh(&alice.public_key()).unwrap();
/// assert_eq!(alice_shared, bob_shared);
/// ```
///
/// [`ecdh`](Self::ecdh) returns [`EllipticCurveError::InvalidSharedSecret`]
/// when the computed shared secret is all zeros. This happens for low-order
/// peer public keys (`u = 0`, `u = 1`, or `u = p - 1`), because the clamped
/// scalar is a multiple of the curve cofactor. Such a secret is publicly
/// known and must not be used to derive keys.
///
/// The shared secret produced by [`ecdh`](Self::ecdh) **must not** be used
/// directly as an encryption key. Apply a KDF first.
#[derive(Clone)]
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
pub struct SecretKey {
    bytes: [u8; KEY_SIZE],
    public_key: FieldElement,
}

/// Secret keys compare by their raw 56-byte private key in constant time.
///
/// Two keys that differ only in bits affected by RFC 7748 clamping are not
/// equal, even when they derive the same public key.
impl PartialEq for SecretKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq_n(&self.bytes, &other.bytes)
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
        let bytes: [u8; KEY_SIZE] = crate::random::bytes()?;
        Ok(SecretKey::from_bytes(&bytes))
    }

    /// Creates a secret key from 56 arbitrary bytes.
    ///
    /// The bytes are clamped when used, as required by RFC 7748. The matching
    /// public key is derived eagerly and cached, so construction costs roughly
    /// one scalar multiplication.
    pub fn from_bytes(bytes: &[u8; KEY_SIZE]) -> SecretKey {
        let public_key = ed448::base_mul_to_montgomery(&clamp_scalar(*bytes));
        SecretKey {
            bytes: *bytes,
            public_key,
        }
    }

    /// Returns the raw, unclamped 56-byte private key.
    #[inline]
    pub fn to_bytes(&self) -> [u8; KEY_SIZE] {
        self.bytes
    }

    #[inline]
    pub fn public_key(&self) -> PublicKey {
        PublicKey {
            u: self.public_key,
        }
    }

    /// Performs an X448 Diffie-Hellman key exchange.
    ///
    /// # Errors
    ///
    /// Returns [`EllipticCurveError::InvalidSharedSecret`] when the computed
    /// shared secret is all zeros, which happens for low-order peer public
    /// keys. See the [type-level documentation](SecretKey).
    pub fn ecdh(&self, peer: &PublicKey) -> Result<[u8; SHARED_SECRET_SIZE], EllipticCurveError> {
        let result = x448_inner(&self.bytes, peer.u);
        if result.is_zero() {
            return Err(EllipticCurveError::InvalidSharedSecret);
        }
        Ok(result.to_bytes())
    }
}

impl From<&[u8; KEY_SIZE]> for SecretKey {
    fn from(bytes: &[u8; KEY_SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for SecretKey {
    type Error = EllipticCurveError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self::from_bytes(bytes.try_into().map_err(|_| EllipticCurveError::InvalidKey)?))
    }
}

/// Converts an Ed448 secret key to an X448 secret key.
///
/// Ed448 and X448 use the same clamped private scalar: the first 56 bytes of
/// the pruned `SHAKE256(seed, 114)` expansion. The X448 public key derived from
/// this scalar is therefore the 4-isogeny image of the matching Ed448 public
/// key.
impl From<&ed448::SecretKey> for SecretKey {
    fn from(ed448_key: &ed448::SecretKey) -> Self {
        let mut seed = ed448_key.to_bytes();
        let mut expanded = [0u8; 114];
        Shake256::hash(&seed, &mut expanded);
        let mut bytes = [0u8; KEY_SIZE];
        bytes.copy_from_slice(&expanded[..KEY_SIZE]);

        let key = Self::from_bytes(&bytes);

        wipe(&mut seed);
        wipe(&mut expanded);
        wipe(&mut bytes);

        key
    }
}

/// X448 Diffie-Hellman public key (RFC 7748).
///
/// Non-canonical u-coordinates are accepted and reduced modulo the field
/// prime, as required by RFC 7748.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
    u: FieldElement,
}

impl PublicKey {
    /// Decodes a public key from 56 bytes.
    ///
    /// Non-canonical values are reduced modulo the field prime and points on
    /// the twist are accepted, as required by RFC 7748.
    pub fn from_bytes(bytes: &[u8; KEY_SIZE]) -> Self {
        PublicKey {
            u: FieldElement::from_relaxed_bytes(bytes),
        }
    }

    /// Encodes the u-coordinate in canonical little-endian form.
    #[inline]
    pub fn to_bytes(&self) -> [u8; KEY_SIZE] {
        self.u.to_bytes()
    }

    /// Returns `true` when this public key is a low-order point on Curve448.
    ///
    /// Low-order keys are never produced by honest key generation. Passing one
    /// to [`SecretKey::ecdh`] produces an all-zero, publicly known shared
    /// secret, so it must be rejected or neutralized.
    pub fn is_low_order(&self) -> bool {
        let bytes = self.u.to_bytes();
        let mut found = 0u8;
        for candidate in &LOW_ORDER_U {
            found |= constant_time_eq(&bytes, candidate) as u8;
        }
        found != 0
    }
}

impl From<&[u8; KEY_SIZE]> for PublicKey {
    fn from(bytes: &[u8; KEY_SIZE]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl TryFrom<&[u8]> for PublicKey {
    type Error = EllipticCurveError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self::from_bytes(bytes.try_into().map_err(|_| EllipticCurveError::InvalidKey)?))
    }
}

/// Converts an Ed448 public key to an X448 public key.
///
/// Uses the 4-isogeny map `u = (y/x)^2`. Returns
/// [`EllipticCurveError::InvalidKey`] for the identity and order-2 point,
/// where `x = 0`.
impl TryFrom<&ed448::PublicKey> for PublicKey {
    type Error = EllipticCurveError;

    fn try_from(ed448_key: &ed448::PublicKey) -> Result<Self, Self::Error> {
        let u = ed448_key.to_montgomery_field().ok_or(EllipticCurveError::InvalidKey)?;
        Ok(PublicKey {
            u,
        })
    }
}

#[inline]
fn clamp_scalar(mut scalar: [u8; KEY_SIZE]) -> [u8; KEY_SIZE] {
    scalar[0] &= 252;
    scalar[55] |= 128;
    scalar
}

#[inline]
fn cswap(swap: bool, a: &mut FieldElement, b: &mut FieldElement) {
    let tmp = FieldElement::select(b, a, swap);
    *b = FieldElement::select(a, b, swap);
    *a = tmp;
}

#[inline]
#[cfg(feature = "zeroize")]
fn wipe<T: zeroize::Zeroize>(value: &mut T) {
    value.zeroize();
}

#[inline]
#[cfg(not(feature = "zeroize"))]
fn wipe<T>(_: &mut T) {}

fn x448_inner(scalar: &[u8; KEY_SIZE], u: FieldElement) -> FieldElement {
    let mut clamped = clamp_scalar(*scalar);
    let x_1 = u;
    let mut x_2 = FieldElement::ONE;
    let mut z_2 = FieldElement::ZERO;
    let mut x_3 = u;
    let mut z_3 = FieldElement::ONE;
    let mut swap = false;

    let mut t: isize = 447;
    while t >= 0 {
        let k_t = ((clamped[(t as usize) / 8] >> ((t as usize) % 8)) & 1) != 0;

        swap ^= k_t;
        cswap(swap, &mut x_2, &mut x_3);
        cswap(swap, &mut z_2, &mut z_3);
        swap = k_t;

        let a = x_2.add(z_2);
        let aa = a.square();
        let b = x_2.sub(z_2);
        let bb = b.square();
        let e = aa.sub(bb);
        let c = x_3.add(z_3);
        let d = x_3.sub(z_3);
        let da = d.mul(a);
        let cb = c.mul(b);
        x_3 = da.add(cb).square();
        z_3 = x_1.mul(da.sub(cb).square());
        x_2 = aa.mul(bb);
        z_2 = e.mul(aa.add(e.mul_u64(A24_U64)));

        t -= 1;
    }

    cswap(swap, &mut x_2, &mut x_3);
    cswap(swap, &mut z_2, &mut z_3);

    let result = if z_2.is_zero() {
        FieldElement::ZERO
    } else {
        x_2.mul(z_2.invert().unwrap_or(FieldElement::ZERO))
    };

    wipe(&mut clamped);
    wipe(&mut x_2);
    wipe(&mut z_2);
    wipe(&mut x_3);
    wipe(&mut z_3);

    result
}

#[cfg(test)]
mod tests {
    use super::{super::curve448::P, *};

    #[test]
    fn secret_key_equality_compares_every_private_bit() {
        let key = SecretKey::from_bytes(&[0x5au8; KEY_SIZE]);
        assert!(key == key.clone());
        assert!(SecretKey::from_bytes(&key.to_bytes()) == key);

        for byte in 0..KEY_SIZE {
            for bit in 0..8 {
                let mut other = key.clone();
                other.bytes[byte] ^= 1 << bit;
                assert!(key != other, "difference in byte {byte} bit {bit} not detected");
            }
        }
    }

    #[test]
    fn secret_key_equality_distinguishes_clamped_bits() {
        let zero = SecretKey::from_bytes(&[0u8; KEY_SIZE]);
        let mut clamped_bits = [0u8; KEY_SIZE];
        clamped_bits[0] = 0x03;
        clamped_bits[KEY_SIZE - 1] = 0x80;
        let other = SecretKey::from_bytes(&clamped_bits);

        assert_eq!(zero.public_key(), other.public_key());
        assert!(zero != other);
    }

    #[cfg(feature = "zeroize")]
    #[test]
    fn secret_key_zeroize_clears_bytes() {
        use zeroize::Zeroize;

        let mut key = SecretKey::from_bytes(&[1u8; KEY_SIZE]);
        assert_ne!(key.to_bytes(), [0u8; KEY_SIZE]);
        key.zeroize();
        assert_eq!(key.to_bytes(), [0u8; KEY_SIZE]);
    }

    fn x448(private_key: &[u8; KEY_SIZE], public_key: &[u8; KEY_SIZE]) -> [u8; SHARED_SECRET_SIZE] {
        SecretKey::from_bytes(private_key)
            .ecdh(&PublicKey::from_bytes(public_key))
            .expect("test vector must have a non-zero shared secret")
    }

    fn x448_checked(
        private_key: &[u8; KEY_SIZE],
        public_key: &[u8; KEY_SIZE],
    ) -> Result<[u8; SHARED_SECRET_SIZE], EllipticCurveError> {
        SecretKey::from_bytes(private_key).ecdh(&PublicKey::from_bytes(public_key))
    }

    /// Raw ladder helper for the iterative RFC vectors. Constructing a
    /// `SecretKey` derives a public key that these tests never use, which
    /// would double their runtime.
    fn x448_raw(private_key: &[u8; KEY_SIZE], public_key: &[u8; KEY_SIZE]) -> [u8; SHARED_SECRET_SIZE] {
        x448_inner(private_key, FieldElement::from_relaxed_bytes(public_key)).to_bytes()
    }

    #[test]
    fn raw_ladder_matches_public_ecdh() {
        let private = hex::decode_array::<KEY_SIZE>(
            b"9a8f4925d1519f5775cf46b04b5800d4ee9ee8bae8bc5565d498c28dd9c9baf574a9419744897391006382a6f127ab1d9ac2d8c0a598726b",
        )
        .unwrap();
        let public = hex::decode_array::<KEY_SIZE>(
            b"3eb7a829b0cd20f5bcfc0b599b6feccf6da4627107bdb0d4f345b43027d8b972fc3e34fb4232a13ca706dcb57aec3dae07bdc1c67bf33609",
        )
        .unwrap();
        assert_eq!(x448_raw(&private, &public), x448(&private, &public));
    }

    #[test]
    fn basepoint_and_low_order() {
        let basepoint = PublicKey::from_bytes(&BASEPOINT_U);
        assert_eq!(basepoint.to_bytes(), BASEPOINT_U);
        assert!(!basepoint.is_low_order());

        for u in LOW_ORDER_U {
            assert!(PublicKey::from_bytes(&u).is_low_order());
        }
    }

    #[test]
    fn non_canonical_decoding() {
        let p_bytes = P.to_le_bytes_fixed::<56>();
        assert_eq!(PublicKey::from_bytes(&p_bytes).to_bytes(), [0u8; KEY_SIZE]);

        let mut p_plus_one = p_bytes;
        let mut carry = 1u16;
        for byte in &mut p_plus_one {
            let sum = *byte as u16 + carry;
            *byte = sum as u8;
            carry = sum >> 8;
        }
        let mut one = [0u8; KEY_SIZE];
        one[0] = 1;
        assert_eq!(PublicKey::from_bytes(&p_plus_one).to_bytes(), one);

        let mut expected = [0u8; KEY_SIZE];
        expected[28] = 1;
        let non_canonical = PublicKey::from_bytes(&[0xff; KEY_SIZE]);
        assert_eq!(non_canonical.to_bytes(), expected);
        assert!(!non_canonical.is_low_order());
        assert_eq!(PublicKey::from_bytes(&non_canonical.to_bytes()).to_bytes(), expected);
    }

    #[test]
    fn low_order_shared_secrets_are_rejected() {
        let scalar = [0x42u8; KEY_SIZE];
        for u in LOW_ORDER_U {
            assert_eq!(x448_checked(&scalar, &u), Err(EllipticCurveError::InvalidSharedSecret));
        }

        let p_bytes = P.to_le_bytes_fixed::<56>();
        assert_eq!(x448_checked(&scalar, &p_bytes), Err(EllipticCurveError::InvalidSharedSecret));
    }

    #[test]
    fn rfc7748_scalar_multiplication_vectors() {
        let scalar = hex::decode_array::<KEY_SIZE>(
            b"3d262fddf9ec8e88495266fea19a34d28882acef045104d0d1aae121700a779c984c24f8cdd78fbff44943eba368f54b29259a4f1c600ad3",
        )
        .unwrap();
        let u = hex::decode_array::<KEY_SIZE>(
            b"06fce640fa3487bfda5f6cf2d5263f8aad88334cbd07437f020f08f9814dc031ddbdc38c19c6da2583fa5429db94ada18aa7a7fb4ef8a086",
        )
        .unwrap();
        let expected = hex::decode_array::<KEY_SIZE>(
            b"ce3e4ff95a60dc6697da1db1d85e6afbdf79b50a2412d7546d5f239fe14fbaadeb445fc66a01b0779d98223961111e21766282f73dd96b6f",
        )
        .unwrap();
        assert_eq!(x448(&scalar, &u), expected);

        let scalar = hex::decode_array::<KEY_SIZE>(
            b"203d494428b8399352665ddca42f9de8fef600908e0d461cb021f8c538345dd77c3e4806e25f46d3315c44e0a5b4371282dd2c8d5be3095f",
        )
        .unwrap();
        let u = hex::decode_array::<KEY_SIZE>(
            b"0fbcc2f993cd56d3305b0b7d9e55d4c1a8fb5dbb52f8e9a1e9b6201b165d015894e56c4d3570bee52fe205e28a78b91cdfbde71ce8d157db",
        )
        .unwrap();
        let expected = hex::decode_array::<KEY_SIZE>(
            b"884a02576239ff7a2f2f63b2db6a9ff37047ac13568e1e30fe63c4a7ad1b3ee3a5700df34321d62077e63633c575c1c954514e99da7c179d",
        )
        .unwrap();
        assert_eq!(x448(&scalar, &u), expected);
    }

    #[test]
    fn rfc7748_iterative_1_and_1000() {
        let mut k = hex::decode_array::<KEY_SIZE>(
            b"0500000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        let mut u = k;
        let out = x448_raw(&k, &u);
        assert_eq!(
            out,
            hex::decode_array::<KEY_SIZE>(
                b"3f482c8a9f19b01e6c46ee9711d9dc14fd4bf67af30765c2ae2b846a4d23a8cd0db897086239492caf350b51f833868b9bc2b3bca9cf4113",
            )
            .unwrap()
        );

        k = hex::decode_array::<KEY_SIZE>(
            b"0500000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        u = k;
        for _ in 0..1000 {
            let next = x448_raw(&k, &u);
            u = k;
            k = next;
        }
        assert_eq!(
            k,
            hex::decode_array::<KEY_SIZE>(
                b"aa3b4749d55b9daf1e5b00288826c467274ce3ebbdd5c17b975e09d4af6c67cf10d087202db88286e2b79fceea3ec353ef54faa26e219f38",
            )
            .unwrap()
        );
    }

    #[test]
    #[ignore = "takes about 8 minutes; run with -- --ignored"]
    fn rfc7748_iterative_1000000() {
        let mut k = hex::decode_array::<KEY_SIZE>(
            b"0500000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();
        let mut u = k;
        for _ in 0..1_000_000 {
            let next = x448_raw(&k, &u);
            u = k;
            k = next;
        }
        assert_eq!(
            k,
            hex::decode_array::<KEY_SIZE>(
                b"077f453681caca3693198420bbe515cae0002472519b3e67661a7e89cab94695c8f4bcd66e61b9b9c946da8d524de3d69bd9d9d66b997e37",
            )
            .unwrap()
        );
    }

    #[test]
    fn rfc7748_dh_exchange() {
        let alice_private = hex::decode_array::<KEY_SIZE>(
            b"9a8f4925d1519f5775cf46b04b5800d4ee9ee8bae8bc5565d498c28dd9c9baf574a9419744897391006382a6f127ab1d9ac2d8c0a598726b",
        )
        .unwrap();
        let alice_public = hex::decode_array::<KEY_SIZE>(
            b"9b08f7cc31b7e3e67d22d5aea121074a273bd2b83de09c63faa73d2c22c5d9bbc836647241d953d40c5b12da88120d53177f80e532c41fa0",
        )
        .unwrap();
        let bob_private = hex::decode_array::<KEY_SIZE>(
            b"1c306a7ac2a0e2e0990b294470cba339e6453772b075811d8fad0d1d6927c120bb5ee8972b0d3e21374c9c921b09d1b0366f10b65173992d",
        )
        .unwrap();
        let bob_public = hex::decode_array::<KEY_SIZE>(
            b"3eb7a829b0cd20f5bcfc0b599b6feccf6da4627107bdb0d4f345b43027d8b972fc3e34fb4232a13ca706dcb57aec3dae07bdc1c67bf33609",
        )
        .unwrap();
        let expected = hex::decode_array::<KEY_SIZE>(
            b"07fff4181ac6cc95ec1c16a94a0f74d12da232ce40a77552281d282bb60c0b56fd2464c335543936521c24403085d59a449a5037514a879d",
        )
        .unwrap();

        assert_eq!(SecretKey::from_bytes(&alice_private).public_key().to_bytes(), alice_public);
        assert_eq!(SecretKey::from_bytes(&bob_private).public_key().to_bytes(), bob_public);
        assert_eq!(x448(&alice_private, &bob_public), expected);
        assert_eq!(x448(&bob_private, &alice_public), expected);
    }

    #[test]
    fn edge_private_keys_agree() {
        let zero = SecretKey::from_bytes(&[0x00u8; KEY_SIZE]);
        let ones = SecretKey::from_bytes(&[0xffu8; KEY_SIZE]);
        let zero_public = zero.public_key();
        let ones_public = ones.public_key();

        assert!(!zero_public.is_low_order());
        assert!(!ones_public.is_low_order());
        assert_eq!(zero.ecdh(&ones_public).unwrap(), ones.ecdh(&zero_public).unwrap());
    }

    #[test]
    fn generate_roundtrip() {
        let alice = SecretKey::generate().unwrap();
        let bob = SecretKey::generate().unwrap();
        assert_eq!(alice.ecdh(&bob.public_key()).unwrap(), bob.ecdh(&alice.public_key()).unwrap());
    }

    #[test]
    fn wycheproof_x448_vectors() {
        #[derive(json::Decode)]
        struct TestJson {
            #[json(rename = "testGroups")]
            test_groups: Vec<TestGroup>,
        }

        #[derive(json::Decode)]
        struct TestGroup {
            tests: Vec<TestCase>,
        }

        #[derive(json::Decode)]
        struct TestCase {
            #[json(rename = "tcId")]
            tc_id: u32,
            public: String,
            private: String,
            shared: String,
            result: String,
        }

        let data = include_str!("../../testdata/wycheproof/testvectors_v1/x448_test.json");
        let parsed: TestJson = json::from_str(data).unwrap();

        let mut valid_tested = 0u64;
        let mut acceptable_tested = 0u64;
        let mut invalid_tested = 0u64;
        for group in &parsed.test_groups {
            for test in &group.tests {
                let public = hex::decode(&test.public).unwrap();
                let private = hex::decode(&test.private).unwrap();

                match test.result.as_str() {
                    "valid" => {
                        let public: [u8; KEY_SIZE] = public.try_into().unwrap();
                        let private: [u8; KEY_SIZE] = private.try_into().unwrap();
                        let shared = x448_checked(&private, &public).unwrap_or_else(|error| {
                            panic!("wycheproof x448 tcId={}: valid vector rejected: {error:?}", test.tc_id)
                        });
                        assert_eq!(
                            hex::encode(shared),
                            test.shared,
                            "wycheproof x448 tcId={} shared mismatch",
                            test.tc_id
                        );
                        valid_tested += 1;
                    }
                    "acceptable" => {
                        assert_eq!(public.len(), KEY_SIZE, "wycheproof x448 tcId={}", test.tc_id);
                        assert_eq!(private.len(), KEY_SIZE, "wycheproof x448 tcId={}", test.tc_id);
                        let public: [u8; KEY_SIZE] = public.try_into().unwrap();
                        let private: [u8; KEY_SIZE] = private.try_into().unwrap();
                        let peer = PublicKey::from_bytes(&public);
                        let expected_zero = test.shared == "00".repeat(SHARED_SECRET_SIZE);
                        let shared = x448_checked(&private, &public);

                        if expected_zero {
                            assert!(
                                peer.is_low_order(),
                                "wycheproof x448 tcId={}: low order not detected",
                                test.tc_id
                            );
                            assert_eq!(
                                shared,
                                Err(EllipticCurveError::InvalidSharedSecret),
                                "wycheproof x448 tcId={}: zero shared secret not rejected",
                                test.tc_id
                            );
                        } else {
                            let shared = shared.unwrap_or_else(|error| {
                                panic!("wycheproof x448 tcId={}: acceptable vector rejected: {error:?}", test.tc_id)
                            });
                            assert!(!peer.is_low_order(), "wycheproof x448 tcId={}", test.tc_id);
                            assert_eq!(
                                hex::encode(shared),
                                test.shared,
                                "wycheproof x448 tcId={} acceptable shared mismatch",
                                test.tc_id
                            );
                        }
                        acceptable_tested += 1;
                    }
                    "invalid" => {
                        assert!(
                            PublicKey::try_from(public.as_slice()).is_err(),
                            "wycheproof x448 tcId={}: invalid public key accepted",
                            test.tc_id
                        );
                        invalid_tested += 1;
                    }
                    other => panic!("wycheproof x448 tcId={}: unexpected result {other}", test.tc_id),
                }
            }
        }

        assert!(valid_tested > 0);
        assert!(acceptable_tested > 0);
        assert!(invalid_tested > 0);
    }

    #[test]
    fn openssl_non_canonical_vector() {
        let private = hex::decode_array::<KEY_SIZE>(
            b"9a8f4925d1519f5775cf46b04b5800d4ee9ee8bae8bc5565d498c28dd9c9baf574a9419744897391006382a6f127ab1d9ac2d8c0a598726b",
        )
        .unwrap();
        let shared = x448(&private, &[0xff; KEY_SIZE]);
        assert_eq!(
            hex::encode(shared),
            "66e2e682b1f8e68c809f1bb3e406bd826921d9c1a5bfbfcbab7ae72feecee63660eabd54934f3382061d17607f581a90bdac917a064959fb"
        );
    }
}
