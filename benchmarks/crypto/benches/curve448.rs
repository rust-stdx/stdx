use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use crypto::curve448::{ed448, x448};

fn curve448(c: &mut Criterion) {
    let seed = [0x5au8; 57];
    let key = ed448::SecretKey::from_bytes(&seed);
    let public_key = key.public_key();
    let message = [0xa5u8; 64];
    let signature = key.sign(&message);

    let mixed_order = hex::decode_array::<57>(
        b"13b6714c7a5f53101bbec88f2f17cd30f42e37fae363a5474efb4197ed6005df5861ae178a0c2c16ad378b7befed0d0904b7ced35e9f674180",
    )
    .unwrap();

    let x_secret = x448::SecretKey::from_bytes(&[0x33u8; 56]);
    let x_public = x_secret.public_key();

    c.bench_function("curve448/ed448/keygen", |b| {
        b.iter(|| ed448::SecretKey::from_bytes(black_box(&seed)));
    });
    c.bench_function("curve448/ed448/sign", |b| {
        b.iter(|| key.sign(black_box(&message)));
    });
    c.bench_function("curve448/ed448/verify", |b| {
        b.iter(|| black_box(public_key.verify(black_box(&message), black_box(&signature)).is_ok()));
    });
    c.bench_function("curve448/ed448/parse_public", |b| {
        b.iter(|| ed448::PublicKey::from_bytes(black_box(&public_key.to_bytes())));
    });
    c.bench_function("curve448/ed448/parse_mixed_order", |b| {
        b.iter(|| ed448::PublicKey::from_bytes(black_box(&mixed_order)));
    });
    c.bench_function("curve448/x448/keygen", |b| {
        b.iter(|| x448::SecretKey::from_bytes(black_box(&[0x33u8; 56])));
    });
    c.bench_function("curve448/x448/ecdh", |b| {
        b.iter(|| x_secret.ecdh(black_box(&x_public)));
    });
    c.bench_function("curve448/ed448_to_x448", |b| {
        b.iter(|| x448::PublicKey::try_from(black_box(&public_key)));
    });
}

criterion_group!(benches, curve448);
criterion_main!(benches);
