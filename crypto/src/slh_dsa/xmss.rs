//! XMSS (FIPS 205 Section 7).

use super::{
    Address, MAX_HP, MAX_WOTS_LEN,
    hashes::HashSuite,
    wipe,
    wots::{wots_len, wots_pk_from_sig, wots_pk_gen, wots_sign},
};

/// FIPS 205 Algorithm 9: `xmss_node`.
///
/// This uses the iterative treehash form: `node_index` is the index at
/// `height`, and leaves are processed left to right with a stack of at most
/// `height + 1` nodes.
pub(crate) fn xmss_node<const N: usize, const M: usize, const HP: usize, H: HashSuite<N, M>>(
    hash: &H,
    sk_seed: &[u8; N],
    node_index: u32,
    height: u32,
    adrs: &Address,
) -> [u8; N] {
    debug_assert!(height <= HP as u32);

    let leaves = 1u32 << height;
    let mut stack = [[0u8; N]; MAX_HP + 1];
    let mut stack_len: isize = -1;
    let start = node_index << height;

    let mut pk = [[0u8; N]; MAX_WOTS_LEN];
    let len = wots_len(N);

    for j in 0..leaves {
        let index = start + j;
        let mut leaf_adrs = *adrs;
        leaf_adrs.set_key_pair(index);
        let root = wots_pk_gen(hash, sk_seed, &leaf_adrs, &mut pk[..len]);

        stack_len += 1;
        stack[stack_len as usize] = root;

        let mut k = 0u32;
        while ((j >> k) & 1) == 1 {
            let mut tree_adrs = *adrs;
            tree_adrs.set_type_and_clear(Address::TREE);
            tree_adrs.set_tree_height(k + 1);
            tree_adrs.set_tree_index(index >> (k + 1));

            let right = stack[stack_len as usize];
            stack_len -= 1;
            let left = stack[stack_len as usize];
            stack[stack_len as usize] = hash.h(&tree_adrs, &left, &right);
            k += 1;
        }
    }

    debug_assert_eq!(stack_len, 0);
    let root = stack[0];

    for node in &mut pk[..len] {
        wipe(node);
    }
    for node in &mut stack {
        wipe(node);
    }

    return root;
}

/// FIPS 205 Algorithm 10: `xmss_sign`.
pub(crate) fn xmss_sign<const N: usize, const M: usize, const HP: usize, H: HashSuite<N, M>>(
    hash: &H,
    m: &[u8; N],
    sk_seed: &[u8; N],
    idx: u32,
    adrs: &Address,
    wots_sig: &mut [[u8; N]],
    auth: &mut [[u8; N]],
) {
    debug_assert_eq!(wots_sig.len(), wots_len(N));
    debug_assert_eq!(auth.len(), HP);

    let mut wots_adrs = *adrs;
    wots_adrs.set_type_and_clear_preserve_key_pair(Address::WOTS_HASH);
    wots_adrs.set_key_pair(idx);
    wots_sign(hash, m, sk_seed, &wots_adrs, wots_sig);

    for (j, node) in auth.iter_mut().enumerate() {
        let sibling = (idx >> j) ^ 1;
        *node = xmss_node::<N, M, HP, H>(hash, sk_seed, sibling, j as u32, adrs);
    }
}

/// FIPS 205 Algorithm 11: `xmss_PKFromSig`.
pub(crate) fn xmss_pk_from_sig<const N: usize, const M: usize, const HP: usize, H: HashSuite<N, M>>(
    hash: &H,
    idx: u32,
    wots_sig: &[[u8; N]],
    auth: &[[u8; N]],
    m: &[u8; N],
    adrs: &Address,
) -> [u8; N] {
    debug_assert_eq!(wots_sig.len(), wots_len(N));
    debug_assert_eq!(auth.len(), HP);

    let mut wots_adrs = *adrs;
    wots_adrs.set_type_and_clear_preserve_key_pair(Address::WOTS_HASH);
    wots_adrs.set_key_pair(idx);
    let mut node = wots_pk_from_sig(hash, wots_sig, m, &wots_adrs);

    let mut tree_adrs = *adrs;
    tree_adrs.set_type_and_clear(Address::TREE);
    for (j, auth_node) in auth.iter().enumerate() {
        tree_adrs.set_tree_height(j as u32 + 1);
        tree_adrs.set_tree_index(idx >> (j + 1));
        node = if ((idx >> j) & 1) == 0 {
            hash.h(&tree_adrs, &node, auth_node)
        } else {
            hash.h(&tree_adrs, auth_node, &node)
        };
    }

    return node;
}
