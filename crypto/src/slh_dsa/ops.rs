//! Shared SLH-DSA key generation, signing and verification.

use super::{
    Address, MAX_D,
    fors::{fors_pk_from_sig, fors_sign},
    hashes::{HashSuite, MessageParts},
    hypertree::{ht_sign, ht_verify},
    wots::wots_len,
    xmss::xmss_node,
};

#[inline]
fn as_array<const N: usize>(bytes: &[u8]) -> &[u8; N] {
    return bytes.try_into().expect("internal SLH-DSA length");
}

#[inline]
fn mask(bits: usize) -> u64 {
    if bits >= 64 {
        return u64::MAX;
    }
    return (1u64 << bits) - 1;
}

#[inline]
fn to_int(bytes: &[u8]) -> u64 {
    let mut value = 0u64;
    for &byte in bytes {
        value = (value << 8) | u64::from(byte);
    }
    return value;
}

/// Splits the `H_msg` digest into the FORS message and the hypertree indices.
fn split_digest<const M: usize, const HP: usize, const D: usize, const A: usize, const K: usize>(
    digest: &[u8; M],
) -> (usize, u64, u32) {
    let md_len = (K * A).div_ceil(8);
    let tree_bits = HP * D - HP;
    let tree_len = tree_bits.div_ceil(8);
    let leaf_len = HP.div_ceil(8);
    debug_assert_eq!(md_len + tree_len + leaf_len, M);

    let idx_tree = to_int(&digest[md_len..md_len + tree_len]) & mask(tree_bits);
    let idx_leaf = (to_int(&digest[md_len + tree_len..]) as u32) & ((1u32 << HP) - 1);
    return (md_len, idx_tree, idx_leaf);
}

/// FIPS 205 Algorithm 18: `slh_keygen_internal`.
///
/// Writes the `4n`-byte secret key `SK.seed || SK.prf || PK.seed || PK.root`
/// to `sk_out`.
pub(crate) fn keygen<const N: usize, const M: usize, const HP: usize, const D: usize, H: HashSuite<N, M>>(
    sk_seed: &[u8; N],
    sk_prf: &[u8; N],
    pk_seed: &[u8; N],
    sk_out: &mut [u8],
) {
    debug_assert!(D <= MAX_D);
    debug_assert_eq!(sk_out.len(), 4 * N);

    let hash = H::new(pk_seed);
    let mut adrs = Address::new();
    adrs.set_layer(D as u32 - 1);
    let root = xmss_node::<N, M, HP, H>(&hash, sk_seed, 0, HP as u32, &adrs);

    sk_out[..N].copy_from_slice(sk_seed);
    sk_out[N..2 * N].copy_from_slice(sk_prf);
    sk_out[2 * N..3 * N].copy_from_slice(pk_seed);
    sk_out[3 * N..4 * N].copy_from_slice(&root);
}

/// FIPS 205 Algorithm 19: `slh_sign_internal`.
pub(crate) fn sign<
    const N: usize,
    const M: usize,
    const HP: usize,
    const D: usize,
    const A: usize,
    const K: usize,
    H: HashSuite<N, M>,
>(
    sk: &[u8],
    message: &MessageParts<'_>,
    opt_rand: &[u8; N],
    sig_out: &mut [u8],
) {
    debug_assert!(D <= MAX_D);
    debug_assert_eq!(sk.len(), 4 * N);

    let sk_seed = as_array::<N>(&sk[..N]);
    let sk_prf = as_array::<N>(&sk[N..2 * N]);
    let pk_seed = as_array::<N>(&sk[2 * N..3 * N]);
    let pk_root = as_array::<N>(&sk[3 * N..4 * N]);

    let hash = H::new(pk_seed);
    let r = H::prf_msg(sk_prf, opt_rand, message);
    let digest = H::h_msg(&r, pk_seed, pk_root, message);
    let (md_len, idx_tree, idx_leaf) = split_digest::<M, HP, D, A, K>(&digest);
    let md = &digest[..md_len];

    let mut adrs = Address::new();
    adrs.set_tree(idx_tree);
    adrs.set_type_and_clear(Address::FORS_TREE);
    adrs.set_key_pair(idx_leaf);

    let fors_nodes = K * (A + 1);
    let ht_nodes = D * (wots_len(N) + HP);
    debug_assert_eq!(sig_out.len(), (1 + fors_nodes + ht_nodes) * N);

    sig_out[..N].copy_from_slice(&r);

    let rest = &mut sig_out[N..];
    let (fors_bytes, ht_bytes) = rest.split_at_mut(fors_nodes * N);
    let fors_sig = fors_bytes.as_chunks_mut::<N>().0;
    let ht_sig = ht_bytes.as_chunks_mut::<N>().0;

    let pk_fors = fors_sign(&hash, md, sk_seed, &adrs, fors_sig, K, A);
    ht_sign::<N, M, HP, D, H>(&hash, &pk_fors, sk_seed, idx_tree, idx_leaf, ht_sig);
}

/// FIPS 205 Algorithm 20: `slh_verify_internal`.
pub(crate) fn verify<
    const N: usize,
    const M: usize,
    const HP: usize,
    const D: usize,
    const A: usize,
    const K: usize,
    H: HashSuite<N, M>,
>(
    pk: &[u8],
    message: &MessageParts<'_>,
    signature: &[u8],
) -> bool {
    debug_assert_eq!(pk.len(), 2 * N);

    let fors_nodes = K * (A + 1);
    let ht_nodes = D * (wots_len(N) + HP);
    if signature.len() != (1 + fors_nodes + ht_nodes) * N {
        return false;
    }

    let pk_seed = as_array::<N>(&pk[..N]);
    let pk_root = as_array::<N>(&pk[N..2 * N]);

    let r = as_array::<N>(&signature[..N]);
    let hash = H::new(pk_seed);
    let digest = H::h_msg(r, pk_seed, pk_root, message);
    let (md_len, idx_tree, idx_leaf) = split_digest::<M, HP, D, A, K>(&digest);
    let md = &digest[..md_len];

    let mut adrs = Address::new();
    adrs.set_tree(idx_tree);
    adrs.set_type_and_clear(Address::FORS_TREE);
    adrs.set_key_pair(idx_leaf);

    let rest = &signature[N..];
    let (fors_bytes, ht_bytes) = rest.split_at(fors_nodes * N);
    let fors_sig = fors_bytes.as_chunks::<N>().0;
    let ht_sig = ht_bytes.as_chunks::<N>().0;

    let pk_fors = fors_pk_from_sig(&hash, fors_sig, md, &adrs, K, A);
    return ht_verify::<N, M, HP, D, H>(&hash, &pk_fors, ht_sig, idx_tree, idx_leaf, pk_root);
}
