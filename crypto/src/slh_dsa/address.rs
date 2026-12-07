//! FIPS 205 hash addresses.

/// A 32-byte FIPS 205 hash address.
///
/// All integer fields are big-endian. The tree address occupies 12 bytes;
/// all defined SLH-DSA parameter sets fit in its low 64 bits, so the upper
/// four bytes remain zero.
#[derive(Clone, Copy, Default)]
pub(crate) struct Address([u8; 32]);

impl Address {
    pub(crate) const WOTS_HASH: u32 = 0;
    pub(crate) const WOTS_PK: u32 = 1;
    pub(crate) const TREE: u32 = 2;
    pub(crate) const FORS_TREE: u32 = 3;
    pub(crate) const FORS_ROOTS: u32 = 4;
    pub(crate) const WOTS_PRF: u32 = 5;
    pub(crate) const FORS_PRF: u32 = 6;

    #[inline]
    pub(crate) const fn new() -> Self {
        return Self([0u8; 32]);
    }

    #[inline]
    pub(crate) fn as_bytes(&self) -> &[u8; 32] {
        return &self.0;
    }

    #[inline]
    pub(crate) fn set_layer(&mut self, value: u32) {
        self.0[0..4].copy_from_slice(&value.to_be_bytes());
    }

    #[inline]
    pub(crate) fn set_tree(&mut self, value: u64) {
        self.0[4..8].fill(0);
        self.0[8..16].copy_from_slice(&value.to_be_bytes());
    }

    #[inline]
    pub(crate) fn set_type(&mut self, value: u32) {
        self.0[16..20].copy_from_slice(&value.to_be_bytes());
    }

    /// Implements `ADRS.setTypeAndClear`: set the type and clear the final
    /// 12 bytes (key pair, chain/tree height, hash/tree index), preserving
    /// the layer and tree address.
    #[inline]
    pub(crate) fn set_type_and_clear(&mut self, value: u32) {
        self.set_type(value);
        self.0[20..32].fill(0);
    }

    /// Like [`Self::set_type_and_clear`], but preserves the key pair address.
    ///
    /// This is used for WOTS+ public keys, FORS roots, and the PRF addresses,
    /// where the key pair address identifies the one-time key being derived.
    #[inline]
    pub(crate) fn set_type_and_clear_preserve_key_pair(&mut self, value: u32) {
        self.set_type(value);
        self.0[24..32].fill(0);
    }

    #[inline]
    pub(crate) fn set_key_pair(&mut self, value: u32) {
        self.0[20..24].copy_from_slice(&value.to_be_bytes());
    }

    #[inline]
    pub(crate) fn set_chain(&mut self, value: u32) {
        self.0[24..28].copy_from_slice(&value.to_be_bytes());
    }

    #[inline]
    pub(crate) fn set_hash(&mut self, value: u32) {
        self.0[28..32].copy_from_slice(&value.to_be_bytes());
    }

    #[inline]
    pub(crate) fn set_tree_height(&mut self, value: u32) {
        self.0[24..28].copy_from_slice(&value.to_be_bytes());
    }

    #[inline]
    pub(crate) fn set_tree_index(&mut self, value: u32) {
        self.0[28..32].copy_from_slice(&value.to_be_bytes());
    }

    /// Returns the 22-byte compressed address used by the SHA-2 functions.
    #[inline]
    pub(crate) fn compressed(&self) -> [u8; 22] {
        let mut out = [0u8; 22];
        out[0] = self.0[3];
        out[1..9].copy_from_slice(&self.0[8..16]);
        out[9..22].copy_from_slice(&self.0[19..32]);
        return out;
    }
}
