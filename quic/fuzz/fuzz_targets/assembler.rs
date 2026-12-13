#![no_main]

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use quic::protocol::assembler::Assembler;

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    let mut assembler = Assembler::new(64, 128 * 1024);
    let mut offset = 0u64;
    for chunk in data.chunks(7) {
        if assembler.insert(offset, Bytes::copy_from_slice(chunk)).is_err() {
            break;
        }
        offset = offset.wrapping_add(9);
        if offset > (1 << 62) {
            break;
        }
    }
    while assembler.read(16).is_some() {}
});
