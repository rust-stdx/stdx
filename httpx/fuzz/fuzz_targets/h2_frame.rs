#![no_main]

use httpx::http2::FrameDecoder;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > 256 * 1024 {
        return;
    }
    let mut decoder = FrameDecoder::new(16 * 1024);
    decoder.push(data);
    let mut count = 0usize;
    while let Ok(Some(_)) = decoder.next_frame() {
        count += 1;
        if count > 16_384 {
            break;
        }
    }
});
