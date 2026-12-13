#![no_main]

use libfuzzer_sys::fuzz_target;
use quic::protocol::transport_params::TransportParameters;

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    if let Ok(params) = TransportParameters::decode(data) {
        let _ = params.encode();
        let _ = params.validate(quic::Side::Client);
        let _ = params.validate(quic::Side::Server);
    }
});
