use std::hint::black_box;

use bytes::{Bytes, BytesMut};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use http::{
    Method,
    http1::{
        ChunkedDecoder, ChunkedLimits, HeadEndScanner, Limits, RequestFraming, encode_request_head,
        parse_response_head_bytes,
    },
    http2::{FrameDecoder, HpackDecoder, HpackEncoder},
    http3::qpack::{QpackDecoder, QpackEncoder},
};

fn head(header_count: usize, value_len: usize) -> Vec<u8> {
    let mut head = String::from("HTTP/1.1 200 OK\r\n");
    let value = "a".repeat(value_len);
    for index in 0..header_count {
        head.push_str(&format!("x-header-{index:03}: {value}\r\n"));
    }
    head.push_str("\r\n");
    head.into_bytes()
}

fn h1_head_parse(c: &mut Criterion) {
    let bytes = head(100, 480);
    let limits = Limits::default();
    let mut group = c.benchmark_group("h1_head_parse");
    group.throughput(Throughput::Bytes(bytes.len() as u64));
    for step in [1usize, 64, 1024, 16 * 1024] {
        group.bench_with_input(BenchmarkId::from_parameter(step), &step, |b, step| {
            b.iter(|| {
                let mut buf = BytesMut::with_capacity(bytes.len());
                let mut scanner = HeadEndScanner::new();
                let mut total = 0;
                for chunk in bytes.chunks(*step) {
                    buf.extend_from_slice(chunk);
                    if let Ok(Some(end)) = scanner.scan(&buf, limits.max_header_bytes, true) {
                        let head = buf.split_to(end).freeze();
                        total = parse_response_head_bytes(head, &Method::GET, &limits).unwrap().1;
                    }
                }
                black_box(total);
            });
        });
    }
    group.finish();
}

fn header_ops(c: &mut Criterion) {
    let names: Vec<Vec<u8>> = (0..100)
        .map(|index| format!("x-header-{index:03}").into_bytes())
        .collect();
    let value = Bytes::from(vec![b'a'; 480]);

    let mut group = c.benchmark_group("header_ops");
    group.bench_function("name_parse_100", |b| {
        b.iter(|| {
            for name in &names {
                black_box(http::HeaderName::from_bytes(name).unwrap());
            }
        });
    });
    group.bench_function("value_copy_100", |b| {
        b.iter(|| {
            for _ in 0..100 {
                black_box(http::HeaderValue::from_bytes(&value).unwrap());
            }
        });
    });
    group.bench_function("value_shared_100", |b| {
        b.iter(|| {
            for _ in 0..100 {
                black_box(http::HeaderValue::from_maybe_shared(value.clone()).unwrap());
            }
        });
    });
    group.bench_function("map_append_100", |b| {
        b.iter(|| {
            let mut map = http::HeaderMap::new();
            for name in &names {
                map.try_append(
                    http::HeaderName::from_bytes(name).unwrap(),
                    http::HeaderValue::from_maybe_shared(value.clone()).unwrap(),
                )
                .unwrap();
            }
            black_box(map.len());
        });
    });
    group.finish();
}

fn h1_head_parse_one_shot(c: &mut Criterion) {
    let bytes = head(100, 480);
    let limits = Limits::default();
    c.bench_function("h1_head_parse_one_shot", |b| {
        b.iter(|| {
            black_box(
                parse_response_head_bytes(Bytes::copy_from_slice(black_box(&bytes)), &Method::GET, &limits)
                    .unwrap()
                    .1,
            );
        });
    });
}

fn h1_chunked(c: &mut Criterion) {
    let mut input = BytesMut::new();
    for _ in 0..256 {
        input.extend_from_slice(b"4000\r\n");
        input.extend_from_slice(&[b'x'; 0x4000]);
        input.extend_from_slice(b"\r\n");
    }
    input.extend_from_slice(b"0\r\n\r\n");
    let bytes = input.freeze();
    let mut group = c.benchmark_group("h1_chunked");
    group.throughput(Throughput::Bytes(bytes.len() as u64));
    group.bench_function("decode_4mib", |b| {
        b.iter(|| {
            let mut buf = BytesMut::from(&bytes[..]);
            let mut decoder = ChunkedDecoder::new();
            let limits = ChunkedLimits::default();
            while decoder.decode(&mut buf, &limits).unwrap().is_some() {}
        });
    });
    group.finish();
}

fn h1_encode_head(c: &mut Criterion) {
    let mut request = http::Request::builder()
        .method(Method::POST)
        .uri("/upload?q=1")
        .body(Bytes::from(vec![b'x'; 4 * 1024 * 1024]))
        .unwrap();
    request
        .headers_mut()
        .insert("content-type", "application/octet-stream".parse().unwrap());
    request
        .headers_mut()
        .insert("authorization", "Bearer token".parse().unwrap());
    c.bench_function("h1_encode_head_4mib_body", |b| {
        b.iter(|| {
            let mut out = BytesMut::with_capacity(1024);
            encode_request_head(&request, "example.com", RequestFraming::Normalize, &mut out).unwrap();
            black_box(out.len());
        });
    });
}

fn header_cases() -> (Vec<(Vec<u8>, Vec<u8>)>, Vec<(Vec<u8>, Vec<u8>)>) {
    let mut typical = vec![(b":status".to_vec(), b"200".to_vec())];
    for (index, name) in [
        "date",
        "content-type",
        "content-length",
        "server",
        "cache-control",
        "etag",
        "vary",
        "x-request-id",
        "strict-transport-security",
        "set-cookie",
    ]
    .iter()
    .enumerate()
    {
        typical.push((name.as_bytes().to_vec(), format!("value-{index}").into_bytes()));
    }
    let mut literals = vec![(b":status".to_vec(), b"200".to_vec())];
    for index in 0..100 {
        literals.push((
            format!("x-custom-{index}").into_bytes(),
            format!("some-value-{index}").into_bytes(),
        ));
    }
    (typical, literals)
}

fn hpack(c: &mut Criterion) {
    let (typical, literals) = header_cases();
    let mut group = c.benchmark_group("hpack");
    for (name, fields) in [("typical", &typical), ("literal_100", &literals)] {
        let refs: Vec<(&[u8], &[u8])> = fields.iter().map(|(n, v)| (n.as_slice(), v.as_slice())).collect();
        let block = HpackEncoder::new().encode(&refs);
        group.throughput(Throughput::Bytes(block.len() as u64));
        group.bench_with_input(BenchmarkId::new("decode", name), &block, |b, block| {
            b.iter(|| {
                let mut decoder = HpackDecoder::default();
                black_box(decoder.decode_response(block).unwrap());
            });
        });
        group.bench_with_input(BenchmarkId::new("encode", name), &refs, |b, refs| {
            b.iter(|| black_box(HpackEncoder::new().encode(refs)));
        });
    }
    group.finish();
}

fn qpack(c: &mut Criterion) {
    let (typical, literals) = header_cases();
    let mut group = c.benchmark_group("qpack");
    for (name, fields) in [("typical", &typical), ("literal_100", &literals)] {
        let refs: Vec<(&[u8], &[u8])> = fields.iter().map(|(n, v)| (n.as_slice(), v.as_slice())).collect();
        let block = QpackEncoder::new().encode(&refs);
        group.throughput(Throughput::Bytes(block.len() as u64));
        group.bench_with_input(BenchmarkId::new("decode", name), &block, |b, block| {
            b.iter(|| {
                let mut decoder = QpackDecoder::default();
                black_box(decoder.decode_response(block).unwrap());
            });
        });
        group.bench_with_input(BenchmarkId::new("encode", name), &refs, |b, refs| {
            b.iter(|| black_box(QpackEncoder::new().encode(refs)));
        });
    }
    group.finish();
}

fn h2_frame(c: &mut Criterion) {
    let mut group = c.benchmark_group("h2_frame");
    let payload = vec![b'x'; 16 * 1024];
    let frame = http::http2::frame::encode_data(1, true, &payload);
    group.throughput(Throughput::Bytes(frame.len() as u64));
    group.bench_function("decode_16k_data", |b| {
        b.iter(|| {
            let mut decoder = FrameDecoder::new(16 * 1024);
            decoder.push(&frame);
            black_box(decoder.next_frame().unwrap().unwrap());
        });
    });
    group.bench_function("encode_16k_data", |b| {
        b.iter(|| black_box(http::http2::frame::encode_data(1, true, &payload)));
    });
    group.finish();
}

fn websocket(c: &mut Criterion) {
    let mut group = c.benchmark_group("websocket");
    let mut buffer = vec![0u8; 1024 * 1024];
    for size in [0usize, 3, 64, 1024, 16 * 1024, 1024 * 1024] {
        let mut data = vec![7u8; size];
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_with_input(BenchmarkId::new("mask_offset_0", size), &size, |b, _| {
            b.iter(|| http::bench_websocket_mask(black_box(&mut data), 0));
        });
        group.bench_with_input(BenchmarkId::new("mask_offset_1", size), &size, |b, _| {
            b.iter(|| http::bench_websocket_mask(black_box(&mut data), 1));
        });
    }
    let header = [0x82u8, 0x7E, 0x00, 0x7E];
    group.bench_function("parse_header_126", |b| {
        b.iter(|| http::bench_websocket_parse_header(black_box(&header), 64 * 1024));
    });
    group.throughput(Throughput::Bytes(1024));
    group.bench_function("mask_1k_in_1m_buffer", |b| {
        b.iter(|| http::bench_websocket_mask(black_box(&mut buffer[..1024]), 0));
    });
    group.finish();
}

criterion_group!(
    benches,
    header_ops,
    h1_head_parse_one_shot,
    h1_head_parse,
    h1_chunked,
    h1_encode_head,
    hpack,
    qpack,
    h2_frame,
    websocket
);
criterion_main!(benches);
