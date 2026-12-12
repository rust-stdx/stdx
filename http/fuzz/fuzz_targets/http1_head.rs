#![no_main]

use bytes::Bytes;
use http::{
    Method,
    http1::{
        HeadEndScanner, Limits, find_head_end, parse_request_head_bytes, parse_response_head_bytes,
    },
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let limits = Limits::default();
    let owned = Bytes::copy_from_slice(data);
    let _ = find_head_end(&owned, 64 * 1024, true);
    let _ = find_head_end(&owned, 64 * 1024, false);
    let _ = parse_request_head_bytes(owned.clone(), &limits);
    let _ = parse_response_head_bytes(owned.clone(), &Method::GET, &limits);

    // Exercise the incremental end-of-head scanner across every split point.
    let mut scanner = HeadEndScanner::new();
    for end in 1..=owned.len() {
        match scanner.scan(&owned[..end], 64 * 1024, true) {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(_) => break,
        }
    }

});
