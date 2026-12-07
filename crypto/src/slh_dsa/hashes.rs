//! The seven hash functions of FIPS 205 Section 11.

use super::{Address, SlhDsaError};

/// The message input to `PRF_msg` and `H_msg`.
///
/// For pure SLH-DSA this is `0x00 || len(ctx) || ctx || M`. Keeping the parts
/// separate lets the hashers absorb them without concatenating or allocating.
#[derive(Clone, Copy)]
pub(crate) struct MessageParts<'a> {
    prefix: Option<[u8; 2]>,
    ctx: &'a [u8],
    message: &'a [u8],
}

impl<'a> MessageParts<'a> {
    pub(crate) fn pure(message: &'a [u8], ctx: &'a [u8]) -> Result<Self, SlhDsaError> {
        let ctx_len = u8::try_from(ctx.len()).map_err(|_| SlhDsaError::ContextTooLong)?;
        return Ok(Self {
            prefix: Some([0x00, ctx_len]),
            ctx,
            message,
        });
    }

    /// The FIPS 205 internal interface: the message is hashed directly, with
    /// no `0x00 || len(ctx) || ctx` domain separation. Only used by KATs.
    #[cfg(test)]
    pub(crate) fn raw(message: &'a [u8]) -> Self {
        return Self {
            prefix: None,
            ctx: &[],
            message,
        };
    }

    #[inline]
    pub(crate) fn for_each(&self, mut f: impl FnMut(&[u8])) {
        if let Some(prefix) = &self.prefix {
            f(prefix);
            if !self.ctx.is_empty() {
                f(self.ctx);
            }
        }
        f(self.message);
    }
}

/// The hash functions parameterized by `(n, m)` and the SHA-2/SHAKE choice.
pub(crate) trait HashSuite<const N: usize, const M: usize> {
    /// Creates the suite and caches any `PK.seed`-dependent state.
    fn new(pk_seed: &[u8; N]) -> Self;

    /// `F(PK.seed, ADRS, M) = Trunc_n(H(PK.seed || ADRS || M))`.
    fn f(&self, adrs: &Address, m: &[u8; N]) -> [u8; N];

    /// `H(PK.seed, ADRS, M) = Trunc_n(H(PK.seed || ADRS || M))`.
    fn h(&self, adrs: &Address, m1: &[u8; N], m2: &[u8; N]) -> [u8; N];

    /// `T_l(PK.seed, ADRS, M) = Trunc_n(H(PK.seed || ADRS || M))` where `M`
    /// is the concatenation of `nodes`.
    fn t(&self, adrs: &Address, nodes: &[[u8; N]]) -> [u8; N];

    /// `PRF(PK.seed, SK.seed, ADRS)`.
    fn prf(&self, sk_seed: &[u8; N], adrs: &Address) -> [u8; N];

    /// `PRF_msg(SK.prf, opt_rand, M)`.
    fn prf_msg(sk_prf: &[u8; N], opt_rand: &[u8; N], message: &MessageParts<'_>) -> [u8; N];

    /// `H_msg(R, PK.seed, PK.root, M)`.
    fn h_msg(r: &[u8; N], pk_seed: &[u8; N], pk_root: &[u8; N], message: &MessageParts<'_>) -> [u8; M];
}
