//! Shared ML-DSA (FIPS 204) core, parameterized over the ML-DSA-44, ML-DSA-65
//! and ML-DSA-87 parameter sets.
//!
//! This module is an implementation detail of [`crate::mldsa`]; the public API
//! lives in the per-parameter-set modules (`mldsa44`, `mldsa65`, `mldsa87`).

use constant_time_eq::constant_time_eq;
#[cfg(feature = "zeroize")]
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{
    RandomError, Xof,
    sha3::{
        Shake128, Shake256,
        keccak_batch::{Backend, SpongeX},
    },
};

/// Number of coefficients in a polynomial.
pub(crate) const N: usize = 256;
/// Size in bytes of a seed / private key.
pub(crate) const SEED_SIZE: usize = 32;
/// Maximum length in bytes of a context string.
pub(crate) const CONTEXT_MAX_LEN: usize = 255;

const Q: u32 = 8380417;
const D: u32 = 13;
const ONE: u32 = 4193792;
const MINUS_ONE: u32 = 4186625;
const RR: u32 = 2365951;
const QINV: u32 = 4236238847;
const N_INV: u32 = 16382;

const MAX_LAMBDA_OVER_4: usize = 64;
const MAX_W1_BYTES: usize = 8 * N * 6 / 8;
const MAX_POLYZ_BYTES: usize = 20 * N / 8;
/// Maximum number of ML-DSA.Sign_internal rejection-loop iterations.
///
/// FIPS 204 Table 3 permits implementations to bound the loop at 814
/// iterations (and forbids lower bounds). The loop is expected to terminate
/// after 3.85-5.1 iterations, so reaching this bound has probability below
/// 2^-256 and signals a fault or broken randomness.
const MAX_SIGN_ITERATIONS: usize = 814;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlDsaError {
    ContextTooLong,
    InvalidSignature,
    InvalidPublicKey,
    InvalidSignatureLength,
    /// The signing rejection loop exceeded the FIPS 204 Table 3 limit of 814
    /// iterations. This is statistically impossible in practice and indicates a
    /// fault or a broken random number generator rather than a valid signature.
    RetryLimitExceeded,
    Random(RandomError),
}

impl core::fmt::Display for MlDsaError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            MlDsaError::ContextTooLong => write!(f, "context length exceeds 255 bytes"),
            MlDsaError::InvalidSignature => write!(f, "signature is not valid"),
            MlDsaError::InvalidPublicKey => write!(f, "public key is not valid"),
            MlDsaError::InvalidSignatureLength => write!(f, "signature length is not valid"),
            MlDsaError::RetryLimitExceeded => write!(f, "signing retry limit exceeded"),
            MlDsaError::Random(err) => write!(f, "{err}"),
        }
    }
}

impl core::error::Error for MlDsaError {}

impl From<RandomError> for MlDsaError {
    fn from(err: RandomError) -> Self {
        MlDsaError::Random(err)
    }
}

/// The parameter set constants that differ between ML-DSA-44, ML-DSA-65 and
/// ML-DSA-87.
///
/// The dimensions `k` and `l` are carried by const generics on the functions
/// that need them; everything else is stored here.
#[derive(Clone, Copy)]
pub(crate) struct MlDsaParams {
    /// Bound for the secret coefficients (2 or 4).
    pub(crate) eta: u32,
    /// Number of non-zero coefficients in the challenge polynomial (39/49/60).
    pub(crate) tau: usize,
    /// `tau * eta`.
    pub(crate) beta: u32,
    /// `1 << gamma1_bits`.
    pub(crate) gamma1: u32,
    /// `log2(gamma1)` (17 or 19).
    pub(crate) gamma1_bits: usize,
    /// `(q - 1) / gamma2_den`.
    pub(crate) gamma2: u32,
    /// Denominator of `gamma2` (32 or 88).
    pub(crate) gamma2_den: u32,
    /// Maximum number of hints (80/55/75).
    pub(crate) omega: usize,
    /// `lambda / 4` (32/48/64).
    pub(crate) lambda_over_4: usize,
    /// Encoded size of one `z` polynomial: `(gamma1_bits + 1) * N / 8`.
    pub(crate) polyz_bytes: usize,
    /// Encoded public key size in bytes.
    pub(crate) public_key_size: usize,
    /// Signature size in bytes.
    pub(crate) signature_size: usize,
}

pub(crate) const PARAMS_44: MlDsaParams = MlDsaParams {
    eta: 2,
    tau: 39,
    beta: 78,
    gamma1: 1 << 17,
    gamma1_bits: 17,
    gamma2: (Q - 1) / 88,
    gamma2_den: 88,
    omega: 80,
    lambda_over_4: 32,
    polyz_bytes: 18 * N / 8,
    public_key_size: 1312,
    signature_size: 2420,
};

pub(crate) const PARAMS_65: MlDsaParams = MlDsaParams {
    eta: 4,
    tau: 49,
    beta: 196,
    gamma1: 1 << 19,
    gamma1_bits: 19,
    gamma2: (Q - 1) / 32,
    gamma2_den: 32,
    omega: 55,
    lambda_over_4: 48,
    polyz_bytes: 20 * N / 8,
    public_key_size: 1952,
    signature_size: 3309,
};

pub(crate) const PARAMS_87: MlDsaParams = MlDsaParams {
    eta: 2,
    tau: 60,
    beta: 120,
    gamma1: 1 << 19,
    gamma1_bits: 19,
    gamma2: (Q - 1) / 32,
    gamma2_den: 32,
    omega: 75,
    lambda_over_4: 64,
    polyz_bytes: 20 * N / 8,
    public_key_size: 2592,
    signature_size: 4627,
};

type FieldElement = u32;

/// Best-effort zeroization of an intermediate secret buffer.
///
/// When the `zeroize` feature is enabled the bytes are overwritten with zeros;
/// otherwise this is a no-op. FIPS 204 requires intermediate values to be
/// destroyed when signing fails or when the retry limit is exceeded.
#[inline]
fn wipe(bytes: &mut [u8]) {
    #[cfg(feature = "zeroize")]
    {
        use zeroize::Zeroize;
        bytes.zeroize();
    }
    #[cfg(not(feature = "zeroize"))]
    {
        let _ = bytes;
    }
}

/// Zeroize a list of secret intermediate values when the feature is enabled.
#[cfg(feature = "zeroize")]
macro_rules! wipe_secrets {
    ($($value:expr),* $(,)?) => {{
        $(
            zeroize::Zeroize::zeroize(&mut $value);
        )*
    }};
}

#[cfg(not(feature = "zeroize"))]
macro_rules! wipe_secrets {
    ($($value:expr),* $(,)?) => {{
        $(
            let _ = &mut $value;
        )*
    }};
}

fn field_to_montgomery(a: u32) -> FieldElement {
    debug_assert!(a < Q);
    field_montgomery_mul(a, RR)
}

fn field_from_montgomery(a: FieldElement) -> u32 {
    field_montgomery_reduce(a as u64)
}

fn field_montgomery_reduce(x: u64) -> u32 {
    let t = (x as u32).wrapping_mul(QINV);
    let u = (x + (t as u64) * (Q as u64)) >> 32;
    field_reduce_once(u as u32)
}

fn field_montgomery_mul(a: FieldElement, b: FieldElement) -> FieldElement {
    field_montgomery_reduce(a as u64 * b as u64)
}

fn field_reduce_once(x: u32) -> FieldElement {
    let t = x.wrapping_sub(Q);
    let mask = ((t as i32) >> 31) as u32;
    t.wrapping_add(Q & mask)
}

fn field_add(a: FieldElement, b: FieldElement) -> FieldElement {
    field_reduce_once(a.wrapping_add(b))
}

fn field_sub(a: FieldElement, b: FieldElement) -> FieldElement {
    field_reduce_once(a.wrapping_sub(b).wrapping_add(Q))
}

fn field_sub_to_montgomery(a: u32, b: u32) -> FieldElement {
    let x = a.wrapping_sub(b).wrapping_add(Q);
    field_montgomery_mul(x, RR)
}

fn field_infinity_norm(r: FieldElement) -> u32 {
    let x = field_from_montgomery(r);
    let q_minus_x = Q - x;
    let half_q = Q / 2;
    let mask = ((half_q.wrapping_sub(x)) as i32 >> 31) as u32;
    (mask & q_minus_x) | (!mask & x)
}

fn field_centered_mod(r: FieldElement) -> i32 {
    let x = field_from_montgomery(r);
    let x = x as i32;
    let half_q = (Q / 2) as i32;
    let mask = (half_q - x) >> 31;
    (mask & (x - Q as i32)) | (!mask & x)
}

fn power2round(r: FieldElement) -> (u16, FieldElement) {
    let rr = field_from_montgomery(r);
    let r1 = (rr + (1 << 12) - 1) >> 13;
    let r0 = field_sub_to_montgomery(rr, r1 << 13);
    (r1 as u16, r0)
}

fn highbits32(x: u32) -> u8 {
    let r1 = (x + 127) >> 7;
    let r1 = (r1 * 1025 + (1 << 21)) >> 22;
    (r1 & 0b1111) as u8
}

fn highbits88(x: u32) -> u8 {
    let r1 = (x + 127) >> 7;
    let r1 = (r1 * 11275 + (1 << 23)) >> 24;
    // r1 == 44 must map to 0; do it without a data-dependent branch.
    let d = r1 ^ 44;
    let not_eq = (d | d.wrapping_neg()) >> 31;
    (r1 * not_eq) as u8
}

fn highbits(x: u32, gamma2_den: u32) -> u8 {
    match gamma2_den {
        32 => highbits32(x),
        88 => highbits88(x),
        _ => unreachable!(),
    }
}

fn decompose32(r: FieldElement) -> (u8, i32) {
    let x = field_from_montgomery(r) as i32;
    let r1 = highbits32(x as u32);
    let r0 = x - (r1 as i32) * 2 * (Q as i32 - 1) / 32;
    let half_q = (Q / 2) as i32;
    let mask = (half_q - r0) >> 31;
    let r0 = (mask & (r0 - Q as i32)) | (!mask & r0);
    (r1, r0)
}

fn decompose88(r: FieldElement) -> (u8, i32) {
    let x = field_from_montgomery(r) as i32;
    let r1 = highbits88(x as u32);
    let r0 = x - (r1 as i32) * 2 * (Q as i32 - 1) / 88;
    let half_q = (Q / 2) as i32;
    let mask = (half_q - r0) >> 31;
    let r0 = (mask & (r0 - Q as i32)) | (!mask & r0);
    (r1, r0)
}

fn decompose(r: FieldElement, gamma2_den: u32) -> (u8, i32) {
    match gamma2_den {
        32 => decompose32(r),
        88 => decompose88(r),
        _ => unreachable!(),
    }
}

fn make_hint32(ct0: FieldElement, w: FieldElement, cs2: FieldElement) -> u8 {
    let r_plus_z = field_sub(w, cs2);
    let v1 = highbits32(field_from_montgomery(r_plus_z));
    let r = field_add(r_plus_z, ct0);
    let r1 = highbits32(field_from_montgomery(r));
    (v1 != r1) as u8
}

fn make_hint88(ct0: FieldElement, w: FieldElement, cs2: FieldElement) -> u8 {
    let r_plus_z = field_sub(w, cs2);
    let v1 = highbits88(field_from_montgomery(r_plus_z));
    let r = field_add(r_plus_z, ct0);
    let r1 = highbits88(field_from_montgomery(r));
    (v1 != r1) as u8
}

fn make_hint(ct0: FieldElement, w: FieldElement, cs2: FieldElement, gamma2_den: u32) -> u8 {
    match gamma2_den {
        32 => make_hint32(ct0, w, cs2),
        88 => make_hint88(ct0, w, cs2),
        _ => unreachable!(),
    }
}

fn use_hint32(r: FieldElement, hint: u8) -> u8 {
    let (r1, r0) = decompose32(r);
    if hint == 0 {
        return r1;
    }
    let r0_gt_0 = !(r0.wrapping_sub(1) >> 31) as u8;
    let r1_plus = r1.wrapping_add(1) & 0x0F;
    let r1_minus = r1.wrapping_sub(1) & 0x0F;
    (r0_gt_0 & r1_plus) | ((!r0_gt_0) & r1_minus)
}

fn use_hint88(r: FieldElement, hint: u8) -> u8 {
    const M: u8 = 44;
    let (mut r1, r0) = decompose88(r);
    if hint == 0 {
        return r1;
    }
    if r0 > 0 {
        if r1 == M - 1 {
            r1 = 0;
        } else {
            r1 += 1;
        }
    } else if r1 == 0 {
        r1 = M - 1;
    } else {
        r1 -= 1;
    }
    r1
}

fn use_hint(r: FieldElement, hint: u8, gamma2_den: u32) -> u8 {
    match gamma2_den {
        32 => use_hint32(r, hint),
        88 => use_hint88(r, hint),
        _ => unreachable!(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "zeroize", derive(Zeroize, ZeroizeOnDrop))]
struct Poly {
    coeffs: [FieldElement; N],
}

impl Default for Poly {
    fn default() -> Self {
        Self {
            coeffs: [0u32; N],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "zeroize", derive(Zeroize, ZeroizeOnDrop))]
struct NttPoly {
    coeffs: [FieldElement; N],
}

impl Default for NttPoly {
    fn default() -> Self {
        Self {
            coeffs: [0u32; N],
        }
    }
}

fn poly_add(a: &Poly, b: &Poly) -> Poly {
    let mut r = Poly::default();
    for i in 0..N {
        r.coeffs[i] = field_add(a.coeffs[i], b.coeffs[i]);
    }
    r
}

fn poly_sub(a: &Poly, b: &Poly) -> Poly {
    let mut r = Poly::default();
    for i in 0..N {
        r.coeffs[i] = field_sub(a.coeffs[i], b.coeffs[i]);
    }
    r
}

fn ntt_mul_add(a: &NttPoly, b: &NttPoly, acc: &mut NttPoly) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        neon::ntt_mul_add(a, b, acc);
    }
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    {
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked.
            unsafe { avx2::ntt_mul_add(a, b, acc) }
        } else {
            ntt_mul_add_scalar(a, b, acc)
        }
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", feature = "std"),
    )))]
    {
        ntt_mul_add_scalar(a, b, acc)
    }
}

fn ntt_mul_sub(a: &NttPoly, b: &NttPoly, acc: &mut NttPoly) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        neon::ntt_mul_sub(a, b, acc);
    }
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    {
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked.
            unsafe { avx2::ntt_mul_sub(a, b, acc) }
        } else {
            ntt_mul_sub_scalar(a, b, acc)
        }
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", feature = "std"),
    )))]
    {
        ntt_mul_sub_scalar(a, b, acc)
    }
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
fn ntt_mul_add_scalar(a: &NttPoly, b: &NttPoly, acc: &mut NttPoly) {
    for i in 0..N {
        acc.coeffs[i] = field_add(acc.coeffs[i], field_montgomery_mul(a.coeffs[i], b.coeffs[i]));
    }
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
fn ntt_mul_sub_scalar(a: &NttPoly, b: &NttPoly, acc: &mut NttPoly) {
    for i in 0..N {
        acc.coeffs[i] = field_sub(acc.coeffs[i], field_montgomery_mul(a.coeffs[i], b.coeffs[i]));
    }
}

fn ntt_mul(a: &NttPoly, b: &NttPoly) -> NttPoly {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        neon::ntt_mul(a, b)
    }
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    {
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked.
            unsafe { avx2::ntt_mul(a, b) }
        } else {
            ntt_mul_scalar(a, b)
        }
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", feature = "std"),
    )))]
    {
        ntt_mul_scalar(a, b)
    }
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
fn ntt_mul_scalar(a: &NttPoly, b: &NttPoly) -> NttPoly {
    let mut r = NttPoly::default();
    for i in 0..N {
        r.coeffs[i] = field_montgomery_mul(a.coeffs[i], b.coeffs[i]);
    }
    r
}

const ZETAS: [FieldElement; 256] = [
    4193792, 25847, 5771523, 7861508, 237124, 7602457, 7504169, 466468, 1826347, 2353451, 8021166, 6288512, 3119733,
    5495562, 3111497, 2680103, 2725464, 1024112, 7300517, 3585928, 7830929, 7260833, 2619752, 6271868, 6262231,
    4520680, 6980856, 5102745, 1757237, 8360995, 4010497, 280005, 2706023, 95776, 3077325, 3530437, 6718724, 4788269,
    5842901, 3915439, 4519302, 5336701, 3574422, 5512770, 3539968, 8079950, 2348700, 7841118, 6681150, 6736599,
    3505694, 4558682, 3507263, 6239768, 6779997, 3699596, 811944, 531354, 954230, 3881043, 3900724, 5823537, 2071892,
    5582638, 4450022, 6851714, 4702672, 5339162, 6927966, 3475950, 2176455, 6795196, 7122806, 1939314, 4296819,
    7380215, 5190273, 5223087, 4747489, 126922, 3412210, 7396998, 2147896, 2715295, 5412772, 4686924, 7969390, 5903370,
    7709315, 7151892, 8357436, 7072248, 7998430, 1349076, 1852771, 6949987, 5037034, 264944, 508951, 3097992, 44288,
    7280319, 904516, 3958618, 4656075, 8371839, 1653064, 5130689, 2389356, 8169440, 759969, 7063561, 189548, 4827145,
    3159746, 6529015, 5971092, 8202977, 1315589, 1341330, 1285669, 6795489, 7567685, 6940675, 5361315, 4499357,
    4751448, 3839961, 2091667, 3407706, 2316500, 3817976, 5037939, 2244091, 5933984, 4817955, 266997, 2434439, 7144689,
    3513181, 4860065, 4621053, 7183191, 5187039, 900702, 1859098, 909542, 819034, 495491, 6767243, 8337157, 7857917,
    7725090, 5257975, 2031748, 3207046, 4823422, 7855319, 7611795, 4784579, 342297, 286988, 5942594, 4108315, 3437287,
    5038140, 1735879, 203044, 2842341, 2691481, 5790267, 1265009, 4055324, 1247620, 2486353, 1595974, 4613401, 1250494,
    2635921, 4832145, 5386378, 1869119, 1903435, 7329447, 7047359, 1237275, 5062207, 6950192, 7929317, 1312455,
    3306115, 6417775, 7100756, 1917081, 5834105, 7005614, 1500165, 777191, 2235880, 3406031, 7838005, 5548557, 6709241,
    6533464, 5796124, 4656147, 594136, 4603424, 6366809, 2432395, 2454455, 8215696, 1957272, 3369112, 185531, 7173032,
    5196991, 162844, 1616392, 3014001, 810149, 1652634, 4686184, 6581310, 5341501, 3523897, 3866901, 269760, 2213111,
    7404533, 1717735, 472078, 7953734, 1723600, 6577327, 1910376, 6712985, 7276084, 8119771, 4546524, 5441381, 6144432,
    7959518, 6094090, 183443, 7403526, 1612842, 4834730, 7826001, 3919660, 8332111, 7018208, 3937738, 1400424, 7534263,
    1976782,
];

fn ntt(f: &Poly) -> NttPoly {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        neon::ntt(f)
    }
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    {
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked.
            unsafe { avx2::ntt(f) }
        } else {
            ntt_scalar(f)
        }
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", feature = "std"),
    )))]
    {
        ntt_scalar(f)
    }
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
fn ntt_scalar(f: &Poly) -> NttPoly {
    let mut f = NttPoly {
        coeffs: f.coeffs,
    };
    let mut m: usize = 0;

    let mut len: usize = 128;
    while len >= 8 {
        let mut start: usize = 0;
        while start < N {
            m += 1;
            let zeta = ZETAS[m];
            let mid = start + len;
            for j in (start..mid).step_by(2) {
                let t = field_montgomery_mul(zeta, f.coeffs[j + len]);
                f.coeffs[j + len] = field_sub(f.coeffs[j], t);
                f.coeffs[j] = field_add(f.coeffs[j], t);
                let t = field_montgomery_mul(zeta, f.coeffs[j + len + 1]);
                f.coeffs[j + len + 1] = field_sub(f.coeffs[j + 1], t);
                f.coeffs[j + 1] = field_add(f.coeffs[j + 1], t);
            }
            start += 2 * len;
        }
        len /= 2;
    }

    let mut start: usize = 0;
    while start < N {
        m += 1;
        let zeta = ZETAS[m];
        let t = field_montgomery_mul(zeta, f.coeffs[start + 4]);
        f.coeffs[start + 4] = field_sub(f.coeffs[start], t);
        f.coeffs[start] = field_add(f.coeffs[start], t);
        let t = field_montgomery_mul(zeta, f.coeffs[start + 5]);
        f.coeffs[start + 5] = field_sub(f.coeffs[start + 1], t);
        f.coeffs[start + 1] = field_add(f.coeffs[start + 1], t);
        let t = field_montgomery_mul(zeta, f.coeffs[start + 6]);
        f.coeffs[start + 6] = field_sub(f.coeffs[start + 2], t);
        f.coeffs[start + 2] = field_add(f.coeffs[start + 2], t);
        let t = field_montgomery_mul(zeta, f.coeffs[start + 7]);
        f.coeffs[start + 7] = field_sub(f.coeffs[start + 3], t);
        f.coeffs[start + 3] = field_add(f.coeffs[start + 3], t);
        start += 8;
    }

    start = 0;
    while start < N {
        m += 1;
        let zeta = ZETAS[m];
        let t = field_montgomery_mul(zeta, f.coeffs[start + 2]);
        f.coeffs[start + 2] = field_sub(f.coeffs[start], t);
        f.coeffs[start] = field_add(f.coeffs[start], t);
        let t = field_montgomery_mul(zeta, f.coeffs[start + 3]);
        f.coeffs[start + 3] = field_sub(f.coeffs[start + 1], t);
        f.coeffs[start + 1] = field_add(f.coeffs[start + 1], t);
        start += 4;
    }

    start = 0;
    while start < N {
        m += 1;
        let zeta = ZETAS[m];
        let t = field_montgomery_mul(zeta, f.coeffs[start + 1]);
        f.coeffs[start + 1] = field_sub(f.coeffs[start], t);
        f.coeffs[start] = field_add(f.coeffs[start], t);
        start += 2;
    }

    f
}

fn invntt(f: &NttPoly) -> Poly {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        neon::invntt(f)
    }
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    {
        if is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability was just checked.
            unsafe { avx2::invntt(f) }
        } else {
            invntt_scalar(f)
        }
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_feature = "neon"),
        all(target_arch = "x86_64", feature = "std"),
    )))]
    {
        invntt_scalar(f)
    }
}

#[cfg(any(test, not(all(target_arch = "aarch64", target_feature = "neon"))))]
fn invntt_scalar(f: &NttPoly) -> Poly {
    let mut f = NttPoly {
        coeffs: f.coeffs,
    };
    let mut m: usize = 255;

    let mut start: usize = 0;
    while start < N {
        let zeta = ZETAS[m];
        m -= 1;
        let t = f.coeffs[start];
        f.coeffs[start] = field_add(t, f.coeffs[start + 1]);
        f.coeffs[start + 1] = field_montgomery_mul(zeta, field_sub(f.coeffs[start + 1], t));
        start += 2;
    }

    start = 0;
    while start < N {
        let zeta = ZETAS[m];
        m -= 1;
        let t = f.coeffs[start];
        f.coeffs[start] = field_add(t, f.coeffs[start + 2]);
        f.coeffs[start + 2] = field_montgomery_mul(zeta, field_sub(f.coeffs[start + 2], t));
        let t = f.coeffs[start + 1];
        f.coeffs[start + 1] = field_add(t, f.coeffs[start + 3]);
        f.coeffs[start + 3] = field_montgomery_mul(zeta, field_sub(f.coeffs[start + 3], t));
        start += 4;
    }

    start = 0;
    while start < N {
        let zeta = ZETAS[m];
        m -= 1;
        let t = f.coeffs[start];
        f.coeffs[start] = field_add(t, f.coeffs[start + 4]);
        f.coeffs[start + 4] = field_montgomery_mul(zeta, field_sub(f.coeffs[start + 4], t));
        let t = f.coeffs[start + 1];
        f.coeffs[start + 1] = field_add(t, f.coeffs[start + 5]);
        f.coeffs[start + 5] = field_montgomery_mul(zeta, field_sub(f.coeffs[start + 5], t));
        let t = f.coeffs[start + 2];
        f.coeffs[start + 2] = field_add(t, f.coeffs[start + 6]);
        f.coeffs[start + 6] = field_montgomery_mul(zeta, field_sub(f.coeffs[start + 6], t));
        let t = f.coeffs[start + 3];
        f.coeffs[start + 3] = field_add(t, f.coeffs[start + 7]);
        f.coeffs[start + 7] = field_montgomery_mul(zeta, field_sub(f.coeffs[start + 7], t));
        start += 8;
    }

    let mut len: usize = 8;
    while len < N {
        let mut start: usize = 0;
        while start < N {
            let zeta = ZETAS[m];
            m -= 1;
            let mid = start + len;
            for j in (start..mid).step_by(2) {
                let t = f.coeffs[j];
                f.coeffs[j] = field_add(t, f.coeffs[j + len]);
                let diff = field_sub(f.coeffs[j + len], t);
                f.coeffs[j + len] = field_montgomery_mul(zeta, diff);
                let t = f.coeffs[j + 1];
                f.coeffs[j + 1] = field_add(t, f.coeffs[j + len + 1]);
                let diff = field_sub(f.coeffs[j + len + 1], t);
                f.coeffs[j + len + 1] = field_montgomery_mul(zeta, diff);
            }
            start += 2 * len;
        }
        len *= 2;
    }

    let mut r = Poly::default();
    for i in 0..N {
        r.coeffs[i] = field_montgomery_mul(f.coeffs[i], N_INV);
    }
    r
}

fn sample_ntt(rho: &[u8; 32], s: u8, r: u8) -> NttPoly {
    let mut shake = Shake128::new();
    shake.absorb(rho);
    shake.absorb(&[s, r]);

    let mut a = NttPoly::default();
    let mut j: usize = 0;
    let mut buf = [0u8; 168];
    let mut off: usize = 168;

    loop {
        if off >= 168 {
            shake.squeeze(&mut buf);
            off = 0;
        }
        let v = (buf[off] as u32) | ((buf[off + 1] as u32) << 8) | ((buf[off + 2] as u32) << 16);
        off += 3;
        let v = v & 0x7FFFFF;
        if v < Q {
            a.coeffs[j] = field_to_montgomery(v);
            j += 1;
            if j >= N {
                break;
            }
        }
    }
    a
}

fn coeff_from_half_byte(b: u8, eta: u32) -> Option<FieldElement> {
    match eta {
        2 => {
            if b > 14 {
                None
            } else {
                Some(field_sub_to_montgomery(2, (b % 5) as u32))
            }
        }
        4 => {
            if b > 8 {
                None
            } else {
                Some(field_sub_to_montgomery(4, b as u32))
            }
        }
        _ => unreachable!(),
    }
}

fn sample_bounded_poly(rho: &[u8], r: u8, eta: u32) -> Poly {
    let mut shake = Shake256::new();
    shake.absorb(rho);
    shake.absorb(&[r, 0]);

    let mut a = Poly::default();
    let mut j: usize = 0;
    let mut buf = [0u8; 136];
    let mut off: usize = 136;

    loop {
        if off >= 136 {
            shake.squeeze(&mut buf);
            off = 0;
        }
        let z0 = buf[off] & 0x0F;
        let z1 = buf[off] >> 4;
        off += 1;

        if let Some(c) = coeff_from_half_byte(z0, eta) {
            a.coeffs[j] = c;
            j += 1;
            if j >= N {
                break;
            }
        }
        if let Some(c) = coeff_from_half_byte(z1, eta) {
            a.coeffs[j] = c;
            j += 1;
            if j >= N {
                break;
            }
        }
    }
    a
}

fn sample_in_ball(rho: &[u8], tau: usize) -> Poly {
    let mut shake = Shake256::new();
    shake.absorb(rho);
    let mut s = [0u8; 8];
    shake.squeeze(&mut s);

    let mut c = Poly::default();
    let mut signs: u64 = u64::from_le_bytes(s);

    for i in (N - tau)..N {
        let mut jb = [0u8; 1];
        loop {
            shake.squeeze(&mut jb);
            if jb[0] as usize <= i {
                break;
            }
        }
        let j = jb[0] as usize;
        c.coeffs[i] = c.coeffs[j];
        if (signs & 1) == 0 {
            c.coeffs[j] = ONE;
        } else {
            c.coeffs[j] = MINUS_ONE;
        }
        signs >>= 1;
    }

    c
}

fn expand_mask(nonce: &[u8; 64], kappa: usize, params: &MlDsaParams) -> Poly {
    let mut shake = Shake256::new();
    shake.absorb(nonce);
    shake.absorb(&(kappa as u16).to_le_bytes());

    let mut buf = [0u8; MAX_POLYZ_BYTES];
    shake.squeeze(&mut buf[..params.polyz_bytes]);
    bitunpack(&buf[..params.polyz_bytes], params.gamma1_bits)
}

fn expand_mask_batch<const L: usize>(nonce: &[u8; 64], kappa: usize, params: &MlDsaParams) -> [Poly; L] {
    if Backend::detect() == Backend::Scalar {
        let mut out: [Poly; L] = core::array::from_fn(|_| Poly::default());
        for (index, poly) in out.iter_mut().enumerate() {
            *poly = expand_mask(nonce, kappa + index, params);
        }
        return out;
    }

    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    {
        if std::arch::is_x86_feature_detected!("avx512f") {
            return expand_mask_batched::<L, 8>(nonce, kappa, params);
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            return expand_mask_batched::<L, 4>(nonce, kappa, params);
        }
    }

    #[cfg(all(target_arch = "x86_64", not(feature = "std"), target_feature = "avx512f"))]
    return expand_mask_batched::<L, 8>(nonce, kappa, params);

    #[cfg(all(target_arch = "x86_64", not(feature = "std"), target_feature = "avx2"))]
    return expand_mask_batched::<L, 4>(nonce, kappa, params);

    expand_mask_batched::<L, 2>(nonce, kappa, params)
}

fn expand_mask_batched<const L: usize, const W: usize>(
    nonce: &[u8; 64],
    kappa: usize,
    params: &MlDsaParams,
) -> [Poly; L] {
    let mut out: [Poly; L] = core::array::from_fn(|_| Poly::default());
    let mut stream = 0usize;

    while stream < L {
        let take = core::cmp::min(W, L - stream);
        let mut messages = [[0u8; 66]; W];
        for w in 0..W {
            let index = stream + core::cmp::min(w, take - 1);
            messages[w][..64].copy_from_slice(nonce);
            messages[w][64..66].copy_from_slice(&((kappa + index) as u16).to_le_bytes());
        }

        let refs: [&[u8]; W] = core::array::from_fn(|w| &messages[w][..]);
        let mut sponge = SpongeX::<W, 24>::new(136, 0x1f, Backend::detect());
        sponge.absorb_batch(&refs);

        if params.polyz_bytes == 18 * N / 8 {
            let mut blocks = [[0u8; 18 * N / 8]; W];
            sponge.squeeze_batch::<{ 18 * N / 8 }>(&mut blocks);
            for w in 0..take {
                out[stream + w] = bitunpack(&blocks[w], params.gamma1_bits);
            }
        } else {
            let mut blocks = [[0u8; 20 * N / 8]; W];
            sponge.squeeze_batch::<{ 20 * N / 8 }>(&mut blocks);
            for w in 0..take {
                out[stream + w] = bitunpack(&blocks[w], params.gamma1_bits);
            }
        }

        stream += take;
    }

    out
}

fn highbits_poly(w: &Poly, params: &MlDsaParams) -> [u8; N] {
    let mut r = [0u8; N];
    for i in 0..N {
        r[i] = highbits(field_from_montgomery(w.coeffs[i]), params.gamma2_den);
    }
    r
}

fn make_hint_poly(ct0: &Poly, w: &Poly, cs2: &Poly, params: &MlDsaParams) -> ([u8; N], usize) {
    let mut h = [0u8; N];
    let mut count = 0usize;
    for i in 0..N {
        h[i] = make_hint(ct0.coeffs[i], w.coeffs[i], cs2.coeffs[i], params.gamma2_den);
        count += h[i] as usize;
    }
    (h, count)
}

fn use_hint_poly(r: &Poly, h: &[u8; N], params: &MlDsaParams) -> [u8; N] {
    let mut w = [0u8; N];
    for i in 0..N {
        w[i] = use_hint(r.coeffs[i], h[i], params.gamma2_den);
    }
    w
}

/// Returns `true` if any coefficient of `w` has centered infinity norm `>= bound`.
///
/// All `N` coefficients are always inspected: the result is accumulated with a
/// branchless OR rather than returning at the first failing index, so the number
/// of iterations does not depend on the (potentially secret) coefficient values.
fn coefficients_exceed_bound(w: &Poly, bound: u32) -> bool {
    let mut exceeded = 0u32;
    for &c in w.coeffs.iter() {
        exceeded |= (field_infinity_norm(c) >= bound) as u32;
    }
    exceeded != 0
}

/// Returns `true` if any low-order part `r0` of `w` (per [`decompose`]) satisfies
/// `|r0| >= bound`.
///
/// All `N` coefficients are always inspected: the result is accumulated with a
/// branchless OR rather than returning at the first failing index, so the number
/// of iterations does not depend on the (potentially secret) coefficient values.
fn lowbits_exceed_bound(w: &Poly, bound: u32, gamma2_den: u32) -> bool {
    let mut exceeded = 0u32;
    for &c in w.coeffs.iter() {
        let (_, r0) = decompose(c, gamma2_den);
        let abs_r0 = (r0 ^ (r0 >> 31)).wrapping_sub(r0 >> 31) as u32;
        exceeded |= (abs_r0 >= bound) as u32;
    }
    exceeded != 0
}

fn pk_encode<const K: usize>(rho: &[u8; 32], t1: &[[u16; N]; K], out: &mut [u8]) {
    debug_assert_eq!(out.len(), 32 + K * N * 10 / 8);
    out[..32].copy_from_slice(rho);
    let mut pos = 32;

    for w in t1.iter() {
        for i in (0..N).step_by(4) {
            let c0 = w[i] as u32;
            let c1 = w[i + 1] as u32;
            let c2 = w[i + 2] as u32;
            let c3 = w[i + 3] as u32;
            out[pos] = (c0 & 0xFF) as u8;
            out[pos + 1] = ((c0 >> 8) | (c1 << 2)) as u8;
            out[pos + 2] = ((c1 >> 6) | (c2 << 4)) as u8;
            out[pos + 3] = ((c2 >> 4) | (c3 << 6)) as u8;
            out[pos + 4] = (c3 >> 2) as u8;
            pos += 5;
        }
    }
}

fn pk_decode<const K: usize>(params: &MlDsaParams, pk: &[u8]) -> Result<([u8; 32], [[u16; N]; K]), MlDsaError> {
    if pk.len() != params.public_key_size {
        return Err(MlDsaError::InvalidPublicKey);
    }
    let mut rho = [0u8; 32];
    rho.copy_from_slice(&pk[..32]);
    let mut t1 = [[0u16; N]; K];
    let mut pos = 32;

    for r in 0..K {
        for i in (0..N).step_by(4) {
            let b0 = pk[pos] as u16;
            let b1 = pk[pos + 1] as u16;
            let b2 = pk[pos + 2] as u16;
            let b3 = pk[pos + 3] as u16;
            let b4 = pk[pos + 4] as u16;
            t1[r][i] = b0 | ((b1 & 0b0000_0011) << 8);
            t1[r][i + 1] = (b1 >> 2) | ((b2 & 0b0000_1111) << 6);
            t1[r][i + 2] = (b2 >> 4) | ((b3 & 0b0011_1111) << 4);
            t1[r][i + 3] = (b3 >> 6) | ((b4 & 0b1111_1111) << 2);
            pos += 5;
        }
    }
    Ok((rho, t1))
}

fn bitpack_18(z: &Poly, out: &mut [u8]) {
    const B: u32 = 1 << 17;
    debug_assert_eq!(out.len(), 18 * N / 8);
    let mut q = 0usize;

    for i in (0..N).step_by(4) {
        let w0 = (B as i32 - field_centered_mod(z.coeffs[i])) as u32;
        out[q] = w0 as u8;
        out[q + 1] = (w0 >> 8) as u8;
        out[q + 2] = (w0 >> 16) as u8;
        let w1 = (B as i32 - field_centered_mod(z.coeffs[i + 1])) as u32;
        out[q + 2] |= (w1 << 2) as u8;
        out[q + 3] = (w1 >> 6) as u8;
        out[q + 4] = (w1 >> 14) as u8;
        let w2 = (B as i32 - field_centered_mod(z.coeffs[i + 2])) as u32;
        out[q + 4] |= (w2 << 4) as u8;
        out[q + 5] = (w2 >> 4) as u8;
        out[q + 6] = (w2 >> 12) as u8;
        let w3 = (B as i32 - field_centered_mod(z.coeffs[i + 3])) as u32;
        out[q + 6] |= (w3 << 6) as u8;
        out[q + 7] = (w3 >> 2) as u8;
        out[q + 8] = (w3 >> 10) as u8;
        q += 9;
    }
}

fn bitpack_20(z: &Poly, out: &mut [u8]) {
    let b = 1u32 << 19;
    debug_assert_eq!(out.len(), 20 * N / 8);
    let mut q = 0usize;

    for i in (0..N).step_by(2) {
        let w0 = (b as i32 - field_centered_mod(z.coeffs[i])) as u32;
        out[q] = w0 as u8;
        out[q + 1] = (w0 >> 8) as u8;
        out[q + 2] = (w0 >> 16) as u8;
        let w1 = (b as i32 - field_centered_mod(z.coeffs[i + 1])) as u32;
        out[q + 2] |= ((w1 & 0x0F) << 4) as u8;
        out[q + 3] = (w1 >> 4) as u8;
        out[q + 4] = (w1 >> 12) as u8;
        q += 5;
    }
}

fn bitpack(z: &Poly, gamma1_bits: usize, out: &mut [u8]) {
    match gamma1_bits {
        17 => bitpack_18(z, out),
        19 => bitpack_20(z, out),
        _ => unreachable!(),
    }
}

fn bitunpack_18(v: &[u8]) -> Poly {
    const B: u32 = 1 << 17;
    const MASK18: u32 = (1 << 18) - 1;
    debug_assert_eq!(v.len(), 18 * N / 8);
    let mut r = Poly::default();
    let mut p = v;

    for i in (0..N).step_by(4) {
        let w0 = (p[0] as u32) | ((p[1] as u32) << 8) | ((p[2] as u32) << 16);
        r.coeffs[i] = field_sub_to_montgomery(B, w0 & MASK18);
        let w1 = ((p[2] as u32) >> 2) | ((p[3] as u32) << 6) | ((p[4] as u32) << 14);
        r.coeffs[i + 1] = field_sub_to_montgomery(B, w1 & MASK18);
        let w2 = ((p[4] as u32) >> 4) | ((p[5] as u32) << 4) | ((p[6] as u32) << 12);
        r.coeffs[i + 2] = field_sub_to_montgomery(B, w2 & MASK18);
        let w3 = ((p[6] as u32) >> 6) | ((p[7] as u32) << 2) | ((p[8] as u32) << 10);
        r.coeffs[i + 3] = field_sub_to_montgomery(B, w3 & MASK18);
        p = &p[9..];
    }
    r
}

fn bitunpack_20(v: &[u8]) -> Poly {
    let b = 1u32 << 19;
    let mask20 = (1u32 << 20) - 1;
    debug_assert_eq!(v.len(), 20 * N / 8);
    let mut r = Poly::default();
    let mut p = v;

    for i in (0..N).step_by(2) {
        let w0 = (p[0] as u32) | ((p[1] as u32) << 8) | ((p[2] as u32) << 16);
        r.coeffs[i] = field_sub_to_montgomery(b, w0 & mask20);
        let w1 = ((p[2] as u32) >> 4) | ((p[3] as u32) << 4) | ((p[4] as u32) << 12);
        r.coeffs[i + 1] = field_sub_to_montgomery(b, w1 & mask20);
        p = &p[5..];
    }
    r
}

fn bitunpack(v: &[u8], gamma1_bits: usize) -> Poly {
    match gamma1_bits {
        17 => bitunpack_18(v),
        19 => bitunpack_20(v),
        _ => unreachable!(),
    }
}

fn hint_encode<const K: usize>(params: &MlDsaParams, h: &[[u8; N]; K], out: &mut [u8]) {
    let omega = params.omega;
    debug_assert_eq!(out.len(), omega + K);
    out.fill(0);
    let mut idx: usize = 0;

    for i in 0..K {
        for j in 0..N {
            if h[i][j] != 0 {
                out[idx] = j as u8;
                idx += 1;
            }
        }
        out[omega + i] = idx as u8;
    }
}

fn hint_decode<const K: usize>(params: &MlDsaParams, sig: &[u8]) -> Result<[[u8; N]; K], MlDsaError> {
    let omega = params.omega;
    if sig.len() != omega + K {
        return Err(MlDsaError::InvalidSignatureLength);
    }
    let mut h = [[0u8; N]; K];
    let mut idx: usize = 0;

    for i in 0..K {
        let limit = sig[omega + i] as usize;
        if limit < idx || limit > omega {
            return Err(MlDsaError::InvalidSignature);
        }
        // Track polynomial start so the ordering check doesn't fire across polynomial boundaries.
        let poly_start = idx;
        while idx < limit {
            let j = sig[idx] as usize;
            // FIPS 204 §6.2 Algorithm 24: indices within a polynomial must be strictly increasing.
            if idx > poly_start && sig[idx - 1] as usize >= j {
                return Err(MlDsaError::InvalidSignature);
            }
            if j >= N {
                return Err(MlDsaError::InvalidSignature);
            }
            h[i][j] = 1;
            idx += 1;
        }
    }
    for k in idx..omega {
        if sig[k] != 0 {
            return Err(MlDsaError::InvalidSignature);
        }
    }
    Ok(h)
}

fn sig_encode<const K: usize, const L: usize>(
    params: &MlDsaParams,
    ch: &[u8],
    z: &[Poly; L],
    h: &[[u8; N]; K],
    out: &mut [u8],
) {
    debug_assert_eq!(out.len(), params.signature_size);
    let lo4 = params.lambda_over_4;
    out[..lo4].copy_from_slice(ch);

    let mut pos = lo4;
    for poly in z.iter() {
        let pz = params.polyz_bytes;
        bitpack(poly, params.gamma1_bits, &mut out[pos..pos + pz]);
        pos += pz;
    }

    hint_encode::<K>(params, h, &mut out[pos..]);
}

fn sig_decode<const K: usize, const L: usize>(
    params: &MlDsaParams,
    sig: &[u8],
) -> Result<([u8; MAX_LAMBDA_OVER_4], [Poly; L], [[u8; N]; K]), MlDsaError> {
    if sig.len() != params.signature_size {
        return Err(MlDsaError::InvalidSignatureLength);
    }
    let lo4 = params.lambda_over_4;
    let mut ch = [0u8; MAX_LAMBDA_OVER_4];
    ch[..lo4].copy_from_slice(&sig[..lo4]);

    let mut z: [Poly; L] = core::array::from_fn(|_| Poly::default());
    let mut pos = lo4;
    for poly in z.iter_mut() {
        let pz = params.polyz_bytes;
        *poly = bitunpack(&sig[pos..pos + pz], params.gamma1_bits);
        pos += pz;
    }

    let h = hint_decode::<K>(params, &sig[pos..])?;

    Ok((ch, z, h))
}

fn w1_encode<const K: usize>(params: &MlDsaParams, w1: &[[u8; N]; K]) -> ([u8; MAX_W1_BYTES], usize) {
    let mut buf = [0u8; MAX_W1_BYTES];
    let mut pos = 0usize;

    match params.gamma2_den {
        32 => {
            // Coefficients are <= 15, four bits each.
            for w in w1.iter() {
                for i in (0..N).step_by(2) {
                    buf[pos] = w[i] | (w[i + 1] << 4);
                    pos += 1;
                }
            }
        }
        88 => {
            // Coefficients are <= 43, six bits each.
            for w in w1.iter() {
                for i in (0..N).step_by(4) {
                    let (b0, b1, b2, b3) = (w[i], w[i + 1], w[i + 2], w[i + 3]);
                    buf[pos] = b0 | (b1 << 6);
                    buf[pos + 1] = (b1 >> 2) | (b2 << 4);
                    buf[pos + 2] = (b2 >> 4) | (b3 << 2);
                    pos += 3;
                }
            }
        }
        _ => unreachable!(),
    }

    (buf, pos)
}

fn compute_matrix_a_into<const K: usize, const L: usize>(a: &mut [[NttPoly; L]; K], rho: &[u8; 32]) {
    if Backend::detect() == Backend::Scalar {
        for r in 0..K {
            for s in 0..L {
                a[r][s] = sample_ntt(rho, s as u8, r as u8);
            }
        }
        return;
    }

    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    {
        if std::arch::is_x86_feature_detected!("avx512f") {
            compute_matrix_a_batched_into::<K, L, 8>(a, rho);
            return;
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            compute_matrix_a_batched_into::<K, L, 4>(a, rho);
            return;
        }
    }

    #[cfg(all(target_arch = "x86_64", not(feature = "std"), target_feature = "avx512f"))]
    {
        compute_matrix_a_batched_into::<K, L, 8>(a, rho);
        return;
    }

    #[cfg(all(target_arch = "x86_64", not(feature = "std"), target_feature = "avx2"))]
    {
        compute_matrix_a_batched_into::<K, L, 4>(a, rho);
        return;
    }

    compute_matrix_a_batched_into::<K, L, 2>(a, rho);
}

fn sample_ntt_from_block(out: &mut [FieldElement], buf: &[u8]) -> usize {
    let mut ctr = 0usize;
    let mut pos = 0usize;
    while ctr < out.len() && pos + 3 <= buf.len() {
        let v = (buf[pos] as u32) | ((buf[pos + 1] as u32) << 8) | ((buf[pos + 2] as u32) << 16);
        pos += 3;
        let v = v & 0x7FFFFF;
        if v < Q {
            out[ctr] = field_to_montgomery(v);
            ctr += 1;
        }
    }
    ctr
}

fn compute_matrix_a_batched_into<const K: usize, const L: usize, const W: usize>(
    a: &mut [[NttPoly; L]; K],
    rho: &[u8; 32],
) {
    let streams = K * L;
    let mut stream = 0usize;

    while stream < streams {
        let take = core::cmp::min(W, streams - stream);
        let mut messages = [[0u8; 34]; W];
        let mut coordinates = [(0usize, 0usize); W];

        for w in 0..W {
            let index = stream + core::cmp::min(w, take - 1);
            let r = index / L;
            let s = index % L;
            messages[w][..32].copy_from_slice(rho);
            messages[w][32] = s as u8;
            messages[w][33] = r as u8;
            coordinates[w] = (r, s);
        }

        let refs: [&[u8]; W] = core::array::from_fn(|w| &messages[w][..]);
        let mut sponge = SpongeX::<W, 24>::new(168, 0x1f, Backend::detect());
        sponge.absorb_batch(&refs);

        let mut polynomials: [NttPoly; W] = core::array::from_fn(|_| NttPoly::default());
        let mut counts = [0usize; W];
        let mut blocks = [[0u8; 168]; W];
        sponge.squeeze_batch::<168>(&mut blocks);

        loop {
            for w in 0..W {
                if counts[w] < N {
                    counts[w] += sample_ntt_from_block(&mut polynomials[w].coeffs[counts[w]..], &blocks[w]);
                }
            }
            if counts.iter().all(|&count| count >= N) {
                break;
            }
            sponge.squeeze_batch::<168>(&mut blocks);
        }

        for w in 0..take {
            let (r, s) = coordinates[w];
            a[r][s] = core::mem::take(&mut polynomials[w]);
        }

        stream += take;
    }
}

pub(crate) fn compute_pubkey_hash(pk: &[u8]) -> [u8; 64] {
    let mut shake = Shake256::new();
    shake.absorb(pk);
    let mut tr = [0u8; 64];
    shake.squeeze(&mut tr);
    tr
}

fn compute_message_hash(tr: &[u8; 64], message: &[u8], ctx: &[u8]) -> Result<[u8; 64], MlDsaError> {
    if ctx.len() > CONTEXT_MAX_LEN {
        return Err(MlDsaError::ContextTooLong);
    }
    let mut shake = Shake256::new();
    shake.absorb(tr);
    shake.absorb(&[0u8]);
    shake.absorb(&[ctx.len() as u8]);
    shake.absorb(ctx);
    shake.absorb(message);
    let mut mu = [0u8; 64];
    shake.squeeze(&mut mu);
    Ok(mu)
}

fn compute_t1_hat_into<const K: usize>(t1: &[[u16; N]; K], out: &mut [NttPoly; K]) {
    for i in 0..K {
        let mut w = Poly::default();
        for j in 0..N {
            w.coeffs[j] = field_to_montgomery((t1[i][j] as u32) << D);
        }
        out[i] = ntt(&w);
    }
}

/// Expanded key material shared by all ML-DSA parameter sets.
///
/// This is the only way to sign: key generation runs once when the key is
/// initialized and the resulting matrix `A` and secret vectors in the NTT
/// domain are cached, so signing does not repeat the expensive key generation.
///
/// The value is a plain fixed-size type that never allocates. It is large
/// (tens of kilobytes, up to about 80 KiB for ML-DSA-87), so constructing it
/// uses a correspondingly large amount of stack; callers on memory-constrained
/// targets should keep it in long-lived storage rather than creating it in a
/// deeply nested call.
#[cfg_attr(feature = "zeroize", derive(Zeroize, ZeroizeOnDrop))]
pub(crate) struct MlDsaKeyMaterial<const K: usize, const L: usize, const PK_SIZE: usize> {
    seed: [u8; SEED_SIZE],
    key_bytes: [u8; 32],
    pk: [u8; PK_SIZE],
    tr: [u8; 64],
    a: [[NttPoly; L]; K],
    s1_hat: [NttPoly; L],
    s2_hat: [NttPoly; K],
    t0_hat: [NttPoly; K],
}

impl<const K: usize, const L: usize, const PK_SIZE: usize> MlDsaKeyMaterial<K, L, PK_SIZE> {
    /// Creates a zeroed, uninitialized key material value.
    ///
    /// SAFETY: all fields are plain arrays of integers and polynomials whose
    /// all-zero bit pattern is a valid value, so `zeroed` is sound here. The
    /// key must be initialized before signing.
    pub(crate) const fn new() -> Self {
        // SAFETY: see above.
        unsafe { core::mem::zeroed() }
    }

    /// Expands `seed` into a fresh signing key.
    pub(crate) fn from_seed(params: &MlDsaParams, seed: &[u8; SEED_SIZE]) -> Self {
        let mut this = Self::new();
        this.init(params, seed);
        this
    }

    /// Generates a fresh random signing key.
    #[cfg(feature = "random")]
    pub(crate) fn from_random(params: &MlDsaParams) -> Result<Self, MlDsaError> {
        let mut this = Self::new();
        this.generate(params)?;
        Ok(this)
    }

    /// Expands `seed` into a signing key, overwriting any previous state.
    pub(crate) fn init(&mut self, params: &MlDsaParams, seed: &[u8; SEED_SIZE]) {
        debug_assert_eq!(PK_SIZE, params.public_key_size);
        let mut shake = Shake256::new();
        shake.absorb(seed);
        shake.absorb(&[K as u8, L as u8]);
        let mut rho = [0u8; 32];
        let mut rhos = [0u8; 64];
        shake.squeeze(&mut rho);
        shake.squeeze(&mut rhos);
        shake.squeeze(&mut self.key_bytes);

        compute_matrix_a_into::<K, L>(&mut self.a, &rho);

        for r in 0..L {
            let s1 = sample_bounded_poly(&rhos, r as u8, params.eta);
            self.s1_hat[r] = ntt(&s1);
        }
        for r in 0..K {
            let s2 = sample_bounded_poly(&rhos, (L + r) as u8, params.eta);
            self.s2_hat[r] = ntt(&s2);
        }

        let mut t1 = [[0u16; N]; K];
        for i in 0..K {
            let mut t_hat = self.s2_hat[i].clone();
            for j in 0..L {
                ntt_mul_add(&self.a[i][j], &self.s1_hat[j], &mut t_hat);
            }
            let t = invntt(&t_hat);
            let mut t0 = Poly::default();
            for j in 0..N {
                (t1[i][j], t0.coeffs[j]) = power2round(t.coeffs[j]);
            }
            self.t0_hat[i] = ntt(&t0);
        }

        pk_encode::<K>(&rho, &t1, &mut self.pk);
        self.tr = compute_pubkey_hash(&self.pk);
        self.seed = *seed;
    }

    #[cfg(feature = "random")]
    pub(crate) fn generate(&mut self, params: &MlDsaParams) -> Result<[u8; SEED_SIZE], MlDsaError> {
        let seed: [u8; SEED_SIZE] = crate::random::bytes()?;
        self.init(params, &seed);
        Ok(seed)
    }

    pub(crate) fn public_key(&self) -> &[u8; PK_SIZE] {
        &self.pk
    }

    pub(crate) fn seed(&self) -> &[u8; SEED_SIZE] {
        &self.seed
    }

    pub(crate) fn sign_derand_into(
        &self,
        params: &MlDsaParams,
        message: &[u8],
        ctx: &[u8],
        rnd: &[u8; 32],
        sig_out: &mut [u8],
    ) -> Result<(), MlDsaError> {
        let mut mu = compute_message_hash(&self.tr, message, ctx)?;
        let result = self.sign_internal(params, &mu, rnd, sig_out);
        // FIPS 204 Section 3.6.2: destroy the message representative.
        wipe(&mut mu);
        result
    }

    pub(crate) fn sign_external_mu_derand_into(
        &self,
        params: &MlDsaParams,
        mu: &[u8; 64],
        rnd: &[u8; 32],
        sig_out: &mut [u8],
    ) -> Result<(), MlDsaError> {
        self.sign_internal(params, mu, rnd, sig_out)
    }

    fn sign_internal(
        &self,
        params: &MlDsaParams,
        mu: &[u8; 64],
        rnd: &[u8; 32],
        sig_out: &mut [u8],
    ) -> Result<(), MlDsaError> {
        const {
            assert!(
                (K == 4 && L == 4) || (K == 6 && L == 5) || (K == 8 && L == 7),
                "unsupported ML-DSA parameter set"
            );
        }
        debug_assert_eq!(sig_out.len(), params.signature_size);
        let a = &self.a;
        let s1_hat = &self.s1_hat;
        let s2_hat = &self.s2_hat;
        let t0_hat = &self.t0_hat;

        let gamma1beta = params.gamma1 - params.beta;
        let gamma2 = params.gamma2;
        let gamma2beta = gamma2 - params.beta;
        let lo4 = params.lambda_over_4;

        let mut h_shake = Shake256::new();
        h_shake.absorb(&self.key_bytes);
        h_shake.absorb(rnd);
        h_shake.absorb(mu);
        let mut nonce = [0u8; 64];
        h_shake.squeeze(&mut nonce);

        let mut kappa: usize = 0;
        let mut iterations: usize = 0;

        loop {
            if iterations >= MAX_SIGN_ITERATIONS {
                // FIPS 204 Table 3: destroy intermediate results and fail.
                wipe(&mut nonce);
                return Err(MlDsaError::RetryLimitExceeded);
            }
            iterations += 1;

            let mut y = expand_mask_batch::<L>(&nonce, kappa, params);
            kappa += L;

            let mut y_hat: [NttPoly; L] = core::array::from_fn(|_| NttPoly::default());
            for i in 0..L {
                y_hat[i] = ntt(&y[i]);
            }

            let mut w: [Poly; K] = core::array::from_fn(|_| Poly::default());
            for i in 0..K {
                let mut w_hat = NttPoly::default();
                for j in 0..L {
                    ntt_mul_add(&a[i][j], &y_hat[j], &mut w_hat);
                }
                w[i] = invntt(&w_hat);
            }

            let mut w1 = [[0u8; N]; K];
            for i in 0..K {
                w1[i] = highbits_poly(&w[i], params);
            }

            let mut ch_shake = Shake256::new();
            ch_shake.absorb(mu);
            let (w1_bytes, w1_len) = w1_encode::<K>(params, &w1);
            ch_shake.absorb(&w1_bytes[..w1_len]);
            let mut ct = [0u8; MAX_LAMBDA_OVER_4];
            ch_shake.squeeze(&mut ct[..lo4]);

            let mut c = sample_in_ball(&ct[..lo4], params.tau);
            let mut c_hat = ntt(&c);

            let mut cs1: [Poly; L] = core::array::from_fn(|_| Poly::default());
            for i in 0..L {
                cs1[i] = invntt(&ntt_mul(&c_hat, &s1_hat[i]));
            }
            let mut cs2: [Poly; K] = core::array::from_fn(|_| Poly::default());
            for i in 0..K {
                cs2[i] = invntt(&ntt_mul(&c_hat, &s2_hat[i]));
            }

            // Each phase inspects every polynomial (no early `break`) so the
            // number of iterations does not reveal which index failed first.
            let mut z: [Poly; L] = core::array::from_fn(|_| Poly::default());
            let mut reject = false;
            for i in 0..L {
                z[i] = poly_add(&y[i], &cs1[i]);
                reject |= coefficients_exceed_bound(&z[i], gamma1beta);
            }
            if reject {
                wipe_secrets!(y, y_hat, w, w1, c, c_hat, cs1, cs2, z);
                continue;
            }

            for i in 0..K {
                let r0 = poly_sub(&w[i], &cs2[i]);
                reject |= lowbits_exceed_bound(&r0, gamma2beta, params.gamma2_den);
            }
            if reject {
                wipe_secrets!(y, y_hat, w, w1, c, c_hat, cs1, cs2, z);
                continue;
            }

            let mut ct0: [Poly; K] = core::array::from_fn(|_| Poly::default());
            for i in 0..K {
                ct0[i] = invntt(&ntt_mul(&c_hat, &t0_hat[i]));
                reject |= coefficients_exceed_bound(&ct0[i], gamma2);
            }
            if reject {
                wipe_secrets!(y, y_hat, w, w1, c, c_hat, cs1, cs2, z, ct0);
                continue;
            }

            let mut total_hints: usize = 0;
            let mut h = [[0u8; N]; K];
            for i in 0..K {
                let (hi, count) = make_hint_poly(&ct0[i], &w[i], &cs2[i], params);
                h[i] = hi;
                total_hints += count;
            }
            if total_hints > params.omega {
                wipe_secrets!(y, y_hat, w, w1, c, c_hat, cs1, cs2, z, ct0);
                continue;
            }

            sig_encode::<K, L>(params, &ct[..lo4], &z, &h, sig_out);
            // FIPS 204 Section 3.6.2: destroy the secret intermediates and
            // nonce seed.
            wipe_secrets!(y, y_hat, w, w1, c, c_hat, cs1, cs2, z, ct0);
            wipe(&mut nonce);
            return Ok(());
        }
    }
}

#[inline(never)]
fn verify_internal<const K: usize, const L: usize, const PK_SIZE: usize, const SIG_SIZE: usize>(
    params: &MlDsaParams,
    pk: &[u8; PK_SIZE],
    mu: &[u8; 64],
    sig: &[u8; SIG_SIZE],
) -> Result<(), MlDsaError> {
    const {
        assert!(
            (K == 4 && L == 4) || (K == 6 && L == 5) || (K == 8 && L == 7),
            "unsupported ML-DSA parameter set"
        );
    }
    let (rho, t1) = pk_decode::<K>(params, pk)?;
    let (ch, z, h) = sig_decode::<K, L>(params, sig)?;

    let gamma1beta = params.gamma1 - params.beta;

    // FIPS 204 §6.2 Algorithm 3 step 5: check ||z||∞ < γ1 − β before the
    // expensive matrix-vector product.
    for item in z.iter() {
        if coefficients_exceed_bound(item, gamma1beta) {
            return Err(MlDsaError::InvalidSignature);
        }
    }

    let mut a: [[NttPoly; L]; K] = core::array::from_fn(|_| core::array::from_fn(|_| NttPoly::default()));
    compute_matrix_a_into::<K, L>(&mut a, &rho);
    let mut t1_hat: [NttPoly; K] = core::array::from_fn(|_| NttPoly::default());
    compute_t1_hat_into::<K>(&t1, &mut t1_hat);

    let c = sample_in_ball(&ch[..params.lambda_over_4], params.tau);
    let c_hat = ntt(&c);

    let mut z_hat: [NttPoly; L] = core::array::from_fn(|_| NttPoly::default());
    for i in 0..L {
        z_hat[i] = ntt(&z[i]);
    }

    let mut w_approx: [Poly; K] = core::array::from_fn(|_| Poly::default());
    for i in 0..K {
        let mut w_hat = NttPoly::default();
        for j in 0..L {
            ntt_mul_add(&a[i][j], &z_hat[j], &mut w_hat);
        }
        ntt_mul_sub(&c_hat, &t1_hat[i], &mut w_hat);
        w_approx[i] = invntt(&w_hat);
    }

    let mut w1 = [[0u8; N]; K];
    for i in 0..K {
        w1[i] = use_hint_poly(&w_approx[i], &h[i], params);
    }

    let mut ch_shake = Shake256::new();
    ch_shake.absorb(mu);
    let (w1_bytes, w1_len) = w1_encode::<K>(params, &w1);
    ch_shake.absorb(&w1_bytes[..w1_len]);
    let mut computed_ch = [0u8; MAX_LAMBDA_OVER_4];
    ch_shake.squeeze(&mut computed_ch[..params.lambda_over_4]);

    if !constant_time_eq(&ch[..params.lambda_over_4], &computed_ch[..params.lambda_over_4]) {
        return Err(MlDsaError::InvalidSignature);
    }

    Ok(())
}

/// Verifies a signature over `message` with the optional context `ctx`.
pub(crate) fn verify_message<const K: usize, const L: usize, const PK_SIZE: usize, const SIG_SIZE: usize>(
    params: &MlDsaParams,
    pk: &[u8; PK_SIZE],
    message: &[u8],
    sig: &[u8; SIG_SIZE],
    ctx: &[u8],
) -> Result<(), MlDsaError> {
    let tr = compute_pubkey_hash(pk);
    let mu = compute_message_hash(&tr, message, ctx)?;
    verify_internal::<K, L, PK_SIZE, SIG_SIZE>(params, pk, &mu, sig)
}

/// Verifies a signature over a precomputed 64-byte message representative `mu`
/// (FIPS 204 "external mu" verification).
pub(crate) fn verify_external_mu<const K: usize, const L: usize, const PK_SIZE: usize, const SIG_SIZE: usize>(
    params: &MlDsaParams,
    pk: &[u8; PK_SIZE],
    mu: &[u8; 64],
    sig: &[u8; SIG_SIZE],
) -> Result<(), MlDsaError> {
    verify_internal::<K, L, PK_SIZE, SIG_SIZE>(params, pk, mu, sig)
}

/// AArch64 NEON implementations of the ML-DSA NTT kernels.
///
/// Unlike ML-KEM, LLVM does not auto-vectorize the 32-bit field arithmetic
/// here, so the vector kernels provide a real speed-up. NEON is part of the
/// aarch64 baseline, so selection is at compile time. Correctness is checked
/// against the scalar kernels by the `*_matches_scalar` tests and end-to-end by
/// the FIPS 204 known-answer tests.
#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon {
    use core::arch::aarch64::*;

    use super::*;

    /// `field_reduce_once` on four lanes.
    #[inline]
    #[target_feature(enable = "neon")]
    fn reduce_once4(x: uint32x4_t) -> uint32x4_t {
        let q = vdupq_n_u32(Q);
        let sub = vsubq_u32(x, q);
        let mask = vshrq_n_s32(vreinterpretq_s32_u32(sub), 31);
        let masked = vandq_u32(vreinterpretq_u32_s32(mask), q);
        vaddq_u32(sub, masked)
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn add4(a: uint32x4_t, b: uint32x4_t) -> uint32x4_t {
        reduce_once4(vaddq_u32(a, b))
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn sub4(a: uint32x4_t, b: uint32x4_t) -> uint32x4_t {
        reduce_once4(vaddq_u32(vsubq_u32(a, b), vdupq_n_u32(Q)))
    }

    /// `field_reduce_once` on two lanes.
    #[inline]
    #[target_feature(enable = "neon")]
    fn reduce_once2(x: uint32x2_t) -> uint32x2_t {
        let q = vdup_n_u32(Q);
        let sub = vsub_u32(x, q);
        let mask = vshr_n_s32(vreinterpret_s32_u32(sub), 31);
        let masked = vand_u32(vreinterpret_u32_s32(mask), q);
        vadd_u32(sub, masked)
    }

    /// `field_montgomery_reduce` on two 64-bit products, narrowed to 32 bits.
    #[inline]
    #[target_feature(enable = "neon")]
    fn montgomery_reduce2(x: uint64x2_t) -> uint32x2_t {
        let q = vdup_n_u32(Q);
        let t = vmul_u32(vmovn_u64(x), vdup_n_u32(QINV));
        let tq = vmull_u32(t, q);
        let u = vshrq_n_u64(vaddq_u64(x, tq), 32);
        reduce_once2(vmovn_u64(u))
    }

    /// `field_montgomery_mul` on four lanes.
    #[inline]
    #[target_feature(enable = "neon")]
    fn montgomery_mul4(a: uint32x4_t, b: uint32x4_t) -> uint32x4_t {
        let lo = montgomery_reduce2(vmull_u32(vget_low_u32(a), vget_low_u32(b)));
        let hi = montgomery_reduce2(vmull_high_u32(a, b));
        vcombine_u32(lo, hi)
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn montgomery_mul4_scalar(zeta: u32, y: uint32x4_t) -> uint32x4_t {
        montgomery_mul4(vdupq_n_u32(zeta), y)
    }

    pub(super) fn ntt(f: &Poly) -> NttPoly {
        let mut f = NttPoly {
            coeffs: f.coeffs,
        };
        // SAFETY: NEON is enabled on aarch64. Each vector load/store accesses
        // `j` or `j + len` for `j < start + len` with `start + 2*len <= N` and
        // `len >= 8` a multiple of 4, so `j + len + 4 <= N`.
        let mut m: usize = 0;
        unsafe {
            let ptr = f.coeffs.as_mut_ptr();

            let mut len: usize = 128;
            while len >= 8 {
                let mut start: usize = 0;
                while start < N {
                    m += 1;
                    let zeta = ZETAS[m];
                    let mut j = start;
                    while j < start + len {
                        let x = vld1q_u32(ptr.add(j));
                        let y = vld1q_u32(ptr.add(j + len));
                        let t = montgomery_mul4_scalar(zeta, y);
                        vst1q_u32(ptr.add(j), add4(x, t));
                        vst1q_u32(ptr.add(j + len), sub4(x, t));
                        j += 4;
                    }
                    start += 2 * len;
                }
                len /= 2;
            }
        }

        // Remaining distance 4, 2 and 1 stages, identical to the scalar kernel.
        let c = &mut f.coeffs;
        let mut start: usize = 0;
        while start < N {
            m += 1;
            let zeta = ZETAS[m];
            for k in 0..4 {
                let t = field_montgomery_mul(zeta, c[start + 4 + k]);
                c[start + 4 + k] = field_sub(c[start + k], t);
                c[start + k] = field_add(c[start + k], t);
            }
            start += 8;
        }
        start = 0;
        while start < N {
            m += 1;
            let zeta = ZETAS[m];
            for k in 0..2 {
                let t = field_montgomery_mul(zeta, c[start + 2 + k]);
                c[start + 2 + k] = field_sub(c[start + k], t);
                c[start + k] = field_add(c[start + k], t);
            }
            start += 4;
        }
        start = 0;
        while start < N {
            m += 1;
            let zeta = ZETAS[m];
            let t = field_montgomery_mul(zeta, c[start + 1]);
            c[start + 1] = field_sub(c[start], t);
            c[start] = field_add(c[start], t);
            start += 2;
        }

        f
    }

    pub(super) fn invntt(f: &NttPoly) -> Poly {
        let mut f = NttPoly {
            coeffs: f.coeffs,
        };
        let c = &mut f.coeffs;
        let mut m: usize = 255;

        // Distance 1, 2 and 4 stages, identical to the scalar kernel.
        let mut start: usize = 0;
        while start < N {
            let zeta = ZETAS[m];
            m -= 1;
            let t = c[start];
            c[start] = field_add(t, c[start + 1]);
            c[start + 1] = field_montgomery_mul(zeta, field_sub(c[start + 1], t));
            start += 2;
        }
        start = 0;
        while start < N {
            let zeta = ZETAS[m];
            m -= 1;
            for k in 0..2 {
                let t = c[start + k];
                c[start + k] = field_add(t, c[start + 2 + k]);
                c[start + 2 + k] = field_montgomery_mul(zeta, field_sub(c[start + 2 + k], t));
            }
            start += 4;
        }
        start = 0;
        while start < N {
            let zeta = ZETAS[m];
            m -= 1;
            for k in 0..4 {
                let t = c[start + k];
                c[start + k] = field_add(t, c[start + 4 + k]);
                c[start + 4 + k] = field_montgomery_mul(zeta, field_sub(c[start + 4 + k], t));
            }
            start += 8;
        }

        // SAFETY: as in `ntt`; here `len` runs 8, 16, ..., 128.
        unsafe {
            let ptr = f.coeffs.as_mut_ptr();
            let mut len: usize = 8;
            while len < N {
                let mut start: usize = 0;
                while start < N {
                    let zeta = ZETAS[m];
                    m -= 1;
                    let mut j = start;
                    while j < start + len {
                        let x = vld1q_u32(ptr.add(j));
                        let y = vld1q_u32(ptr.add(j + len));
                        vst1q_u32(ptr.add(j), add4(x, y));
                        vst1q_u32(ptr.add(j + len), montgomery_mul4_scalar(zeta, sub4(y, x)));
                        j += 4;
                    }
                    start += 2 * len;
                }
                len *= 2;
            }

            // Final scaling by N^-1.
            let ninv = vdupq_n_u32(N_INV);
            let mut i = 0;
            while i < N {
                vst1q_u32(ptr.add(i), montgomery_mul4(vld1q_u32(ptr.add(i)), ninv));
                i += 4;
            }
        }

        Poly {
            coeffs: f.coeffs,
        }
    }

    pub(super) fn ntt_mul(a: &NttPoly, b: &NttPoly) -> NttPoly {
        let mut r = NttPoly::default();
        let (ap, bp, rp) = (a.coeffs.as_ptr(), b.coeffs.as_ptr(), r.coeffs.as_mut_ptr());
        // SAFETY: all four lanes stay within the 256-element arrays.
        unsafe {
            let mut i = 0;
            while i < N {
                vst1q_u32(rp.add(i), montgomery_mul4(vld1q_u32(ap.add(i)), vld1q_u32(bp.add(i))));
                i += 4;
            }
        }
        r
    }

    pub(super) fn ntt_mul_add(a: &NttPoly, b: &NttPoly, acc: &mut NttPoly) {
        let (ap, bp, rp) = (a.coeffs.as_ptr(), b.coeffs.as_ptr(), acc.coeffs.as_mut_ptr());
        // SAFETY: all four lanes stay within the 256-element arrays.
        unsafe {
            let mut i = 0;
            while i < N {
                let product = montgomery_mul4(vld1q_u32(ap.add(i)), vld1q_u32(bp.add(i)));
                vst1q_u32(rp.add(i), add4(vld1q_u32(rp.add(i)), product));
                i += 4;
            }
        }
    }

    pub(super) fn ntt_mul_sub(a: &NttPoly, b: &NttPoly, acc: &mut NttPoly) {
        let (ap, bp, rp) = (a.coeffs.as_ptr(), b.coeffs.as_ptr(), acc.coeffs.as_mut_ptr());
        // SAFETY: all four lanes stay within the 256-element arrays.
        unsafe {
            let mut i = 0;
            while i < N {
                let product = montgomery_mul4(vld1q_u32(ap.add(i)), vld1q_u32(bp.add(i)));
                vst1q_u32(rp.add(i), sub4(vld1q_u32(rp.add(i)), product));
                i += 4;
            }
        }
    }
}

/// AVX2 implementations of the ML-DSA NTT kernels (x86-64, `std`).
///
/// Selected at runtime with `is_x86_feature_detected!("avx2")`. Correctness is
/// checked against the scalar kernels by the `*_matches_scalar` tests (run
/// under emulation if no AVX2 target is available) and end-to-end by the FIPS 204
/// known-answer tests.
#[cfg(all(target_arch = "x86_64", feature = "std"))]
mod avx2 {
    use core::arch::x86_64::*;

    use super::*;

    /// `field_reduce_once` on eight lanes.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn reduce_once8(x: __m256i) -> __m256i {
        let q = _mm256_set1_epi32(Q as i32);
        let sub = _mm256_sub_epi32(x, q);
        let mask = _mm256_cmpgt_epi32(q, x); // all-ones where x < q
        _mm256_blendv_epi8(sub, x, mask)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn add8(a: __m256i, b: __m256i) -> __m256i {
        reduce_once8(_mm256_add_epi32(a, b))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn sub8(a: __m256i, b: __m256i) -> __m256i {
        reduce_once8(_mm256_add_epi32(_mm256_sub_epi32(a, b), _mm256_set1_epi32(Q as i32)))
    }

    /// Montgomery reduction of four 64-bit products (one per 64-bit lane),
    /// yielding the reduced 32-bit value in the low half of each lane.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn montgomery_reduce_4x64(x: __m256i) -> __m256i {
        let t = _mm256_mul_epu32(x, _mm256_set1_epi32(QINV as i32));
        let tq = _mm256_mul_epu32(t, _mm256_set1_epi32(Q as i32));
        let u = _mm256_srli_epi64(_mm256_add_epi64(x, tq), 32);
        reduce_once8(u)
    }

    /// `field_montgomery_mul` on eight lanes.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn montgomery_mul8(a: __m256i, b: __m256i) -> __m256i {
        let even = montgomery_reduce_4x64(_mm256_mul_epu32(a, b));
        let odd = montgomery_reduce_4x64(_mm256_mul_epu32(_mm256_srli_epi64(a, 32), _mm256_srli_epi64(b, 32)));
        _mm256_or_si256(even, _mm256_slli_epi64(odd, 32))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn montgomery_mul8_scalar(zeta: u32, y: __m256i) -> __m256i {
        montgomery_mul8(_mm256_set1_epi32(zeta as i32), y)
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn ntt(f: &Poly) -> NttPoly {
        let mut f = NttPoly {
            coeffs: f.coeffs,
        };
        // SAFETY: AVX2 is enabled by the caller's runtime check. Every vector
        // load/store stays within `N` because `len >= 8` is a multiple of 4 and
        // `start + 2*len <= N`.
        unsafe {
            let ptr = f.coeffs.as_mut_ptr();
            let mut m: usize = 0;

            let mut len: usize = 128;
            while len >= 8 {
                let mut start: usize = 0;
                while start < N {
                    m += 1;
                    let zeta = ZETAS[m];
                    let mut j = start;
                    while j < start + len {
                        let x = _mm256_loadu_si256(ptr.add(j).cast());
                        let y = _mm256_loadu_si256(ptr.add(j + len).cast());
                        let t = montgomery_mul8_scalar(zeta, y);
                        _mm256_storeu_si256(ptr.add(j).cast(), add8(x, t));
                        _mm256_storeu_si256(ptr.add(j + len).cast(), sub8(x, t));
                        j += 8;
                    }
                    start += 2 * len;
                }
                len /= 2;
            }

            // Remaining distance 4, 2 and 1 stages.
            let c = &mut f.coeffs;
            let mut start: usize = 0;
            while start < N {
                m += 1;
                let zeta = ZETAS[m];
                for k in 0..4 {
                    let t = field_montgomery_mul(zeta, c[start + 4 + k]);
                    c[start + 4 + k] = field_sub(c[start + k], t);
                    c[start + k] = field_add(c[start + k], t);
                }
                start += 8;
            }
            start = 0;
            while start < N {
                m += 1;
                let zeta = ZETAS[m];
                for k in 0..2 {
                    let t = field_montgomery_mul(zeta, c[start + 2 + k]);
                    c[start + 2 + k] = field_sub(c[start + k], t);
                    c[start + k] = field_add(c[start + k], t);
                }
                start += 4;
            }
            start = 0;
            while start < N {
                m += 1;
                let zeta = ZETAS[m];
                let t = field_montgomery_mul(zeta, c[start + 1]);
                c[start + 1] = field_sub(c[start], t);
                c[start] = field_add(c[start], t);
                start += 2;
            }
        }

        f
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn invntt(f: &NttPoly) -> Poly {
        let mut f = NttPoly {
            coeffs: f.coeffs,
        };
        let c = &mut f.coeffs;
        let mut m: usize = 255;

        // Distance 1, 2 and 4 stages.
        let mut start: usize = 0;
        while start < N {
            let zeta = ZETAS[m];
            m -= 1;
            let t = c[start];
            c[start] = field_add(t, c[start + 1]);
            c[start + 1] = field_montgomery_mul(zeta, field_sub(c[start + 1], t));
            start += 2;
        }
        start = 0;
        while start < N {
            let zeta = ZETAS[m];
            m -= 1;
            for k in 0..2 {
                let t = c[start + k];
                c[start + k] = field_add(t, c[start + 2 + k]);
                c[start + 2 + k] = field_montgomery_mul(zeta, field_sub(c[start + 2 + k], t));
            }
            start += 4;
        }
        start = 0;
        while start < N {
            let zeta = ZETAS[m];
            m -= 1;
            for k in 0..4 {
                let t = c[start + k];
                c[start + k] = field_add(t, c[start + 4 + k]);
                c[start + 4 + k] = field_montgomery_mul(zeta, field_sub(c[start + 4 + k], t));
            }
            start += 8;
        }

        // SAFETY: as in `ntt`; `len` runs 8, 16, ..., 128.
        unsafe {
            let ptr = f.coeffs.as_mut_ptr();
            let mut len: usize = 8;
            while len < N {
                let mut start: usize = 0;
                while start < N {
                    let zeta = ZETAS[m];
                    m -= 1;
                    let mut j = start;
                    while j < start + len {
                        let x = _mm256_loadu_si256(ptr.add(j).cast());
                        let y = _mm256_loadu_si256(ptr.add(j + len).cast());
                        _mm256_storeu_si256(ptr.add(j).cast(), add8(x, y));
                        _mm256_storeu_si256(ptr.add(j + len).cast(), montgomery_mul8_scalar(zeta, sub8(y, x)));
                        j += 8;
                    }
                    start += 2 * len;
                }
                len *= 2;
            }

            let ninv = _mm256_set1_epi32(N_INV as i32);
            let mut i = 0;
            while i < N {
                _mm256_storeu_si256(ptr.add(i).cast(), montgomery_mul8(_mm256_loadu_si256(ptr.add(i).cast()), ninv));
                i += 8;
            }
        }

        Poly {
            coeffs: f.coeffs,
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn ntt_mul(a: &NttPoly, b: &NttPoly) -> NttPoly {
        let mut r = NttPoly::default();
        // SAFETY: all eight lanes stay within the 256-element arrays.
        unsafe {
            let (ap, bp, rp) = (a.coeffs.as_ptr(), b.coeffs.as_ptr(), r.coeffs.as_mut_ptr());
            let mut i = 0;
            while i < N {
                _mm256_storeu_si256(
                    rp.add(i).cast(),
                    montgomery_mul8(_mm256_loadu_si256(ap.add(i).cast()), _mm256_loadu_si256(bp.add(i).cast())),
                );
                i += 8;
            }
        }
        r
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn ntt_mul_add(a: &NttPoly, b: &NttPoly, acc: &mut NttPoly) {
        // SAFETY: all eight lanes stay within the 256-element arrays.
        unsafe {
            let (ap, bp, rp) = (a.coeffs.as_ptr(), b.coeffs.as_ptr(), acc.coeffs.as_mut_ptr());
            let mut i = 0;
            while i < N {
                let product =
                    montgomery_mul8(_mm256_loadu_si256(ap.add(i).cast()), _mm256_loadu_si256(bp.add(i).cast()));
                let current = _mm256_loadu_si256(rp.add(i).cast());
                _mm256_storeu_si256(rp.add(i).cast(), add8(current, product));
                i += 8;
            }
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn ntt_mul_sub(a: &NttPoly, b: &NttPoly, acc: &mut NttPoly) {
        // SAFETY: all eight lanes stay within the 256-element arrays.
        unsafe {
            let (ap, bp, rp) = (a.coeffs.as_ptr(), b.coeffs.as_ptr(), acc.coeffs.as_mut_ptr());
            let mut i = 0;
            while i < N {
                let product =
                    montgomery_mul8(_mm256_loadu_si256(ap.add(i).cast()), _mm256_loadu_si256(bp.add(i).cast()));
                let current = _mm256_loadu_si256(rp.add(i).cast());
                _mm256_storeu_si256(rp.add(i).cast(), sub8(current, product));
                i += 8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use random::{Rng, RngExt, SeedableRng, rngs::ChaChaRng};

    use super::*;

    #[cfg(feature = "zeroize")]
    #[test]
    fn wipe_helpers_clear_buffers() {
        let mut bytes = [0xAAu8; 32];
        wipe(&mut bytes);
        assert_eq!(bytes, [0u8; 32]);

        let mut polys: [Poly; 2] = core::array::from_fn(|_| Poly::default());
        polys[0].coeffs[0] = 1;
        polys[1].coeffs[1] = 2;
        wipe_secrets!(polys);
        assert!(polys.iter().all(|p| p.coeffs.iter().all(|&c| c == 0)));
    }

    #[test]
    fn ntt_round_trip() {
        let mut shake = Shake128::new();
        for _ in 0..100 {
            let mut poly = Poly::default();
            for j in 0..N {
                let mut b = [0u8; 4];
                shake.squeeze(&mut b);
                let x = u32::from_le_bytes(b) % Q;
                poly.coeffs[j] = field_to_montgomery(x);
            }
            let fwd = ntt(&poly);
            let back = invntt(&fwd);
            for j in 0..N {
                assert_eq!(poly.coeffs[j], back.coeffs[j], "NTT round-trip failed at coeff {}", j);
            }
        }
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn power2round_consistency() {
        for x in 0u32..Q {
            let mr = field_to_montgomery(x);
            let (r1, r0) = power2round(mr);
            let recovered = (r1 as u32) << D;

            let expected_r0 = if x >= recovered {
                x - recovered
            } else {
                x.wrapping_sub(recovered)
            };

            assert!(
                expected_r0 < (1 << D) || expected_r0 >= Q - (1 << D) + 1,
                "power2round: r0 out of range at x={}, r1={}, r0_expected={}",
                x,
                r1,
                expected_r0
            );

            let got_r0 = field_from_montgomery(r0);
            assert!(
                got_r0 == expected_r0 || got_r0 == expected_r0.wrapping_add(Q) || got_r0 == expected_r0.wrapping_sub(Q),
                "power2round: r0 mismatch at x={}, r1={}, expected_r0={}, got_r0={}",
                x,
                r1,
                expected_r0,
                got_r0
            );
        }
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn highbits32_exhaustive() {
        for x in 0u32..Q {
            let h = highbits32(x);
            assert!(h < 16, "highbits32: h={} out of range at x={}", h, x);
            let (r1, _) = decompose32(field_to_montgomery(x));
            assert_eq!(h, r1, "highbits32 vs decompose32 r1 mismatch at x={}", x);
        }
    }

    #[test]
    #[cfg(not(debug_assertions))]
    fn highbits88_exhaustive() {
        for x in 0u32..Q {
            let h = highbits88(x);
            assert!(h < 44, "highbits88: h={} out of range at x={}", h, x);
            let (r1, _) = decompose88(field_to_montgomery(x));
            assert_eq!(h, r1, "highbits88 vs decompose88 r1 mismatch at x={}", x);
        }
    }

    #[test]
    fn make_hint32_correctness() {
        let mut shake = Shake128::new();
        for _ in 0..5000 {
            let mut b = [0u8; 12];
            shake.squeeze(&mut b);
            let ct0_val = u32::from_le_bytes(b[0..4].try_into().unwrap()) % Q;
            let w_val = u32::from_le_bytes(b[4..8].try_into().unwrap()) % Q;
            let cs2_val = u32::from_le_bytes(b[8..12].try_into().unwrap()) % Q;
            let ct0 = field_to_montgomery(ct0_val);
            let w = field_to_montgomery(w_val);
            let cs2 = field_to_montgomery(cs2_val);
            let h = make_hint32(ct0, w, cs2);
            assert!(h == 0 || h == 1, "make_hint32: hint not 0 or 1");
        }
    }

    #[test]
    fn make_hint88_correctness() {
        let mut shake = Shake128::new();
        for _ in 0..5000 {
            let mut b = [0u8; 12];
            shake.squeeze(&mut b);
            let ct0_val = u32::from_le_bytes(b[0..4].try_into().unwrap()) % Q;
            let w_val = u32::from_le_bytes(b[4..8].try_into().unwrap()) % Q;
            let cs2_val = u32::from_le_bytes(b[8..12].try_into().unwrap()) % Q;
            let ct0 = field_to_montgomery(ct0_val);
            let w = field_to_montgomery(w_val);
            let cs2 = field_to_montgomery(cs2_val);
            let h = make_hint88(ct0, w, cs2);
            assert!(h == 0 || h == 1, "make_hint88: hint not 0 or 1");
        }
    }

    #[test]
    fn pk_encode_decode_round_trip_65() {
        let mut t1 = [[0u16; N]; 6];
        let mut shake = Shake128::new();
        for row in t1.iter_mut() {
            for c in row.iter_mut() {
                let mut b = [0u8; 2];
                shake.squeeze(&mut b);
                *c = u16::from_le_bytes(b) & 0x3FF;
            }
        }
        let rho = [7u8; 32];
        let mut pk = [0u8; PARAMS_65.public_key_size];
        pk_encode::<6>(&rho, &t1, &mut pk);
        let (rho2, t1_2) = pk_decode::<6>(&PARAMS_65, &pk).unwrap();
        assert_eq!(rho, rho2);
        assert_eq!(t1, t1_2);
    }

    #[test]
    fn bitpack_unpack_round_trip_18() {
        let mut shake = Shake128::new();
        let mut z = Poly::default();
        let b = 1i32 << 17;
        for c in z.coeffs.iter_mut() {
            let mut buf = [0u8; 4];
            shake.squeeze(&mut buf);
            let v = (u32::from_le_bytes(buf) % (2 * b as u32)) as i32 - (b - 1);
            *c = field_to_montgomery(v.rem_euclid(Q as i32) as u32);
        }
        let mut out = [0u8; 18 * N / 8];
        bitpack_18(&z, &mut out);
        let back = bitunpack_18(&out);
        assert_eq!(z, back);
    }

    #[test]
    fn bitpack_unpack_round_trip_20() {
        let mut shake = Shake128::new();
        let mut z = Poly::default();
        let b = 1i32 << 19;
        for c in z.coeffs.iter_mut() {
            let mut buf = [0u8; 4];
            shake.squeeze(&mut buf);
            let v = (u32::from_le_bytes(buf) % (2 * b as u32)) as i32 - (b - 1);
            *c = field_to_montgomery(v.rem_euclid(Q as i32) as u32);
        }
        let mut out = [0u8; 20 * N / 8];
        bitpack_20(&z, &mut out);
        let back = bitunpack_20(&out);
        assert_eq!(z, back);
    }

    /// Naive FIPS 204 Algorithm 37/38/40 reference used to validate the
    /// fixed-point implementations. `x` is a canonical value in `[0, q)`.
    fn spec_decompose(x: i64, gamma2_den: i64) -> (i64, i64) {
        let q = Q as i64;
        let gamma2 = (q - 1) / gamma2_den;
        let two_gamma2 = 2 * gamma2;
        let mut r0 = x % two_gamma2;
        if r0 > gamma2 {
            r0 -= two_gamma2;
        }
        if r0 <= -gamma2 {
            r0 += two_gamma2;
        }
        if x - r0 == q - 1 {
            (0, r0 - 1)
        } else {
            ((x - r0) / two_gamma2, r0)
        }
    }

    fn spec_highbits(x: i64, gamma2_den: i64) -> i64 {
        spec_decompose(x, gamma2_den).0
    }

    fn spec_use_hint(h: i64, x: i64, gamma2_den: i64) -> i64 {
        let (r1, r0) = spec_decompose(x, gamma2_den);
        let m = gamma2_den / 2;
        if h == 1 {
            if r0 > 0 { (r1 + 1) % m } else { (r1 - 1 + m) % m }
        } else {
            r1
        }
    }

    fn check_field_ops(x: i64) {
        for den in [32i64, 88] {
            let (sr1, sr0) = spec_decompose(x, den);
            let (gr1, gr0) = if den == 32 {
                let (a, b) = decompose32(field_to_montgomery(x as u32));
                (a as i64, b as i64)
            } else {
                let (a, b) = decompose88(field_to_montgomery(x as u32));
                (a as i64, b as i64)
            };
            assert_eq!((gr1, gr0), (sr1, sr0), "decompose mismatch for x={x}, gamma2_den={den}");

            let gh = if den == 32 {
                highbits32(x as u32) as i64
            } else {
                highbits88(x as u32) as i64
            };
            assert_eq!(gh, spec_highbits(x, den), "highbits mismatch for x={x}, den={den}");

            for h in 0..2u8 {
                let gu = if den == 32 {
                    use_hint32(field_to_montgomery(x as u32), h) as i64
                } else {
                    use_hint88(field_to_montgomery(x as u32), h) as i64
                };
                assert_eq!(
                    gu,
                    spec_use_hint(h as i64, x, den),
                    "use_hint mismatch for x={x}, h={h}, den={den}"
                );
            }
        }
    }

    /// Exhaustively compares `decompose`, `highbits` and `use_hint` against a
    /// naive transcription of FIPS 204 over every field element. Slow
    /// (8.4M values x 2 gamma2 cases); run with `--ignored`.
    #[test]
    #[ignore = "exhaustive over all q field elements; run with --ignored"]
    fn decompose_highbits_use_hint_match_specification_exhaustive() {
        for x in 0..Q as i64 {
            check_field_ops(x);
        }
    }

    /// Fast randomized smoke test of the same equalities.
    #[test]
    fn decompose_highbits_use_hint_match_specification_sampled() {
        let mut shake = Shake128::new();
        shake.absorb(b"field-ops");
        for _ in 0..50_000 {
            let mut buf = [0u8; 4];
            shake.squeeze(&mut buf);
            let x = (u32::from_le_bytes(buf) % Q) as i64;
            check_field_ops(x);
        }
        // Exercise the interesting boundaries explicitly.
        for x in [
            0,
            1,
            Q as i64 - 1,
            Q as i64 / 2,
            (Q as i64 - 1) / 32,
            (Q as i64 - 1) / 88,
        ] {
            check_field_ops(x);
        }
    }

    /// Direct unit tests for the three FIPS 204 Algorithm 21 hint checks. The
    /// Wycheproof `verify` vectors cover these through the public API; these
    /// tests pin the decoder behaviour and its error paths.
    #[test]
    fn hint_decode_enforces_encoding_rules() {
        let params = &PARAMS_65; // omega = 55, k = 6
        let omega = params.omega;
        const K: usize = 6;

        let empty = [0u8; 61];
        assert!(hint_decode::<K>(params, &empty).is_ok());

        // Strictly increasing indices within a polynomial are accepted.
        // Counts must be non-decreasing, so every polynomial records the
        // running total.
        let mut ok = [0u8; 61];
        ok[0] = 3;
        ok[1] = 10;
        ok[2] = 200;
        for i in 0..K {
            ok[omega + i] = 3;
        }
        assert!(hint_decode::<K>(params, &ok).is_ok());

        // Duplicate index (CVE-2026-24850 class).
        let mut dup = [0u8; 61];
        dup[0] = 7;
        dup[1] = 7;
        for i in 0..K {
            dup[omega + i] = 2;
        }
        assert_eq!(hint_decode::<K>(params, &dup), Err(MlDsaError::InvalidSignature));

        // Decreasing index.
        let mut dec = [0u8; 61];
        dec[0] = 9;
        dec[1] = 4;
        for i in 0..K {
            dec[omega + i] = 2;
        }
        assert_eq!(hint_decode::<K>(params, &dec), Err(MlDsaError::InvalidSignature));

        // Count exceeds omega.
        let mut over = [0u8; 61];
        over[omega] = (omega + 1) as u8;
        assert_eq!(hint_decode::<K>(params, &over), Err(MlDsaError::InvalidSignature));

        // Non-monotone cumulative counts.
        let mut nonmono = [0u8; 61];
        nonmono[0] = 5;
        nonmono[omega] = 1;
        nonmono[omega + 1] = 0;
        assert_eq!(hint_decode::<K>(params, &nonmono), Err(MlDsaError::InvalidSignature));

        // Non-zero padding after the last hint.
        let mut pad = [0u8; 61];
        pad[0] = 5;
        pad[1] = 0xff;
        for i in 0..K {
            pad[omega + i] = 1;
        }
        assert_eq!(hint_decode::<K>(params, &pad), Err(MlDsaError::InvalidSignature));
    }

    fn random_poly(shake: &mut Shake128) -> Poly {
        let mut p = Poly::default();
        let mut buf = [0u8; 4];
        for c in p.coeffs.iter_mut() {
            shake.squeeze(&mut buf);
            *c = u32::from_le_bytes(buf) % Q;
        }
        p
    }

    /// The NEON NTT must be bit-identical to the scalar NTT for arbitrary
    /// inputs. On non-aarch64 targets both are the scalar implementation.
    #[test]
    fn ntt_matches_scalar() {
        let mut shake = Shake128::new();
        shake.absorb(b"mldsa-ntt-equivalence");
        for _ in 0..500 {
            let p = random_poly(&mut shake);
            let simd = ntt(&p);
            let scalar = ntt_scalar(&p);
            assert_eq!(simd.coeffs, scalar.coeffs, "NEON NTT differs from scalar");
        }
    }

    #[test]
    fn invntt_matches_scalar() {
        let mut shake = Shake128::new();
        shake.absorb(b"mldsa-invntt-equivalence");
        for _ in 0..500 {
            let p = random_poly(&mut shake);
            let n = NttPoly {
                coeffs: p.coeffs,
            };
            let simd = invntt(&n);
            let scalar = invntt_scalar(&n);
            assert_eq!(simd.coeffs, scalar.coeffs, "NEON inverse NTT differs from scalar");
        }
    }

    #[test]
    fn ntt_mul_matches_scalar() {
        let mut shake = Shake128::new();
        shake.absorb(b"mldsa-nttmul-equivalence");
        for _ in 0..500 {
            let a = NttPoly {
                coeffs: random_poly(&mut shake).coeffs,
            };
            let b = NttPoly {
                coeffs: random_poly(&mut shake).coeffs,
            };
            let simd = ntt_mul(&a, &b);
            let scalar = ntt_mul_scalar(&a, &b);
            assert_eq!(simd.coeffs, scalar.coeffs, "NEON ntt_mul differs from scalar");
        }
    }

    #[test]
    fn ntt_mul_add_sub_match_scalar() {
        let mut shake = Shake128::new();
        shake.absorb(b"mldsa-nttmul-add-sub-equivalence");
        for _ in 0..500 {
            let a = NttPoly {
                coeffs: random_poly(&mut shake).coeffs,
            };
            let b = NttPoly {
                coeffs: random_poly(&mut shake).coeffs,
            };
            let initial = NttPoly {
                coeffs: random_poly(&mut shake).coeffs,
            };

            let mut simd_add = initial.clone();
            ntt_mul_add(&a, &b, &mut simd_add);
            let mut scalar_add = initial.clone();
            ntt_mul_add_scalar(&a, &b, &mut scalar_add);
            assert_eq!(simd_add.coeffs, scalar_add.coeffs, "ntt_mul_add differs from scalar");

            let mut simd_sub = initial.clone();
            ntt_mul_sub(&a, &b, &mut simd_sub);
            let mut scalar_sub = initial;
            ntt_mul_sub_scalar(&a, &b, &mut scalar_sub);
            assert_eq!(simd_sub.coeffs, scalar_sub.coeffs, "ntt_mul_sub differs from scalar");
        }
    }

    #[test]
    fn batched_matrix_matches_scalar() {
        let rho = [0x5au8; 32];

        let mut a44: [[NttPoly; 4]; 4] = core::array::from_fn(|_| core::array::from_fn(|_| NttPoly::default()));
        compute_matrix_a_into::<4, 4>(&mut a44, &rho);
        let scalar44: [[NttPoly; 4]; 4] =
            core::array::from_fn(|r| core::array::from_fn(|s| sample_ntt(&rho, s as u8, r as u8)));
        assert_eq!(a44, scalar44);

        let mut a65: [[NttPoly; 5]; 6] = core::array::from_fn(|_| core::array::from_fn(|_| NttPoly::default()));
        compute_matrix_a_into::<6, 5>(&mut a65, &rho);
        let scalar65: [[NttPoly; 5]; 6] =
            core::array::from_fn(|r| core::array::from_fn(|s| sample_ntt(&rho, s as u8, r as u8)));
        assert_eq!(a65, scalar65);

        let mut a87: [[NttPoly; 7]; 8] = core::array::from_fn(|_| core::array::from_fn(|_| NttPoly::default()));
        compute_matrix_a_into::<8, 7>(&mut a87, &rho);
        let scalar87: [[NttPoly; 7]; 8] =
            core::array::from_fn(|r| core::array::from_fn(|s| sample_ntt(&rho, s as u8, r as u8)));
        assert_eq!(a87, scalar87);

        // Exercise a wider batch than the native aarch64 width. On x86_64 this
        // is the AVX2 path; on other targets it uses the scalar permutation.
        let mut wide44: [[NttPoly; 4]; 4] = core::array::from_fn(|_| core::array::from_fn(|_| NttPoly::default()));
        compute_matrix_a_batched_into::<4, 4, 4>(&mut wide44, &rho);
        assert_eq!(wide44, scalar44);

        let mut wide65: [[NttPoly; 5]; 6] = core::array::from_fn(|_| core::array::from_fn(|_| NttPoly::default()));
        compute_matrix_a_batched_into::<6, 5, 4>(&mut wide65, &rho);
        assert_eq!(wide65, scalar65);

        let mut wide87: [[NttPoly; 7]; 8] = core::array::from_fn(|_| core::array::from_fn(|_| NttPoly::default()));
        compute_matrix_a_batched_into::<8, 7, 4>(&mut wide87, &rho);
        assert_eq!(wide87, scalar87);
    }

    #[test]
    fn batched_expand_mask_matches_scalar() {
        fn check<const L: usize>(params: &MlDsaParams) {
            let nonce = [0xa5u8; 64];
            for kappa in [0usize, 1, 17, 5000] {
                let batched = expand_mask_batch::<L>(&nonce, kappa, params);
                for (i, poly) in batched.iter().enumerate() {
                    assert_eq!(
                        *poly,
                        expand_mask(&nonce, kappa + i, params),
                        "expand_mask mismatch at kappa={kappa}, index={i}"
                    );
                }

                let wide = expand_mask_batched::<L, 4>(&nonce, kappa, params);
                for (i, poly) in wide.iter().enumerate() {
                    assert_eq!(
                        *poly,
                        expand_mask(&nonce, kappa + i, params),
                        "wide expand_mask mismatch at kappa={kappa}, index={i}"
                    );
                }
            }
        }

        check::<4>(&PARAMS_44);
        check::<5>(&PARAMS_65);
        check::<7>(&PARAMS_87);
    }

    /// FIPS 204 Algorithm 8 step 13 / Algorithm 7 step 23 use `γ₁ − β`, not
    /// `2γ₁ − β` (a bug found in libcrux's verifier in 2026). Pin both sides
    /// of the boundary, including `γ₁` itself.
    #[test]
    fn coefficients_exceed_bound_uses_gamma1_minus_beta() {
        fn check(params: &MlDsaParams) {
            let bound = params.gamma1 - params.beta;
            let mut poly = Poly::default();

            assert!(!coefficients_exceed_bound(&poly, bound), "all-zero poly");

            // Exactly at the bound, positive and negative: rejected.
            poly.coeffs[0] = field_to_montgomery(bound);
            assert!(coefficients_exceed_bound(&poly, bound), "|z| = γ₁-β");
            poly.coeffs[0] = field_to_montgomery(Q - bound);
            assert!(coefficients_exceed_bound(&poly, bound), "|z| = -(γ₁-β)");

            // One below the bound: accepted.
            poly.coeffs[0] = field_to_montgomery(bound - 1);
            assert!(!coefficients_exceed_bound(&poly, bound), "|z| = γ₁-β-1");
            poly.coeffs[0] = field_to_montgomery(Q - (bound - 1));
            assert!(!coefficients_exceed_bound(&poly, bound), "|z| = -(γ₁-β-1)");

            // γ₁ itself must be rejected (the incorrect `2γ₁-β` bound accepts it).
            poly.coeffs[0] = field_to_montgomery(params.gamma1);
            assert!(coefficients_exceed_bound(&poly, bound), "|z| = γ₁");
        }

        check(&PARAMS_44);
        check(&PARAMS_65);
        check(&PARAMS_87);
    }

    ////////////////////////////////////////////////////////////////////////////////////////////////
    // SIMD kernel differential tests and key-material initialization
    ////////////////////////////////////////////////////////////////////////////////////////////////
    /// Fixed-seed seeded `ChaChaRng` generator. Deterministic so failures reproduce.
    fn poly_from_fn(mut f: impl FnMut(usize) -> u32) -> Poly {
        let mut p = Poly::default();
        for (i, c) in p.coeffs.iter_mut().enumerate() {
            let v = f(i);
            assert!(v < Q, "adversarial corpus must stay canonical (index {i}, value {v})");
            *c = v;
        }
        p
    }

    /// Adversarial and pseudo-random canonical polynomials (every coefficient in
    /// `[0, q)`), covering the all-zero / all-max / alternating / bit-pattern /
    /// around-q/2 boundary cases plus a fixed-seed random sweep.
    fn adversarial_polys() -> Vec<Poly> {
        let mut out = Vec::new();

        // Degenerate and extremal vectors.
        out.push(poly_from_fn(|_| 0));
        out.push(poly_from_fn(|_| 1));
        out.push(poly_from_fn(|_| Q - 1));
        out.push(poly_from_fn(|_| Q / 2));
        out.push(poly_from_fn(|_| Q / 2 + 1));
        out.push(poly_from_fn(|_| Q / 2 - 1));

        // Alternating patterns (exercise the 8-lane add/sub reduction paths).
        out.push(poly_from_fn(|i| if i % 2 == 0 { 0 } else { Q - 1 }));
        out.push(poly_from_fn(|i| if i % 2 == 0 { Q - 1 } else { 0 }));
        out.push(poly_from_fn(|i| if i % 2 == 0 { 1 } else { Q - 2 }));
        out.push(poly_from_fn(|i| if i % 2 == 0 { Q / 2 } else { Q / 2 + 1 }));
        out.push(poly_from_fn(|i| if i % 4 == 0 { Q - 1 } else { 0 }));
        out.push(poly_from_fn(|i| if i % 8 == 7 { Q - 1 } else { 1 }));

        // Monotone / strided / power-of-two patterns.
        out.push(poly_from_fn(|i| i as u32 % Q));
        out.push(poly_from_fn(|i| ((i as u32).wrapping_mul(7919)) % Q));
        out.push(poly_from_fn(|i| ((i as u32).wrapping_mul(1_000_003)) % Q));
        out.push(poly_from_fn(|i| 1u32 << (i % 23)));
        out.push(poly_from_fn(|i| Q - 1 - (i as u32 % 7)));
        out.push(poly_from_fn(|i| match i % 6 {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => Q - 1,
            4 => Q - 2,
            _ => Q / 2,
        }));

        // Single-nonzero spikes at each NTT stage boundary.
        for spike in [0usize, 1, 2, 3, 4, 7, 8, 63, 64, 127, 128, 129, 191, 254, 255] {
            out.push(poly_from_fn(|i| if i == spike { Q - 1 } else { 0 }));
        }

        // Montgomery-domain images of the interesting residues.
        for v in [0u32, 1, 2, Q - 1, Q - 2, Q / 2, Q / 2 + 1] {
            let m = field_to_montgomery(v);
            out.push(poly_from_fn(|_| m));
        }

        // Fixed-seed random sweep.
        let mut rng = ChaChaRng::seed_from_u64(0x0D15_EA5E_0BAD_F00D);
        for _ in 0..400 {
            out.push(poly_from_fn(|_| rng.random_range(0..Q)));
        }
        // Biased random sweep: small values and values near q.
        for _ in 0..100 {
            out.push(poly_from_fn(|_| match rng.next_u64() % 4 {
                0 => 0,
                1 => 1,
                2 => rng.random_range(0..Q) % 4,
                _ => Q - 1 - (rng.random_range(0..Q) % 4),
            }));
        }

        out
    }

    /// Runs every NTT kernel against its scalar reference over the adversarial
    /// corpus, checks the outputs stay canonical (`< q`, which is what makes the
    /// one-shot reduction in `field_reduce_once` valid), and checks the inverse
    /// transform round-trips exactly.
    fn check_kernels_against_scalar<E, I, M, A, S>(
        label: &str,
        ntt_fn: E,
        invntt_fn: I,
        mul_fn: M,
        mul_add_fn: A,
        mul_sub_fn: S,
    ) where
        E: Fn(&Poly) -> NttPoly,
        I: Fn(&NttPoly) -> Poly,
        M: Fn(&NttPoly, &NttPoly) -> NttPoly,
        A: Fn(&NttPoly, &NttPoly, &mut NttPoly),
        S: Fn(&NttPoly, &NttPoly, &mut NttPoly),
    {
        let polys = adversarial_polys();
        let mut transformed = Vec::with_capacity(polys.len());

        for (index, p) in polys.iter().enumerate() {
            let simd = ntt_fn(p);
            let scalar = ntt_scalar(p);
            assert_eq!(simd.coeffs, scalar.coeffs, "{label}: ntt mismatch on corpus poly {index}");
            assert!(
                simd.coeffs.iter().all(|&c| c < Q),
                "{label}: ntt output not canonical on corpus poly {index}"
            );

            let back = invntt_fn(&simd);
            let back_scalar = invntt_scalar(&scalar);
            assert_eq!(
                back.coeffs, back_scalar.coeffs,
                "{label}: invntt mismatch on corpus poly {index}"
            );
            assert!(
                back.coeffs.iter().all(|&c| c < Q),
                "{label}: invntt output not canonical on corpus poly {index}"
            );
            assert_eq!(
                back.coeffs, p.coeffs,
                "{label}: invntt(ntt(p)) is not the identity on corpus poly {index}"
            );

            transformed.push(scalar);
        }

        for (index, chunk) in transformed.chunks(4).enumerate() {
            let a = &chunk[0];
            let b = &chunk[chunk.len() - 1];

            let product = mul_fn(a, b);
            let product_scalar = ntt_mul_scalar(a, b);
            assert_eq!(product.coeffs, product_scalar.coeffs, "{label}: ntt_mul mismatch at {index}");
            assert!(product.coeffs.iter().all(|&c| c < Q), "{label}: ntt_mul output not canonical");

            // Accumulate across a full matrix row (k <= 8 terms) and check the
            // accumulator never leaves the canonical range.
            let mut acc = chunk[chunk.len() - 1].clone();
            let mut acc_scalar = acc.clone();
            for term in chunk.iter() {
                mul_add_fn(term, b, &mut acc);
                ntt_mul_add_scalar(term, b, &mut acc_scalar);
            }
            assert_eq!(acc.coeffs, acc_scalar.coeffs, "{label}: ntt_mul_add mismatch at {index}");
            assert!(
                acc.coeffs.iter().all(|&c| c < Q),
                "{label}: ntt_mul_add accumulator left the canonical range"
            );

            let mut acc = chunk[chunk.len() - 1].clone();
            let mut acc_scalar = acc.clone();
            for term in chunk.iter() {
                mul_sub_fn(term, b, &mut acc);
                ntt_mul_sub_scalar(term, b, &mut acc_scalar);
            }
            assert_eq!(acc.coeffs, acc_scalar.coeffs, "{label}: ntt_mul_sub mismatch at {index}");
            assert!(
                acc.coeffs.iter().all(|&c| c < Q),
                "{label}: ntt_mul_sub accumulator left the canonical range"
            );
        }
    }

    /// The dispatch-selected kernels must agree with the scalar reference. On
    /// x86-64 with AVX2 this exercises the AVX2 module; on aarch64 the NEON
    /// module; elsewhere both sides are the scalar implementation.
    #[test]
    fn dispatched_ntt_kernels_match_scalar_adversarial() {
        check_kernels_against_scalar("dispatched", ntt, invntt, ntt_mul, ntt_mul_add, ntt_mul_sub);
    }

    /// Force the NEON kernels on aarch64 instead of relying on dispatch.
    #[test]
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    fn neon_ntt_kernels_match_scalar_adversarial() {
        check_kernels_against_scalar(
            "neon",
            neon::ntt,
            neon::invntt,
            neon::ntt_mul,
            neon::ntt_mul_add,
            neon::ntt_mul_sub,
        );
    }

    /// Force the AVX2 kernels when the CPU supports them. Set `REQUIRE_AVX2=1`
    /// to turn a missing AVX2 CPU into a failure (used under emulation so the
    /// report can state that the AVX2 code actually ran).
    #[test]
    #[cfg(all(target_arch = "x86_64", feature = "std"))]
    fn avx2_ntt_kernels_match_scalar_adversarial() {
        if !std::arch::is_x86_feature_detected!("avx2") {
            if std::env::var_os("REQUIRE_AVX2").is_some() {
                panic!("REQUIRE_AVX2 is set but AVX2 is not detected");
            }
            eprintln!("avx2_ntt_kernels_match_scalar_adversarial: skipped, no AVX2 CPU");
            return;
        }

        check_kernels_against_scalar(
            "avx2",
            // SAFETY: AVX2 availability was checked above.
            |p| unsafe { avx2::ntt(p) },
            // SAFETY: AVX2 availability was checked above.
            |p| unsafe { avx2::invntt(p) },
            // SAFETY: AVX2 availability was checked above.
            |a, b| unsafe { avx2::ntt_mul(a, b) },
            // SAFETY: AVX2 availability was checked above.
            |a, b, acc| unsafe { avx2::ntt_mul_add(a, b, acc) },
            // SAFETY: AVX2 availability was checked above.
            |a, b, acc| unsafe { avx2::ntt_mul_sub(a, b, acc) },
        );
    }

    /// Exhaustively enumerate the (finite) loop index sets of the SIMD kernels
    /// and assert every vector access stays inside the 256-element coefficient
    /// arrays. `lanes` is 8 for AVX2 and 4 for NEON.
    #[test]
    fn simd_kernel_index_bounds_stay_within_n() {
        fn forward(lanes: usize) {
            let mut len = 128usize;
            while len >= 8 {
                let mut start = 0usize;
                while start < N {
                    let mut j = start;
                    while j < start + len {
                        assert!(j + lanes <= N, "forward load at {j} (+{lanes}) with len={len}");
                        assert!(j + len + lanes <= N, "forward load at {}+{len} (+{lanes}) with len={len}", j);
                        j += lanes;
                    }
                    start += 2 * len;
                }
                len /= 2;
            }
        }

        fn inverse(lanes: usize) {
            let mut len = 8usize;
            while len < N {
                let mut start = 0usize;
                while start < N {
                    let mut j = start;
                    while j < start + len {
                        assert!(j + lanes <= N, "inverse load at {j} (+{lanes}) with len={len}");
                        assert!(j + len + lanes <= N, "inverse load at {}+{len} (+{lanes}) with len={len}", j);
                        j += lanes;
                    }
                    start += 2 * len;
                }
                len *= 2;
            }

            // Final N^-1 scaling: i = 0, lanes, ..., N - lanes.
            let mut i = 0usize;
            while i < N {
                assert!(i + lanes <= N, "scaling load at {i} (+{lanes})");
                i += lanes;
            }
        }

        for lanes in [4usize, 8] {
            forward(lanes);
            inverse(lanes);
        }
    }

    /// `MlDsaKeyMaterial::new()` is a fully zeroed value and `init` overwrites
    /// every field, so a key can never sign with stale or partially
    /// initialized material.
    #[test]
    fn key_material_new_is_zeroed_and_init_overwrites_every_field() {
        type Km = MlDsaKeyMaterial<6, 5, 1952>;

        // All-zero bit pattern is the documented `new()` state.
        let zero = Km::new();
        assert_eq!(zero.seed(), &[0u8; SEED_SIZE]);
        assert_eq!(zero.public_key(), &[0u8; 1952]);
        assert!(zero.key_bytes.iter().all(|&b| b == 0));
        assert!(zero.tr.iter().all(|&b| b == 0));
        assert!(zero.a.iter().flatten().all(|p| p.coeffs.iter().all(|&c| c == 0)));
        assert!(zero.s1_hat.iter().all(|p| p.coeffs.iter().all(|&c| c == 0)));
        assert!(zero.s2_hat.iter().all(|p| p.coeffs.iter().all(|&c| c == 0)));
        assert!(zero.t0_hat.iter().all(|p| p.coeffs.iter().all(|&c| c == 0)));

        // Poison every field, then re-initialize. If `init` skipped any field the
        // resulting key would differ from a freshly expanded one.
        let mut poisoned = Km::new();
        poisoned.seed = [0xFF; SEED_SIZE];
        poisoned.key_bytes = [0xFF; 32];
        poisoned.pk = [0xFF; 1952];
        poisoned.tr = [0xFF; 64];
        poisoned.a = core::array::from_fn(|_| {
            core::array::from_fn(|_| NttPoly {
                coeffs: [Q - 1; N],
            })
        });
        poisoned.s1_hat = core::array::from_fn(|_| NttPoly {
            coeffs: [Q - 1; N],
        });
        poisoned.s2_hat = core::array::from_fn(|_| NttPoly {
            coeffs: [Q - 1; N],
        });
        poisoned.t0_hat = core::array::from_fn(|_| NttPoly {
            coeffs: [Q - 1; N],
        });

        let seed = [0x5Au8; SEED_SIZE];
        poisoned.init(&PARAMS_65, &seed);
        let fresh = Km::from_seed(&PARAMS_65, &seed);

        assert_eq!(poisoned.seed, fresh.seed, "init must overwrite the seed");
        assert_eq!(poisoned.key_bytes, fresh.key_bytes, "init must overwrite key_bytes");
        assert_eq!(poisoned.pk, fresh.pk, "init must overwrite the public key");
        assert_eq!(poisoned.tr, fresh.tr, "init must overwrite tr");
        assert_eq!(poisoned.a, fresh.a, "init must overwrite the matrix A");
        assert_eq!(poisoned.s1_hat, fresh.s1_hat, "init must overwrite s1_hat");
        assert_eq!(poisoned.s2_hat, fresh.s2_hat, "init must overwrite s2_hat");
        assert_eq!(poisoned.t0_hat, fresh.t0_hat, "init must overwrite t0_hat");

        let rnd = [0x11u8; 32];
        let mut sig_poisoned = [0u8; PARAMS_65.signature_size];
        let mut sig_fresh = [0u8; PARAMS_65.signature_size];
        poisoned
            .sign_derand_into(&PARAMS_65, b"poison check", b"ctx", &rnd, &mut sig_poisoned)
            .unwrap();
        fresh
            .sign_derand_into(&PARAMS_65, b"poison check", b"ctx", &rnd, &mut sig_fresh)
            .unwrap();
        assert_eq!(
            sig_poisoned, sig_fresh,
            "a re-initialized key must sign exactly like a fresh key"
        );
    }

    /// The randomized constructor must store the seed it used and produce the
    /// same key as `from_seed` with that seed, even when the destination held
    /// unrelated bytes.
    #[test]
    #[cfg(feature = "random")]
    fn key_material_generate_overwrites_poisoned_state() {
        type Km = MlDsaKeyMaterial<4, 4, 1312>;

        let mut generated = Km::new();
        generated.key_bytes = [0xFF; 32];
        generated.a = core::array::from_fn(|_| {
            core::array::from_fn(|_| NttPoly {
                coeffs: [Q - 1; N],
            })
        });
        generated.s1_hat = core::array::from_fn(|_| NttPoly {
            coeffs: [Q - 1; N],
        });
        generated.t0_hat = core::array::from_fn(|_| NttPoly {
            coeffs: [Q - 1; N],
        });

        let seed = generated.generate(&PARAMS_44).unwrap();
        let fresh = Km::from_seed(&PARAMS_44, &seed);

        assert_eq!(generated.pk, fresh.pk);
        assert_eq!(generated.key_bytes, fresh.key_bytes);
        assert_eq!(generated.a, fresh.a);
        assert_eq!(generated.s1_hat, fresh.s1_hat);
        assert_eq!(generated.s2_hat, fresh.s2_hat);
        assert_eq!(generated.t0_hat, fresh.t0_hat);
    }

    /// The hint decoder checks the *current* cumulative count on every row.
    /// Checking the previous row (the libcrux bug) would let the last row
    /// exceed ω; pin that specific case for every parameter set.
    #[test]
    fn hint_decode_rejects_last_row_overflow() {
        fn check<const K: usize>(params: &MlDsaParams) {
            let omega = params.omega;
            let mut sig = [0u8; 128];
            let sig = &mut sig[..omega + K];

            // A valid single hint in the first polynomial, and a cumulative
            // count of 1 for every row.
            sig[0] = 1;
            for i in 0..K {
                sig[omega + i] = 1;
            }

            // Only the last row's count is out of range.
            sig[omega + K - 1] = (omega + 1) as u8;

            assert_eq!(hint_decode::<K>(params, sig), Err(MlDsaError::InvalidSignature));
        }

        check::<4>(&PARAMS_44);
        check::<6>(&PARAMS_65);
        check::<8>(&PARAMS_87);
    }
}
