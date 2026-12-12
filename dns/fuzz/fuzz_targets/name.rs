//! Fuzz DNS name parsing and formatting.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        dns::__fuzz_name(text);
    }
});
