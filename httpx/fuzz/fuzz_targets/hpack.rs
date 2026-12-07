#![no_main]

use httpx::http2::HpackDecoder;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut decoder = HpackDecoder::default();
    let _ = decoder.decode_response(data);
    let _ = decoder.decode_trailers(data);
    let _ = decoder.decode_request(data);
    let _ = decoder.decode_discard(data);

    let mut small = HpackDecoder::new(256, 4);
    let _ = small.decode_response(data);
    let _ = small.decode_trailers(data);

    // Exercise state across multiple arbitrary blocks on one connection.
    let mut persistent = HpackDecoder::default();
    for block in data.chunks(7) {
        let _ = persistent.decode_response(block);
        let _ = persistent.decode_discard(block);
    }
});
