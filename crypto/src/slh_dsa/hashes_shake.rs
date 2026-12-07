//! SLH-DSA hash functions instantiated with SHAKE256 (FIPS 205 Section 11.1).

use super::{Address, MAX_M, MAX_N, MessageParts, hashes::HashSuite};
use crate::{Xof, sha3::Shake256};

/// SHAKE256 is used for every component function, regardless of the `128`,
/// `192` or `256` name in the parameter set.
pub(crate) struct ShakeHash<const N: usize, const M: usize> {
    prefix: Shake256,
}

impl<const N: usize, const M: usize> HashSuite<N, M> for ShakeHash<N, M> {
    fn new(pk_seed: &[u8; N]) -> Self {
        debug_assert!(N <= MAX_N && M <= MAX_M);
        let mut prefix = Shake256::new();
        prefix.absorb(pk_seed);
        return Self {
            prefix,
        };
    }

    fn f(&self, adrs: &Address, m: &[u8; N]) -> [u8; N] {
        let mut hasher = self.prefix.clone();
        hasher.absorb(adrs.as_bytes());
        hasher.absorb(m);
        let mut out = [0u8; N];
        hasher.squeeze(&mut out);
        return out;
    }

    fn h(&self, adrs: &Address, m1: &[u8; N], m2: &[u8; N]) -> [u8; N] {
        let mut hasher = self.prefix.clone();
        hasher.absorb(adrs.as_bytes());
        hasher.absorb(m1);
        hasher.absorb(m2);
        let mut out = [0u8; N];
        hasher.squeeze(&mut out);
        return out;
    }

    fn t(&self, adrs: &Address, nodes: &[[u8; N]]) -> [u8; N] {
        let mut hasher = self.prefix.clone();
        hasher.absorb(adrs.as_bytes());
        for node in nodes {
            hasher.absorb(node);
        }
        let mut out = [0u8; N];
        hasher.squeeze(&mut out);
        return out;
    }

    fn prf(&self, sk_seed: &[u8; N], adrs: &Address) -> [u8; N] {
        let mut hasher = self.prefix.clone();
        hasher.absorb(adrs.as_bytes());
        hasher.absorb(sk_seed);
        let mut out = [0u8; N];
        hasher.squeeze(&mut out);
        return out;
    }

    fn prf_msg(sk_prf: &[u8; N], opt_rand: &[u8; N], message: &MessageParts<'_>) -> [u8; N] {
        let mut hasher = Shake256::new();
        hasher.absorb(sk_prf);
        hasher.absorb(opt_rand);
        message.for_each(|part| hasher.absorb(part));
        let mut out = [0u8; N];
        hasher.squeeze(&mut out);
        return out;
    }

    fn h_msg(r: &[u8; N], pk_seed: &[u8; N], pk_root: &[u8; N], message: &MessageParts<'_>) -> [u8; M] {
        let mut hasher = Shake256::new();
        hasher.absorb(r);
        hasher.absorb(pk_seed);
        hasher.absorb(pk_root);
        message.for_each(|part| hasher.absorb(part));
        let mut out = [0u8; M];
        hasher.squeeze(&mut out);
        return out;
    }
}
