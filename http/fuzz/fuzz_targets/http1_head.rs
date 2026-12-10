#![no_main]

use http::{
    Method,
    http1::{HeadParser, Limits, parse_request_head, parse_response_head},
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let limits = Limits::default();
    let _ = parse_response_head(data, &Method::GET, &limits);
    let _ = parse_request_head(data, &limits);

    // Exercise the incremental path used by the driver: one byte per read.
    let mut parser = HeadParser::new();
    let mut buf = Vec::with_capacity(data.len());
    for byte in data {
        buf.push(*byte);
        match parser.parse(&buf, &limits, true) {
            Ok(Some(_)) => {
                parser.reset();
                buf.clear();
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
});
