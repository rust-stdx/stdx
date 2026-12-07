//! FORS (FIPS 205 Section 6).

use super::{Address, MAX_A, MAX_K, hashes::HashSuite, wipe, wots::base_2b};

/// FIPS 205 Algorithm 14: `fors_SKgen`.
pub(crate) fn fors_sk_gen<const N: usize, const M: usize, H: HashSuite<N, M>>(
    hash: &H,
    sk_seed: &[u8; N],
    adrs: &Address,
    idx: u32,
) -> [u8; N] {
    let mut prf_adrs = *adrs;
    prf_adrs.set_type_and_clear_preserve_key_pair(Address::FORS_PRF);
    prf_adrs.set_tree_index(idx);
    return hash.prf(sk_seed, &prf_adrs);
}

/// FIPS 205 Algorithm 15: `fors_node`.
///
/// `i` is the node index at height `z` in the forest-wide indexing space.
fn fors_node<const N: usize, const M: usize, H: HashSuite<N, M>>(
    hash: &H,
    sk_seed: &[u8; N],
    adrs: &Address,
    i: u32,
    z: u32,
) -> [u8; N] {
    if z == 0 {
        let mut leaf_adrs = *adrs;
        leaf_adrs.set_tree_height(0);
        leaf_adrs.set_tree_index(i);
        let mut sk = fors_sk_gen(hash, sk_seed, adrs, i);
        let node = hash.f(&leaf_adrs, &sk);
        wipe(&mut sk);
        return node;
    }

    let left = fors_node(hash, sk_seed, adrs, 2 * i, z - 1);
    let right = fors_node(hash, sk_seed, adrs, 2 * i + 1, z - 1);
    let mut node_adrs = *adrs;
    node_adrs.set_tree_height(z);
    node_adrs.set_tree_index(i);
    return hash.h(&node_adrs, &left, &right);
}

/// FIPS 205 Algorithm 16: `fors_sign`.
///
/// `adrs` must be a `FORS_TREE` address with the tree address and key pair
/// address set. `sig_out` must have length `k * (a + 1)`.
pub(crate) fn fors_sign<const N: usize, const M: usize, H: HashSuite<N, M>>(
    hash: &H,
    md: &[u8],
    sk_seed: &[u8; N],
    adrs: &Address,
    sig_out: &mut [[u8; N]],
    k: usize,
    a: usize,
) -> [u8; N] {
    debug_assert!(a <= MAX_A && k <= MAX_K);
    debug_assert_eq!(sig_out.len(), k * (a + 1));

    let mut indices = [0u32; MAX_K];
    base_2b(&mut indices[..k], md, a);

    for i in 0..k {
        let tree = i as u32;
        let local = indices[i];
        let leaf = (tree << a) | local;
        sig_out[i * (a + 1)] = fors_sk_gen(hash, sk_seed, adrs, leaf);

        for j in 0..a {
            let sibling = (local >> j) ^ 1;
            let sibling_node = (tree << (a - j)) + sibling;
            sig_out[i * (a + 1) + 1 + j] = fors_node(hash, sk_seed, adrs, sibling_node, j as u32);
        }
    }

    return fors_pk_from_sig(hash, sig_out, md, adrs, k, a);
}

/// FIPS 205 Algorithm 17: `fors_PKFromSig`.
pub(crate) fn fors_pk_from_sig<const N: usize, const M: usize, H: HashSuite<N, M>>(
    hash: &H,
    sig: &[[u8; N]],
    md: &[u8],
    adrs: &Address,
    k: usize,
    a: usize,
) -> [u8; N] {
    debug_assert!(a <= MAX_A && k <= MAX_K);
    debug_assert_eq!(sig.len(), k * (a + 1));

    let mut indices = [0u32; MAX_K];
    base_2b(&mut indices[..k], md, a);

    let mut roots = [[0u8; N]; MAX_K];
    for i in 0..k {
        let tree = i as u32;
        let local = indices[i];
        let leaf = (tree << a) | local;

        let mut node_adrs = *adrs;
        node_adrs.set_tree_height(0);
        node_adrs.set_tree_index(leaf);
        let mut node = hash.f(&node_adrs, &sig[i * (a + 1)]);

        for j in 0..a {
            node_adrs.set_tree_height(j as u32 + 1);
            node_adrs.set_tree_index(leaf >> (j + 1));
            let auth = &sig[i * (a + 1) + 1 + j];
            node = if ((local >> j) & 1) == 0 {
                hash.h(&node_adrs, &node, auth)
            } else {
                hash.h(&node_adrs, auth, &node)
            };
        }
        roots[i] = node;
    }

    let mut pk_adrs = *adrs;
    pk_adrs.set_type_and_clear_preserve_key_pair(Address::FORS_ROOTS);
    let root = hash.t(&pk_adrs, &roots[..k]);

    for root in &mut roots[..k] {
        wipe(root);
    }
    return root;
}
