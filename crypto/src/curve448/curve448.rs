use big_number::{Uint, adc, mac};

pub type U448 = Uint<448, 7>;

/// The field prime `p = 2^448 - 2^224 - 1`.
pub const P: U448 = U448::from_limbs([
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_fffe_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
]);

const P_MINUS_TWO: U448 = U448::from_limbs([
    0xffff_ffff_ffff_fffd,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_fffe_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
]);

/// `(p - 3) / 4`, the exponent used by [`FieldElement::sqrt_ratio`].
const P_MINUS_THREE_OVER_FOUR: U448 = U448::from_limbs([
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_bfff_ffff,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0x3fff_ffff_ffff_ffff,
]);

/// `(p + 1) / 4`, the exponent for square roots on this `p ≡ 3 (mod 4)` field.
#[cfg(test)]
const P_PLUS_ONE_OVER_FOUR: U448 = U448::from_limbs([
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
    0x0000_0000_0000_0000,
    0xffff_ffff_c000_0000,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_ffff_ffff,
    0x3fff_ffff_ffff_ffff,
]);

/// Element of the field `GF(2^448 - 2^224 - 1)`.
///
/// Values are always fully reduced to the canonical range `[0, p)` after
/// construction and after every arithmetic operation, so [`to_bytes`](Self::to_bytes)
/// always produces the unique 56-byte little-endian encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize))]
pub struct FieldElement(pub U448);

impl FieldElement {
    pub const ZERO: Self = Self(U448::ZERO);
    pub const ONE: Self = Self(U448::ONE);

    #[inline]
    #[allow(dead_code)] // used by tests and available for small field constants
    pub const fn from_u64(value: u64) -> Self {
        Self(U448::from_u64(value))
    }

    /// Decodes a canonical 56-byte little-endian value.
    ///
    /// Returns `None` when the input is greater than or equal to the field
    /// prime. Ed448 point coordinates and public keys use this strict decoder.
    pub fn from_canonical_bytes(bytes: &[u8; 56]) -> Option<Self> {
        let value = U448::from_le_slice(bytes);
        if value.ct_ge(&P) { None } else { Some(Self(value)) }
    }

    /// Decodes a 56-byte little-endian value, reducing it modulo `p`.
    ///
    /// RFC 7748 requires X448 to accept non-canonical u-coordinates, so this
    /// decoder is used for X448 public keys. A 448-bit input is at most
    /// `p + 2^224`, so a single conditional subtraction is sufficient.
    pub fn from_relaxed_bytes(bytes: &[u8; 56]) -> Self {
        let value = U448::from_le_slice(bytes);
        let (reduced, _) = value.sub_raw(&P);
        let needs_reduction = value.ct_ge(&P);
        Self(U448::ct_select(&reduced, &value, needs_reduction))
    }

    /// Encodes this element as 56 little-endian bytes.
    #[inline]
    pub fn to_bytes(self) -> [u8; 56] {
        self.0.to_le_bytes_fixed::<56>()
    }

    #[inline]
    pub fn is_zero(&self) -> bool {
        self.0.is_zero()
    }

    #[inline]
    pub fn is_odd(&self) -> bool {
        self.0.is_odd()
    }

    #[inline]
    pub fn add(self, rhs: Self) -> Self {
        Self(self.0.add_mod(&rhs.0, &P))
    }

    #[inline]
    pub fn sub(self, rhs: Self) -> Self {
        Self(self.0.sub_mod(&rhs.0, &P))
    }

    #[inline]
    pub fn negate(self) -> Self {
        Self(U448::ZERO.sub_mod(&self.0, &P))
    }

    /// Constant-time multiplication in `GF(p)`, followed by full reduction.
    #[inline]
    pub fn mul(self, rhs: Self) -> Self {
        let mut product = mul_7x7(&self.0.limbs, &rhs.0.limbs);
        let result = Self(reduce_goldilocks(&product));
        zeroize_limbs(&mut product);
        result
    }

    /// Multiplies by a small public `u64` constant, followed by full
    /// reduction. This is cheaper than a general field multiplication when
    /// the constant fits in one limb.
    #[inline]
    pub fn mul_u64(self, rhs: u64) -> Self {
        let mut product = [0u64; 14];
        let mut carry = 0u64;
        let mut i = 0usize;
        while i < 7 {
            let (value, next_carry) = mac(product[i], self.0.limbs[i], rhs, carry);
            product[i] = value;
            carry = next_carry;
            i += 1;
        }
        product[7] = carry;
        let result = Self(reduce_goldilocks(&product));
        zeroize_limbs(&mut product);
        result
    }

    /// Constant-time squaring in `GF(p)`, followed by full reduction.
    #[inline]
    pub fn square(self) -> Self {
        let mut product = square_7x7(&self.0.limbs);
        let result = Self(reduce_goldilocks(&product));
        zeroize_limbs(&mut product);
        result
    }

    /// Constant-time modular inversion via Fermat's little theorem.
    ///
    /// Returns `None` for zero. The zero check branches, so this is only
    /// constant time for non-zero inputs.
    pub fn invert(self) -> Option<Self> {
        if self.is_zero() {
            None
        } else {
            Some(self.pow_vartime(&P_MINUS_TWO))
        }
    }

    /// Constant-time modular exponentiation.
    ///
    /// Use this when the exponent must remain secret. For the public
    /// exponents used by inversion and square roots, [`Self::pow_vartime`]
    /// is faster.
    #[allow(dead_code)] // retained for callers that need a secret exponent
    pub fn pow(self, exponent: &U448) -> Self {
        let mut result = Self::ONE;
        let mut bit = 448u32;
        while bit > 0 {
            bit -= 1;
            result = result.square();
            let product = result.mul(self);
            result = Self::select(&product, &result, exponent.bit(bit as usize));
        }
        result
    }

    /// Square-and-multiply exponentiation whose control flow depends only on
    /// the public `exponent`.
    ///
    /// This is safe for secret bases because every multiplication and
    /// squaring is constant time; only the public exponent bits choose
    /// whether a multiply happens.
    pub fn pow_vartime(self, exponent: &U448) -> Self {
        let mut result = Self::ONE;
        let mut bit = 448u32;
        while bit > 0 {
            bit -= 1;
            result = result.square();
            if exponent.bit(bit as usize) {
                result = result.mul(self);
            }
        }
        result
    }

    /// Computes a square root of `u / v` when one exists.
    ///
    /// Uses the identity
    /// `sqrt(u/v) = u*v * (u*v^3)^((p-3)/4)` for `p ≡ 3 (mod 4)`, then verifies
    /// `v*x^2 == u`. Returns `None` when the ratio is not a quadratic residue
    /// or when `v` is zero. `u = 0` with non-zero `v` yields `Some(0)`.
    pub fn sqrt_ratio(u: &Self, v: &Self) -> Option<Self> {
        if v.is_zero() {
            return None;
        }
        let uv = u.mul(*v);
        let uv3 = uv.mul(v.square());
        let mut root = uv3.pow_vartime(&P_MINUS_THREE_OVER_FOUR);
        root = root.mul(uv);
        if v.mul(root.square()).ct_eq(u) {
            Some(root)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn sqrt(self) -> Option<Self> {
        let mut root = self.pow_vartime(&P_PLUS_ONE_OVER_FOUR);
        if root.square().ct_eq(&self) {
            Some(root)
        } else {
            root = root.negate();
            if root.square().ct_eq(&self) { Some(root) } else { None }
        }
    }

    #[inline]
    pub fn ct_eq(&self, rhs: &Self) -> bool {
        self.0.ct_eq(&rhs.0)
    }

    /// Constant-time select: returns `a` when `choice` is true, `b` otherwise.
    #[inline]
    pub fn select(a: &Self, b: &Self, choice: bool) -> Self {
        Self(U448::ct_select(&a.0, &b.0, choice))
    }
}

// ---------------------------------------------------------------------------
// Field arithmetic helpers
// ---------------------------------------------------------------------------

#[inline]
fn zeroize_limbs(limbs: &mut [u64]) {
    #[cfg(feature = "zeroize")]
    zeroize::Zeroize::zeroize(limbs);
    #[cfg(not(feature = "zeroize"))]
    let _ = limbs;
}

/// 7×7 -> 14-limb schoolbook product.
#[inline]
fn mul_7x7(a: &[u64; 7], b: &[u64; 7]) -> [u64; 14] {
    let mut product = [0u64; 14];
    let mut i = 0usize;
    while i < 7 {
        let mut carry = 0u64;
        let mut j = 0usize;
        while j < 7 {
            let (value, next_carry) = mac(product[i + j], a[i], b[j], carry);
            product[i + j] = value;
            carry = next_carry;
            j += 1;
        }
        product[i + 7] = carry;
        i += 1;
    }
    product
}

/// 7-limb squaring using symmetry: the strict upper triangle is accumulated
/// once and doubled, then the diagonal squares are added.
#[inline]
fn square_7x7(a: &[u64; 7]) -> [u64; 14] {
    let mut product = [0u64; 14];

    // Strict upper triangle: sum_{i<j} a[i] * a[j] * 2^(64*(i+j)).
    let mut i = 0usize;
    while i < 7 {
        let mut carry = 0u64;
        let mut j = i + 1;
        while j < 7 {
            let (value, next_carry) = mac(product[i + j], a[i], a[j], carry);
            product[i + j] = value;
            carry = next_carry;
            j += 1;
        }
        let mut index = i + 7;
        while carry != 0 && index < 14 {
            let (value, next_carry) = adc(product[index], 0, carry);
            product[index] = value;
            carry = next_carry;
            index += 1;
        }
        i += 1;
    }

    // Double the off-diagonal contribution.
    let mut carry = 0u64;
    let mut index = 0usize;
    while index < 14 {
        let value = ((product[index] as u128) << 1) | carry as u128;
        product[index] = value as u64;
        carry = (value >> 64) as u64;
        index += 1;
    }

    // Add the diagonal squares a[i]^2.
    i = 0;
    while i < 7 {
        let mut carry = 0u64;
        let (value, next_carry) = mac(product[2 * i], a[i], a[i], carry);
        product[2 * i] = value;
        carry = next_carry;

        let mut index = 2 * i + 1;
        while carry != 0 && index < 14 {
            let (value, next_carry) = adc(product[index], 0, carry);
            product[index] = value;
            carry = next_carry;
            index += 1;
        }
        i += 1;
    }

    product
}

/// Adds `value << (64 * limb_offset + bit_shift)` to `acc`, propagating all
/// carries through the fixed-size accumulator.
#[inline]
fn add_shifted(acc: &mut [u64], value: &[u64], limb_offset: usize, bit_shift: u32) {
    let mut carry = 0u128;
    let mut i = 0usize;
    while i < value.len() {
        let shifted = ((value[i] as u128) << bit_shift) + carry;
        let low = shifted as u64;
        carry = shifted >> 64;

        let index = limb_offset + i;
        let sum = (acc[index] as u128) + (low as u128);
        acc[index] = sum as u64;
        carry += sum >> 64;
        i += 1;
    }

    let mut index = limb_offset + value.len();
    while index < acc.len() {
        let sum = (acc[index] as u128) + carry;
        acc[index] = sum as u64;
        carry = sum >> 64;
        index += 1;
    }
}

/// Reduces a 14-limb product modulo `p = 2^448 - 2^224 - 1`.
///
/// Uses `2^448 ≡ 2^224 + 1 (mod p)`. The fold is applied repeatedly until the
/// high part is zero, then `p` is conditionally subtracted twice to produce a
/// canonical value.
#[inline]
fn reduce_goldilocks(product: &[u64; 14]) -> U448 {
    let mut acc = [0u64; 12];
    acc[..7].copy_from_slice(&product[..7]);

    // acc += hi + (hi << 224)
    add_shifted(&mut acc, &product[7..], 0, 0);
    add_shifted(&mut acc, &product[7..], 3, 32);

    // Fold everything above 2^448 back into the low 448 bits.
    let mut high = [0u64; 5];
    high.copy_from_slice(&acc[7..12]);
    acc[7..12].fill(0);
    add_shifted(&mut acc, &high, 0, 0);
    add_shifted(&mut acc, &high, 3, 32);

    // The remaining carry is at most one bit; fold it three times to cover
    // the case where the low part was within 2^224 + 1 of 2^448. After the
    // high fold above the value is below 2^450, so limbs 8..12 are zero and
    // the carry folds only need to touch the low eight limbs.
    debug_assert!(acc[8..].iter().all(|&limb| limb == 0));
    let mut fold = 0;
    while fold < 3 {
        let carry = acc[7];
        acc[7] = 0;
        add_shifted(&mut acc[..8], &[carry], 0, 0);
        add_shifted(&mut acc[..8], &[carry], 3, 32);
        fold += 1;
    }
    debug_assert!(acc[8..].iter().all(|&limb| limb == 0));

    let mut result = U448::from_limbs([acc[0], acc[1], acc[2], acc[3], acc[4], acc[5], acc[6]]);

    let (reduced, borrow) = result.sub_raw(&P);
    result = U448::ct_select(&reduced, &result, borrow == 0);
    let (reduced, borrow) = result.sub_raw(&P);
    U448::ct_select(&reduced, &result, borrow == 0)
}

#[cfg(test)]
mod tests {
    use random::{RngExt, thread_rng};

    use super::*;

    fn canonical_random() -> U448 {
        let mut rng = thread_rng();
        let mut bytes = [0u8; 56];
        let mut i = 0usize;
        while i < 56 {
            bytes[i..i + 8].copy_from_slice(&rng.random::<u64>().to_le_bytes());
            i += 8;
        }
        let value = U448::from_le_slice(&bytes);
        let (reduced, _) = value.sub_raw(&P);
        U448::ct_select(&reduced, &value, value.ct_ge(&P))
    }

    fn fe(value: U448) -> FieldElement {
        FieldElement(value)
    }

    #[test]
    fn prime_encoding() {
        assert_eq!(
            P.to_le_bytes_fixed::<56>(),
            hex::decode_array::<56>(
                b"fffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffffffffffffffffffffffffffffffffffffffffffffffffff"
            )
            .unwrap()
        );
    }

    #[test]
    fn canonical_and_relaxed_decoding() {
        let p_bytes = P.to_le_bytes_fixed::<56>();
        assert!(FieldElement::from_canonical_bytes(&p_bytes).is_none());
        assert_eq!(FieldElement::from_relaxed_bytes(&p_bytes), FieldElement::ZERO);

        let mut p_plus_one = p_bytes;
        let mut carry = 1u16;
        for byte in &mut p_plus_one {
            let sum = *byte as u16 + carry;
            *byte = sum as u8;
            carry = sum >> 8;
        }
        assert_eq!(FieldElement::from_relaxed_bytes(&p_plus_one), FieldElement::ONE);
        let two_224 = FieldElement(U448::from_limbs([0, 0, 0, 1 << 32, 0, 0, 0]));
        assert_eq!(
            FieldElement::from_relaxed_bytes(&[0xff; 56]),
            two_224,
            "2^448 - 1 reduces to 2^224"
        );
    }

    #[test]
    fn addition_subtraction_negation_edges() {
        let p_minus_one = fe(P.sub_raw(&U448::ONE).0);
        assert_eq!(FieldElement::ZERO.negate(), FieldElement::ZERO);
        assert_eq!(p_minus_one.negate(), FieldElement::ONE);
        assert_eq!(FieldElement::ONE.negate().add(FieldElement::ONE), FieldElement::ZERO);
        assert_eq!(p_minus_one.add(FieldElement::ONE), FieldElement::ZERO);
        assert_eq!(FieldElement::ZERO.sub(FieldElement::ONE), p_minus_one);
    }

    #[test]
    fn multiplication_matches_reference() {
        for _ in 0..200 {
            let a = canonical_random();
            let b = canonical_random();
            let expected = a.mul_mod(&b, &P);
            assert_eq!(FieldElement(a).mul(FieldElement(b)).0, expected);
            assert_eq!(FieldElement(a).square().0, a.mul_mod(&a, &P));
        }
    }

    #[test]
    fn small_constant_multiplication_matches() {
        for _ in 0..200 {
            let a = FieldElement(canonical_random());
            for constant in [0u64, 1, 39081, u32::MAX as u64, u64::MAX] {
                assert_eq!(
                    a.mul_u64(constant).0,
                    a.mul(FieldElement::from_u64(constant)).0,
                    "constant {constant}"
                );
            }
        }
    }

    #[test]
    fn square_matches_multiplication() {
        for _ in 0..2_000 {
            let a = FieldElement(canonical_random());
            assert_eq!(a.square(), a.mul(a));
        }
    }

    #[test]
    fn multiplication_edge_values() {
        let values: [U448; 8] = [
            U448::ZERO,
            U448::ONE,
            U448::from_u64(2),
            P.sub_raw(&U448::ONE).0,
            P.sub_raw(&U448::from_u64(2)).0,
            U448::from_u64(1 << 32).mul_word(1 << 32).0, // 2^64
            U448::from_limbs([0, 0, 0, 0xffff_ffff_0000_0000, 0, 0, 0]),
            U448::from_limbs([0xffff_ffff_ffff_ffff; 7]).sub_raw(&P).0,
        ];
        for a in values {
            for b in values {
                let expected = a.mul_mod(&b, &P);
                assert_eq!(FieldElement(a).mul(FieldElement(b)).0, expected, "a={a:x} b={b:x}");
            }
            assert_eq!(FieldElement(a).square().0, a.mul_mod(&a, &P), "square a={a:x}");
        }
    }

    #[test]
    fn pow_vartime_matches_constant_time_pow() {
        for _ in 0..8 {
            let base = FieldElement(canonical_random());
            let exponent = canonical_random();
            assert_eq!(base.pow(&exponent).0, base.pow_vartime(&exponent).0);
        }
    }

    #[test]
    fn inversion_roundtrip() {
        assert_eq!(FieldElement::ZERO.invert(), None);
        for _ in 0..100 {
            let a = FieldElement(canonical_random());
            if a.is_zero() {
                continue;
            }
            let inverse = a.invert().unwrap();
            assert_eq!(a.mul(inverse), FieldElement::ONE);
        }
    }

    #[test]
    fn square_roots() {
        for _ in 0..100 {
            let a = FieldElement(canonical_random());
            let square = a.square();
            let root = square.sqrt().expect("a square must have a square root");
            assert!(root.ct_eq(&a) || root.ct_eq(&a.negate()));
        }

        let minus_one = FieldElement::ONE.negate();
        assert!(minus_one.sqrt().is_none(), "-1 must be a non-residue for p = 3 mod 4");
    }

    #[test]
    fn sqrt_ratio_cases() {
        // 0 / 1 has a square root: 0.
        assert_eq!(
            FieldElement::sqrt_ratio(&FieldElement::ZERO, &FieldElement::ONE),
            Some(FieldElement::ZERO)
        );
        // Division by zero has no square root, including 0/0.
        assert_eq!(FieldElement::sqrt_ratio(&FieldElement::ZERO, &FieldElement::ZERO), None);
        assert_eq!(FieldElement::sqrt_ratio(&FieldElement::ONE, &FieldElement::ZERO), None);

        for _ in 0..100 {
            let u = FieldElement(canonical_random());
            let v = FieldElement(canonical_random());
            if v.is_zero() {
                continue;
            }
            let ratio = u.mul(v.invert().unwrap());
            match FieldElement::sqrt_ratio(&u, &v) {
                Some(root) => assert_eq!(v.mul(root.square()), u),
                None => assert!(ratio.sqrt().is_none(), "sqrt_ratio rejected a quadratic residue"),
            }
        }
    }
}
