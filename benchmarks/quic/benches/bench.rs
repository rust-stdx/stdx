use std::hint::black_box;

use bytes::Bytes;
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use quic::protocol::{
    assembler::Assembler,
    frame::{self, FrameIter},
    varint::VarInt,
};

fn varint_round_trip(c: &mut Criterion) {
    let mut group = c.benchmark_group("quic_varint");
    for value in [0u64, 63, 16_383, 1_073_741_823, (1 << 62) - 1] {
        let encoded = {
            let mut out = [0u8; 8];
            let len = VarInt::new(value).unwrap().encode_into(&mut out);
            out[..len].to_vec()
        };
        group.bench_with_input(BenchmarkId::from_parameter(value), &encoded, |b, encoded| {
            b.iter(|| {
                let (value, _) = VarInt::decode(black_box(encoded)).unwrap();
                black_box(value);
            });
        });
    }
    group.finish();
}

fn stream_frame_round_trip(c: &mut Criterion) {
    let data = vec![0x5au8; 1200];
    let mut group = c.benchmark_group("quic_stream_frame");
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.bench_function("encode_decode", |b| {
        b.iter(|| {
            let mut out = Vec::with_capacity(data.len() + 16);
            frame::encode_stream(&mut out, 0, 0, black_box(&data), false);
            let mut iter = FrameIter::new(Bytes::from(out)).unwrap();
            black_box(iter.next_frame().unwrap());
        });
    });
    group.finish();
}

fn assembler_in_order(c: &mut Criterion) {
    let chunk = Bytes::from(vec![0x5au8; 1200]);
    let mut group = c.benchmark_group("quic_assembler");
    group.throughput(Throughput::Bytes(chunk.len() as u64));
    group.bench_function("in_order_insert_read", |b| {
        b.iter(|| {
            let mut assembler = Assembler::new(256, 1024 * 1024);
            let mut offset = 0;
            for _ in 0..64 {
                assembler.insert(offset, chunk.clone()).unwrap();
                while assembler.read(16 * 1024).is_some() {}
                offset += chunk.len() as u64;
            }
            black_box(assembler.read_offset());
        });
    });
    group.finish();
}

fn assembler_gapped(c: &mut Criterion) {
    let chunk = Bytes::from(vec![0x5au8; 6]);
    let mut group = c.benchmark_group("quic_assembler_gapped");
    group.throughput(Throughput::Bytes(chunk.len() as u64));
    group.bench_function("gapped_insert", |b| {
        b.iter(|| {
            let mut assembler = Assembler::new(256, 1024 * 1024);
            for index in 0..128u64 {
                if assembler.insert(index * 7, chunk.clone()).is_err() {
                    break;
                }
            }
            black_box(assembler.chunk_count());
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    varint_round_trip,
    stream_frame_round_trip,
    assembler_in_order,
    assembler_gapped
);
criterion_main!(benches);
