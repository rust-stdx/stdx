//! The SHA-1 hash function.
//!
//! # ⚠️ Legacy use only
//!
//! SHA-1 is **not collision resistant** and must not be used for signatures,
//! certificates, password hashing, or any other security-sensitive purpose.
//!
//! This implementation exists for legacy protocols that mandate SHA-1, most
//! notably the WebSocket opening handshake ([RFC 6455]). RFC 6455 §10.8 states
//! that the handshake does not depend on any security property of SHA-1; the
//! digest is only used to prove that the peer understood the handshake.
//!
//! [RFC 6455]: https://www.rfc-editor.org/rfc/rfc6455#section-10.8
//!
//! # Example
//!
//! ```ignore
//! use crypto::{Hasher, sha1::Sha1};
//!
//! let hash = Sha1::hash(b"abc");
//! assert_eq!(
//!     hash.as_ref(),
//!     &hex::decode("a9993e364706816aba3e25717850c26c9cd0d89d").unwrap()[..],
//! );
//! ```

use crate::{Bytes, Hash, Hasher};

/// SHA-1 hash function (FIPS 180-4).
///
/// Implements the [`Hasher`] trait. See the [module documentation](self) for
/// the security warning.
///
/// # Message length limit
///
/// The length is counted in a 64-bit byte counter and encoded in the 64-bit
/// field mandated by the specification, so messages of `2^61` bytes or more
/// produce an undefined result. Such lengths are unreachable in practice.
#[derive(Clone)]
#[cfg_attr(feature = "zeroize", derive(zeroize::Zeroize, zeroize::ZeroizeOnDrop))]
pub struct Sha1 {
    state: [u32; 5],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Hasher for Sha1 {
    const BLOCK_SIZE: usize = 64;
    const OUTPUT_SIZE: usize = 20;

    #[inline]
    fn new() -> Self {
        Sha1 {
            state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.buffer_len > 0 {
            let to_fill = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + to_fill].copy_from_slice(&data[..to_fill]);
            self.buffer_len += to_fill;
            data = &data[to_fill..];

            if self.buffer_len == 64 {
                compress(&mut self.state, &self.buffer);
                self.buffer_len = 0;
            }
        }

        let full_len = data.len() - (data.len() % 64);
        if full_len > 0 {
            for block in data[..full_len].as_chunks::<64>().0 {
                compress(&mut self.state, block);
            }
        }

        let remainder = &data[full_len..];
        if !remainder.is_empty() {
            self.buffer[..remainder.len()].copy_from_slice(remainder);
            self.buffer_len = remainder.len();
        }
    }

    fn sum(mut self) -> Hash {
        let bit_len = self.total_len.wrapping_mul(8);

        let mut tail = [0u8; 128];
        tail[..self.buffer_len].copy_from_slice(&self.buffer[..self.buffer_len]);
        tail[self.buffer_len] = 0x80;

        let padding_len = if self.buffer_len < 56 {
            56 - self.buffer_len
        } else {
            120 - self.buffer_len
        };

        let length_offset = self.buffer_len + padding_len;
        tail[length_offset..length_offset + 8].copy_from_slice(&bit_len.to_be_bytes());

        let total_tail_len = length_offset + 8;
        for block in tail[..total_tail_len].as_chunks::<64>().0 {
            compress(&mut self.state, block);
        }

        let mut hash = Bytes::<64>::new();
        for word in self.state.iter() {
            hash.append(&word.to_be_bytes());
        }

        Hash(hash)
    }
}

fn compress(state: &mut [u32; 5], block: &[u8; 64]) {
    let mut w = [0u32; 80];
    for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        w[i] = u32::from_be_bytes(*chunk);
    }
    for i in 16..80 {
        w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
    }

    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];

    for (i, word) in w.iter().enumerate() {
        let (f, k) = match i {
            0..=19 => ((b & c) | ((!b) & d), 0x5a827999),
            20..=39 => (b ^ c ^ d, 0x6ed9eba1),
            40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
            _ => (b ^ c ^ d, 0xca62c1d6),
        };

        let temp = a
            .rotate_left(5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(*word);
        e = d;
        d = c;
        c = b.rotate_left(30);
        b = a;
        a = temp;
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
}

#[cfg(test)]
mod tests {
    use super::Sha1;
    use crate::Hasher;

    fn digest(data: &[u8]) -> String {
        hex::encode(Sha1::hash(data).as_ref())
    }

    #[test]
    fn empty() {
        assert_eq!(digest(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    #[test]
    fn abc() {
        assert_eq!(digest(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn rfc_3174_vector() {
        assert_eq!(
            digest(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1",
        );
    }

    #[test]
    fn million_a() {
        let data = vec![b'a'; 1_000_000];
        assert_eq!(digest(&data), "34aa973cd4c4daa4f61eeb2bdbad27316534016f");
    }

    #[test]
    fn incremental_matches_one_shot() {
        let data = b"the quick brown fox jumps over the lazy dog";
        let expected = digest(data);

        let mut hasher = Sha1::new();
        for chunk in data.chunks(7) {
            hasher.update(chunk);
        }
        assert_eq!(hex::encode(hasher.sum().as_ref()), expected);
    }

    #[test]
    fn block_boundaries() {
        for len in [0, 1, 55, 56, 57, 63, 64, 65, 119, 120, 121, 127, 128, 129] {
            let data = vec![0x5au8; len];
            let one_shot = digest(&data);

            let mut hasher = Sha1::new();
            for chunk in data.chunks(3) {
                hasher.update(chunk);
            }
            assert_eq!(hex::encode(hasher.sum().as_ref()), one_shot, "len {len}");
        }
    }
}
