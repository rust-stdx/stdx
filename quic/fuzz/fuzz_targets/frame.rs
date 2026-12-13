#![no_main]

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use quic::protocol::frame::FrameIter;

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    let Ok(mut iter) = FrameIter::new(Bytes::copy_from_slice(data)) else {
        return;
    };
    while let Ok(Some(_)) = iter.next_frame() {}
});
