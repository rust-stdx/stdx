//! Fuzz DNS wire responses through the resolver's inspection paths.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = dns::__fuzz_message(data);
    for (name, record_type) in [
        ("example.test.", dns::RecordType::A),
        ("example.test.", dns::RecordType::AAAA),
        ("example.test.", dns::RecordType::CNAME),
        ("example.test.", dns::RecordType::HTTPS),
        ("example.test.", dns::RecordType::ANY),
        ("a.b.c.example.test.", dns::RecordType::TXT),
    ] {
        let _ = dns::__fuzz_inspect(data, name, record_type);
    }
});
