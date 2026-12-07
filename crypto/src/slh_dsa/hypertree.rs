//! Hypertree signing and verification (FIPS 205 Section 7.3).

use constant_time_eq::constant_time_eq;

use super::{
    Address,
    hashes::HashSuite,
    wots::wots_len,
    xmss::{xmss_pk_from_sig, xmss_sign},
};

#[inline]
fn leaf_mask(hp: usize) -> u64 {
    return (1u64 << hp) - 1;
}

/// FIPS 205 Algorithm 12: `ht_sign`.
///
/// `sig_out` must have length `d * (wots_len(n) + h')`.
pub(crate) fn ht_sign<const N: usize, const M: usize, const HP: usize, const D: usize, H: HashSuite<N, M>>(
    hash: &H,
    m: &[u8; N],
    sk_seed: &[u8; N],
    mut idx_tree: u64,
    mut idx_leaf: u32,
    sig_out: &mut [[u8; N]],
) {
    let xmss_len = wots_len(N) + HP;
    debug_assert_eq!(sig_out.len(), D * xmss_len);

    let mut adrs = Address::new();
    adrs.set_tree(idx_tree);

    let mut current = *m;
    for layer in 0..D {
        let block = &mut sig_out[layer * xmss_len..(layer + 1) * xmss_len];
        let (wots_sig, auth) = block.split_at_mut(wots_len(N));

        xmss_sign::<N, M, HP, H>(hash, &current, sk_seed, idx_leaf, &adrs, wots_sig, auth);

        if layer + 1 < D {
            let root = xmss_pk_from_sig::<N, M, HP, H>(hash, idx_leaf, wots_sig, auth, &current, &adrs);
            idx_leaf = (idx_tree & leaf_mask(HP)) as u32;
            idx_tree >>= HP;
            adrs.set_layer(layer as u32 + 1);
            adrs.set_tree(idx_tree);
            current = root;
        }
    }
}

/// FIPS 205 Algorithm 13: `ht_verify`.
///
/// `sig` must have length `d * (wots_len(n) + h')`.
pub(crate) fn ht_verify<const N: usize, const M: usize, const HP: usize, const D: usize, H: HashSuite<N, M>>(
    hash: &H,
    m: &[u8; N],
    sig: &[[u8; N]],
    mut idx_tree: u64,
    mut idx_leaf: u32,
    pk_root: &[u8; N],
) -> bool {
    let xmss_len = wots_len(N) + HP;
    debug_assert_eq!(sig.len(), D * xmss_len);

    let mut adrs = Address::new();
    adrs.set_tree(idx_tree);

    let mut current = *m;
    for layer in 0..D {
        let block = &sig[layer * xmss_len..(layer + 1) * xmss_len];
        let (wots_sig, auth) = block.split_at(wots_len(N));

        let root = xmss_pk_from_sig::<N, M, HP, H>(hash, idx_leaf, wots_sig, auth, &current, &adrs);
        if layer + 1 == D {
            return constant_time_eq(&root, pk_root);
        }

        idx_leaf = (idx_tree & leaf_mask(HP)) as u32;
        idx_tree >>= HP;
        adrs.set_layer(layer as u32 + 1);
        adrs.set_tree(idx_tree);
        current = root;
    }

    return false;
}
