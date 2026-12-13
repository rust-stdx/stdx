#![no_main]

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use quic::protocol::packet::parse_invariant;

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    for cid_len in [0usize, 1, 8, 20] {
        let _ = parse_invariant(&Bytes::copy_from_slice(data), cid_len, true);
    }
});
