//! Fuzz `/etc/hosts` parsing.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = dns::__fuzz_parse_hosts(data);
});
