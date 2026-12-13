#![no_main]

use libfuzzer_sys::fuzz_target;
use quic::protocol::varint::VarInt;

fuzz_target!(|data: &[u8]| {
    let _ = VarInt::decode(data);
});
