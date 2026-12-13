//! Allocation and memory-bound regression tests.

use bytes::Bytes;
use quic::protocol::{assembler::Assembler, frame::FrameIter, transport_params::TransportParameters, varint::VarInt};

#[test]
fn varint_and_frame_decode_are_allocation_free() {
    let mut encoded = [0u8; 8];
    let len = VarInt::MAX.encode_into(&mut encoded);
    let (_, counters) = alloc_counter::measure(|| VarInt::decode(&encoded[..len]));
    assert_eq!(counters.calls, 0, "varint decode allocated");

    let mut frame = Vec::new();
    quic::protocol::frame::encode_stream(&mut frame, 0, 0, b"hello", false);
    let payload = Bytes::from(frame);
    let measured_payload = payload.clone();
    let (_, counters) = alloc_counter::measure(move || {
        let mut iter = FrameIter::new(measured_payload).unwrap();
        while iter.next_frame().unwrap().is_some() {}
    });
    assert_eq!(counters.calls, 0, "frame decode allocated");
}

#[test]
fn transport_parameter_decode_is_allocation_free() {
    let params = TransportParameters {
        max_idle_timeout: Some(30_000),
        initial_max_data: 1024 * 1024,
        initial_max_stream_data_bidi_local: 128 * 1024,
        initial_max_stream_data_bidi_remote: 128 * 1024,
        initial_max_stream_data_uni: 64 * 1024,
        initial_max_streams_bidi: 100,
        initial_max_streams_uni: 8,
        ..Default::default()
    };
    let encoded = params.encode();
    let (_, counters) = alloc_counter::measure(|| TransportParameters::decode(&encoded).unwrap());
    // `TransportParameters` has no heap-backed fields in this configuration.
    assert_eq!(counters.calls, 0, "transport parameter decode allocated");
}

#[test]
fn gapped_stream_flood_is_bounded() {
    let before = alloc_counter::counters();
    let mut assembler = Assembler::new(256, 256 * 1024);
    let chunk = Bytes::from_static(b"012345");
    for index in 0..10_000u64 {
        if assembler.insert(index * 7, chunk.clone()).is_err() {
            break;
        }
    }
    assert!(assembler.chunk_count() <= 256);
    assert!(assembler.buffered() <= 256 * 1024);
    let after = alloc_counter::counters();
    let delta = after.delta(before);
    assert!(
        delta.live_bytes < 2 * 1024 * 1024,
        "gapped flood retained {} bytes",
        delta.live_bytes
    );
}

#[test]
fn crypto_high_offset_is_rejected_without_allocating() {
    let mut crypto = quic::protocol::crypto_stream::CryptoStream::new(512 * 1024);
    let before = alloc_counter::counters();
    assert!(crypto.insert(1 << 40, Bytes::from_static(b"x")).is_err());
    let after = alloc_counter::counters();
    assert_eq!(after.delta(before).calls, 0);
}

#[test]
fn bytes_mut_freeze_can_be_reclaimed_without_copying() {
    use bytes::BytesMut;

    let mut buffer = BytesMut::with_capacity(1200);
    buffer.extend_from_slice(&[7u8; 1200]);
    let pointer = buffer.as_ptr();
    let frozen = buffer.freeze();
    let thawed = frozen.try_into_mut().expect("frozen buffer should be uniquely owned");
    assert_eq!(thawed.as_ptr(), pointer);
    assert_eq!(thawed.len(), 1200);
}
