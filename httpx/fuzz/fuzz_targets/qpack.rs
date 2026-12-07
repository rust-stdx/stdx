#![no_main]

use httpx::http3::qpack::QpackDecoder;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut decoder = QpackDecoder::default();
    let _ = decoder.feed_encoder_stream(data);
    let _ = decoder.decode_response(data);
    let _ = decoder.decode_trailers(data);
    let _ = decoder.decode_request(data);
    let _ = decoder.decode_response_on(4, data);
    let _ = decoder.decode_trailers_on(4, data);
    let _ = decoder.cancel_stream(4);
    let _ = decoder.take_instructions();

    let mut small = QpackDecoder::new(256, 4);
    let _ = small.feed_encoder_stream(data);
    let _ = small.decode_response(data);
    let _ = small.decode_trailers(data);

    let mut stateless = QpackDecoder::with_table_capacity(256, 4, 0);
    let _ = stateless.feed_encoder_stream(data);
    let _ = stateless.decode_response(data);

    // Split the input between the encoder stream and a field section to
    // exercise partially-received instructions.
    if !data.is_empty() {
        let split = (data[0] as usize) % data.len();
        let mut persistent = QpackDecoder::default();
        let _ = persistent.feed_encoder_stream(&data[..split]);
        let _ = persistent.feed_encoder_stream(&data[split..]);
        let _ = persistent.decode_response_on(8, data);
        let _ = persistent.take_instructions();
    }
});
