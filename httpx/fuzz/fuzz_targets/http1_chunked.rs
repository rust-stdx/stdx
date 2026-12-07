#![no_main]

use bytes::BytesMut;
use httpx::http1::{ChunkedDecoder, ChunkedLimits};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut buf = BytesMut::from(data);
    let mut decoder = ChunkedDecoder::new();
    let limits = ChunkedLimits::default();
    let mut iterations = 0usize;
    while !decoder.is_done() {
        match decoder.decode(&mut buf, &limits) {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
        iterations += 1;
        if iterations > data.len().saturating_mul(2).saturating_add(16) {
            break;
        }
    }
});
