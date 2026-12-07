//! SLH-DSA hash functions instantiated with SHA-2 (FIPS 205 Section 11.2).
//!
//! FIPS 205 uses the compressed 22-byte address `ADRSc` for all SHA-2
//! functions. Category 1 uses SHA-256 throughout. Categories 3 and 5 use
//! SHA-256 for `PRF` and `F`, and SHA-512 for `H` and `T_l`.
//!
//! The `PK.seed || toByte(0, block_size - n)` prefix is compressed once per
//! operation. `F`, `H` and `PRF` then hand-assemble their second block and call
//! the compression function directly, avoiding a buffered hasher clone per
//! call.

use super::{Address, MAX_M, MAX_N, MessageParts, hashes::HashSuite, wipe};
use crate::{
    Hash, Hasher,
    hmac::Hmac,
    sha2::{
        SHA256_IV, SHA512_IV, Sha256, Sha512, compress_sha256_block, compress_sha512_block, detect_sha256_ext,
        detect_sha512_ext,
    },
};

#[inline]
fn truncate<const N: usize>(hash: Hash) -> [u8; N] {
    let digest = hash.as_ref();
    debug_assert!(digest.len() >= N);
    let mut out = [0u8; N];
    out.copy_from_slice(&digest[..N]);
    return out;
}

fn mgf1<H: Hasher, const L: usize>(seed: &[u8]) -> [u8; L] {
    let mut out = [0u8; L];
    let mut counter = 0u32;
    let mut offset = 0usize;
    while offset < L {
        let mut hasher = H::new();
        hasher.update(seed);
        hasher.update(&counter.to_be_bytes());
        let digest = hasher.sum();
        let bytes = digest.as_ref();
        let take = core::cmp::min(bytes.len(), L - offset);
        out[offset..offset + take].copy_from_slice(&bytes[..take]);
        offset += take;
        counter = counter.wrapping_add(1);
    }
    return out;
}

fn sha256_second_block<const N: usize>(
    midstate: &[u32; 8],
    has_sha_ext: bool,
    adrs: &Address,
    parts: &[&[u8]],
) -> [u8; N] {
    let mut block = [0u8; 64];
    block[..22].copy_from_slice(&adrs.compressed());

    let mut len = 22usize;
    for part in parts {
        block[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    }
    assert!(len <= 55, "SHA-256 SLH-DSA input does not fit one block");
    block[len] = 0x80;
    let bit_len = ((64 + len) * 8) as u64;
    block[56..].copy_from_slice(&bit_len.to_be_bytes());

    let mut state = *midstate;
    compress_sha256_block(&mut state, &block, has_sha_ext);

    let mut out = [0u8; N];
    for (chunk, word) in out.chunks_mut(4).zip(state.iter()) {
        chunk.copy_from_slice(&word.to_be_bytes()[..chunk.len()]);
    }
    wipe(&mut block);
    #[cfg(feature = "zeroize")]
    {
        use zeroize::Zeroize;
        state.zeroize();
    }
    return out;
}

fn sha512_second_block<const N: usize>(
    midstate: &[u64; 8],
    has_sha_ext: bool,
    adrs: &Address,
    parts: &[&[u8]],
) -> [u8; N] {
    let mut block = [0u8; 128];
    block[..22].copy_from_slice(&adrs.compressed());

    let mut len = 22usize;
    for part in parts {
        block[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    }
    assert!(len <= 111, "SHA-512 SLH-DSA input does not fit one block");
    block[len] = 0x80;
    let bit_len = ((128 + len) * 8) as u128;
    block[112..].copy_from_slice(&bit_len.to_be_bytes());

    let mut state = *midstate;
    compress_sha512_block(&mut state, &block, has_sha_ext);

    let mut out = [0u8; N];
    for (chunk, word) in out.chunks_mut(8).zip(state.iter()) {
        chunk.copy_from_slice(&word.to_be_bytes()[..chunk.len()]);
    }
    wipe(&mut block);
    #[cfg(feature = "zeroize")]
    {
        use zeroize::Zeroize;
        state.zeroize();
    }
    return out;
}

/// SHA-2 at security category 1 (`n = 16`), where every component uses
/// SHA-256.
pub(crate) struct Sha2L1<const N: usize, const M: usize> {
    midstate: [u32; 8],
    prefix: Sha256,
    has_sha_ext: bool,
}

impl<const N: usize, const M: usize> HashSuite<N, M> for Sha2L1<N, M> {
    fn new(pk_seed: &[u8; N]) -> Self {
        debug_assert!(N <= MAX_N && M <= MAX_M);
        debug_assert_eq!(N, 16);

        let mut first = [0u8; 64];
        first[..N].copy_from_slice(pk_seed);
        let has_sha_ext = detect_sha256_ext();
        let mut midstate = SHA256_IV;
        compress_sha256_block(&mut midstate, &first, has_sha_ext);

        let mut prefix = Sha256::new();
        prefix.update(pk_seed);
        let zeros = [0u8; 64];
        prefix.update(&zeros[..64 - N]);

        return Self {
            midstate,
            prefix,
            has_sha_ext,
        };
    }

    fn f(&self, adrs: &Address, m: &[u8; N]) -> [u8; N] {
        return sha256_second_block(&self.midstate, self.has_sha_ext, adrs, &[m]);
    }

    fn h(&self, adrs: &Address, m1: &[u8; N], m2: &[u8; N]) -> [u8; N] {
        return sha256_second_block(&self.midstate, self.has_sha_ext, adrs, &[m1, m2]);
    }

    fn t(&self, adrs: &Address, nodes: &[[u8; N]]) -> [u8; N] {
        let mut hasher = self.prefix.clone();
        hasher.update(&adrs.compressed());
        for node in nodes {
            hasher.update(node);
        }
        return truncate(hasher.sum());
    }

    fn prf(&self, sk_seed: &[u8; N], adrs: &Address) -> [u8; N] {
        return sha256_second_block(&self.midstate, self.has_sha_ext, adrs, &[sk_seed]);
    }

    fn prf_msg(sk_prf: &[u8; N], opt_rand: &[u8; N], message: &MessageParts<'_>) -> [u8; N] {
        let mut mac = Hmac::<Sha256>::new(sk_prf);
        mac.update(opt_rand);
        message.for_each(|part| mac.update(part));
        return truncate(mac.finalize());
    }

    fn h_msg(r: &[u8; N], pk_seed: &[u8; N], pk_root: &[u8; N], message: &MessageParts<'_>) -> [u8; M] {
        let mut inner = Sha256::new();
        inner.update(r);
        inner.update(pk_seed);
        inner.update(pk_root);
        message.for_each(|part| inner.update(part));
        let inner = inner.sum();

        let mut seed = [0u8; 2 * 32 + 32];
        seed[..N].copy_from_slice(r);
        seed[N..2 * N].copy_from_slice(pk_seed);
        seed[2 * N..2 * N + inner.as_ref().len()].copy_from_slice(inner.as_ref());
        return mgf1::<Sha256, M>(&seed[..2 * N + inner.as_ref().len()]);
    }
}

/// SHA-2 at security categories 3 and 5, where `PRF` and `F` use SHA-256 and
/// `H`, `T_l`, `H_msg` and `PRF_msg` use SHA-512.
pub(crate) struct Sha2L35<const N: usize, const M: usize> {
    midstate256: [u32; 8],
    midstate512: [u64; 8],
    prefix512: Sha512,
    has_sha_ext_256: bool,
    has_sha_ext_512: bool,
}

impl<const N: usize, const M: usize> HashSuite<N, M> for Sha2L35<N, M> {
    fn new(pk_seed: &[u8; N]) -> Self {
        debug_assert!(N <= MAX_N && M <= MAX_M);
        debug_assert!(N == 24 || N == 32);

        let mut first256 = [0u8; 64];
        first256[..N].copy_from_slice(pk_seed);
        let has_sha_ext_256 = detect_sha256_ext();
        let mut midstate256 = SHA256_IV;
        compress_sha256_block(&mut midstate256, &first256, has_sha_ext_256);

        let mut first512 = [0u8; 128];
        first512[..N].copy_from_slice(pk_seed);
        let has_sha_ext_512 = detect_sha512_ext();
        let mut midstate512 = SHA512_IV;
        compress_sha512_block(&mut midstate512, &first512, has_sha_ext_512);

        let zeros512 = [0u8; 128];
        let mut prefix512 = Sha512::new();
        prefix512.update(pk_seed);
        prefix512.update(&zeros512[..128 - N]);

        return Self {
            midstate256,
            midstate512,
            prefix512,
            has_sha_ext_256,
            has_sha_ext_512,
        };
    }

    fn f(&self, adrs: &Address, m: &[u8; N]) -> [u8; N] {
        return sha256_second_block(&self.midstate256, self.has_sha_ext_256, adrs, &[m]);
    }

    fn h(&self, adrs: &Address, m1: &[u8; N], m2: &[u8; N]) -> [u8; N] {
        return sha512_second_block(&self.midstate512, self.has_sha_ext_512, adrs, &[m1, m2]);
    }

    fn t(&self, adrs: &Address, nodes: &[[u8; N]]) -> [u8; N] {
        let mut hasher = self.prefix512.clone();
        hasher.update(&adrs.compressed());
        for node in nodes {
            hasher.update(node);
        }
        return truncate(hasher.sum());
    }

    fn prf(&self, sk_seed: &[u8; N], adrs: &Address) -> [u8; N] {
        return sha256_second_block(&self.midstate256, self.has_sha_ext_256, adrs, &[sk_seed]);
    }

    fn prf_msg(sk_prf: &[u8; N], opt_rand: &[u8; N], message: &MessageParts<'_>) -> [u8; N] {
        let mut mac = Hmac::<Sha512>::new(sk_prf);
        mac.update(opt_rand);
        message.for_each(|part| mac.update(part));
        return truncate(mac.finalize());
    }

    fn h_msg(r: &[u8; N], pk_seed: &[u8; N], pk_root: &[u8; N], message: &MessageParts<'_>) -> [u8; M] {
        let mut inner = Sha512::new();
        inner.update(r);
        inner.update(pk_seed);
        inner.update(pk_root);
        message.for_each(|part| inner.update(part));
        let inner = inner.sum();

        let mut seed = [0u8; 2 * 32 + 64];
        seed[..N].copy_from_slice(r);
        seed[N..2 * N].copy_from_slice(pk_seed);
        seed[2 * N..2 * N + inner.as_ref().len()].copy_from_slice(inner.as_ref());
        return mgf1::<Sha512, M>(&seed[..2 * N + inner.as_ref().len()]);
    }
}
