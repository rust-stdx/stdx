//! Helpers shared by the composite ML-DSA constructions in this module.

/// Fixed prefix prepended to the message representative (RFC 10073 section 2.2).
pub(super) const PREFIX: &[u8] = b"CompositeAlgorithmSignatures2025";

/// Size in bytes of a SHA-512 digest and of the SHAKE256 pre-hash.
pub(super) const PH_SIZE: usize = 64;

/// Writes `M' = Prefix ‖ Label ‖ len(ctx) ‖ ctx ‖ prehash` into `out` and
/// returns its length.
///
/// The caller is responsible for checking the context length. `out` must be at
/// least `PREFIX.len() + label.len() + 1 + ctx.len() + PH_SIZE` bytes.
pub(super) fn write_message_representative(label: &[u8], prehash: &[u8; PH_SIZE], ctx: &[u8], out: &mut [u8]) -> usize {
    let mut offset = 0;
    out[..PREFIX.len()].copy_from_slice(PREFIX);
    offset += PREFIX.len();
    out[offset..offset + label.len()].copy_from_slice(label);
    offset += label.len();
    out[offset] = ctx.len() as u8;
    offset += 1;
    out[offset..offset + ctx.len()].copy_from_slice(ctx);
    offset += ctx.len();
    out[offset..offset + PH_SIZE].copy_from_slice(prehash);
    offset += PH_SIZE;

    offset
}
