//! WOTS+ (FIPS 205 Section 5).

use super::{Address, MAX_WOTS_LEN, hashes::HashSuite, wipe};

pub(crate) const LOG_W: u32 = 4;
pub(crate) const W: u32 = 1 << LOG_W;

#[inline]
pub(crate) fn wots_len(n: usize) -> usize {
    return 2 * n + 3;
}

/// FIPS 205 Algorithm 3: `base_2b`.
///
/// Fills `out` with `out.len()` base-`2^b` digits, most significant first.
/// The caller guarantees that `x` has enough bytes.
pub(crate) fn base_2b(out: &mut [u32], x: &[u8], b: usize) {
    debug_assert!(b > 0 && b <= 16);
    debug_assert!(out.len() * b <= x.len() * 8);

    let mask = (1u32 << b) - 1;
    let mut bits = 0usize;
    let mut total = 0u32;
    let mut index = 0usize;
    for digit in out.iter_mut() {
        while bits < b {
            total = (total << 8) | u32::from(x[index]);
            index += 1;
            bits += 8;
        }
        bits -= b;
        *digit = (total >> bits) & mask;
        total &= (1u32 << bits) - 1;
    }
}

/// Computes the WOTS+ message digits and checksum.
///
/// `out` must have length `wots_len(n)`.
pub(crate) fn wots_digits(m: &[u8], n: usize, out: &mut [u32]) {
    let len1 = 2 * n;
    debug_assert_eq!(out.len(), len1 + 3);

    base_2b(&mut out[..len1], m, LOG_W as usize);

    let mut csum = 0u32;
    for &digit in &out[..len1] {
        csum += (W - 1) - digit;
    }
    csum <<= 4;
    let bytes = csum.to_be_bytes();
    base_2b(&mut out[len1..], &bytes[2..], LOG_W as usize);
}

/// FIPS 205 Algorithm 5: `chain`.
///
/// With `steps == 0` this is a no-op returning `x` unchanged; no copy is made.
pub(crate) fn wots_chain<const N: usize, const M: usize, H: HashSuite<N, M>>(
    hash: &H,
    adrs: &Address,
    x: &[u8; N],
    start: u32,
    steps: u32,
) -> [u8; N] {
    let mut node = *x;
    if steps == 0 {
        return node;
    }
    let mut adrs = *adrs;
    for j in start..start + steps {
        adrs.set_hash(j);
        node = hash.f(&adrs, &node);
    }
    return node;
}

/// FIPS 205 Algorithm 6: `wots_PKgen`.
///
/// `adrs` must be a `WOTS_HASH` address with the layer, tree and key pair
/// fields set. `pk_out` must have length `wots_len(n)`.
pub(crate) fn wots_pk_gen<const N: usize, const M: usize, H: HashSuite<N, M>>(
    hash: &H,
    sk_seed: &[u8; N],
    adrs: &Address,
    pk_out: &mut [[u8; N]],
) -> [u8; N] {
    let len = wots_len(N);
    debug_assert_eq!(pk_out.len(), len);

    for (i, pk) in pk_out.iter_mut().enumerate() {
        let i = i as u32;

        let mut prf_adrs = *adrs;
        prf_adrs.set_type_and_clear_preserve_key_pair(Address::WOTS_PRF);
        prf_adrs.set_chain(i);
        let mut sk = hash.prf(sk_seed, &prf_adrs);

        let mut chain_adrs = *adrs;
        chain_adrs.set_chain(i);
        *pk = wots_chain(hash, &chain_adrs, &sk, 0, W - 1);
        wipe(&mut sk);
    }

    let mut pk_adrs = *adrs;
    pk_adrs.set_type_and_clear_preserve_key_pair(Address::WOTS_PK);
    return hash.t(&pk_adrs, pk_out);
}

/// FIPS 205 Algorithm 7: `wots_sign`.
pub(crate) fn wots_sign<const N: usize, const M: usize, H: HashSuite<N, M>>(
    hash: &H,
    m: &[u8; N],
    sk_seed: &[u8; N],
    adrs: &Address,
    sig_out: &mut [[u8; N]],
) {
    let len = wots_len(N);
    debug_assert_eq!(sig_out.len(), len);

    let mut digits = [0u32; MAX_WOTS_LEN];
    wots_digits(m, N, &mut digits[..len]);

    for (i, sig) in sig_out.iter_mut().enumerate() {
        let i = i as u32;

        let mut prf_adrs = *adrs;
        prf_adrs.set_type_and_clear_preserve_key_pair(Address::WOTS_PRF);
        prf_adrs.set_chain(i);
        let mut sk = hash.prf(sk_seed, &prf_adrs);

        let mut chain_adrs = *adrs;
        chain_adrs.set_chain(i);
        *sig = wots_chain(hash, &chain_adrs, &sk, 0, digits[i as usize]);
        wipe(&mut sk);
    }
}

/// FIPS 205 Algorithm 8: `wots_PKFromSig`.
pub(crate) fn wots_pk_from_sig<const N: usize, const M: usize, H: HashSuite<N, M>>(
    hash: &H,
    sig: &[[u8; N]],
    m: &[u8; N],
    adrs: &Address,
) -> [u8; N] {
    let len = wots_len(N);
    debug_assert_eq!(sig.len(), len);

    let mut digits = [0u32; MAX_WOTS_LEN];
    wots_digits(m, N, &mut digits[..len]);

    let mut pk = [[0u8; N]; MAX_WOTS_LEN];
    for (i, node) in pk[..len].iter_mut().enumerate() {
        let i = i as u32;
        let mut chain_adrs = *adrs;
        chain_adrs.set_chain(i);
        *node = wots_chain(
            hash,
            &chain_adrs,
            &sig[i as usize],
            digits[i as usize],
            W - 1 - digits[i as usize],
        );
    }

    let mut pk_adrs = *adrs;
    pk_adrs.set_type_and_clear_preserve_key_pair(Address::WOTS_PK);
    let root = hash.t(&pk_adrs, &pk[..len]);

    for node in &mut pk[..len] {
        wipe(node);
    }
    return root;
}
