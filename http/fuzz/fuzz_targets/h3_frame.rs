#![no_main]

use http::http3::frame::{FrameType, decode_varint, parse_frame};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    let _ = decode_varint(data);
    for frame_type in [
        FrameType::Data,
        FrameType::Headers,
        FrameType::CancelPush,
        FrameType::Settings,
        FrameType::PushPromise,
        FrameType::GoAway,
        FrameType::MaxPushId,
        FrameType::Reserved(0x02),
        FrameType::Unknown(0x21),
    ] {
        let _ = parse_frame(frame_type, bytes::Bytes::copy_from_slice(data));
    }
});
