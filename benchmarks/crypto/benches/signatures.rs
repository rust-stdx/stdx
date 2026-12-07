use std::{hint::black_box, time::Duration};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use crypto::{
    curve448::ed448::SecretKey as Ed448SecretKey,
    curve25519::ed25519::SecretKey,
    mldsa::{
        MlDsa44Ed25519Sha512SecretKey, MlDsa44SecretKey, MlDsa65Ed25519Sha512SecretKey, MlDsa65SecretKey,
        MlDsa87Ed448Shake256SecretKey, MlDsa87SecretKey,
    },
    p256, p384, p521,
    slh_dsa::{
        SlhDsaSha2_128sSecretKey, SlhDsaSha2_256sSecretKey, SlhDsaShake_256fSecretKey, SlhDsaShake_256sSecretKey,
    },
};

const DATA_SIZES: &[usize] = &[64, 1024, 64 * 1024, 1024 * 1024];

fn bench_sign(c: &mut Criterion) {
    let ed25519_sk = black_box(SecretKey::generate().unwrap());
    let ed448_sk = black_box(Ed448SecretKey::generate().unwrap());
    let p256_sk = black_box(p256::SecretKey::generate().unwrap());
    let p384_sk = black_box(p384::SecretKey::generate().unwrap());
    let p521_sk = black_box(p521::SecretKey::generate().unwrap());
    let mldsa44_sk = MlDsa44SecretKey::new(&[0u8; 32]);
    let mldsa65_sk = MlDsa65SecretKey::new(&[0u8; 32]);
    let mldsa87_sk = MlDsa87SecretKey::new(&[0u8; 32]);
    let mldsa44_ed25519_sk = MlDsa44Ed25519Sha512SecretKey::new(&[0u8; 64]);
    let mldsa65_ed25519_sk = MlDsa65Ed25519Sha512SecretKey::new(&[0u8; 64]);
    let mldsa87_ed448_sk = MlDsa87Ed448Shake256SecretKey::new(&[0u8; 89]);
    let slh_sha2_128s_sk = SlhDsaSha2_128sSecretKey::new(&[0u8; 48]);
    let slh_sha2_128s_rand: [u8; 16] = slh_sha2_128s_sk.seed()[32..].try_into().unwrap();
    let slh_sha2_256s_sk = SlhDsaSha2_256sSecretKey::new(&[0u8; 96]);
    let slh_sha2_256s_rand: [u8; 32] = slh_sha2_256s_sk.seed()[64..].try_into().unwrap();
    let slh_shake_256s_sk = SlhDsaShake_256sSecretKey::new(&[0u8; 96]);
    let slh_shake_256s_rand: [u8; 32] = slh_shake_256s_sk.seed()[64..].try_into().unwrap();
    let slh_shake_256f_sk = SlhDsaShake_256fSecretKey::new(&[0u8; 96]);
    let slh_shake_256f_rand: [u8; 32] = slh_shake_256f_sk.seed()[64..].try_into().unwrap();

    for &size in DATA_SIZES {
        let mut group = c.benchmark_group(format!("sign/{size}"));
        group.throughput(Throughput::Bytes(size as u64));

        let data = vec![0xA5_u8; size];
        let data_slice = data.as_slice();

        group.bench_with_input(BenchmarkId::from_parameter("Ed25519"), data_slice, |b, data| {
            b.iter(|| {
                let signature = ed25519_sk.sign(black_box(data));
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("Ed448"), data_slice, |b, data| {
            b.iter(|| {
                let signature = ed448_sk.sign(black_box(data));
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ECDSA-P256"), data_slice, |b, data| {
            b.iter(|| {
                let signature = p256_sk.sign(black_box(data)).unwrap();
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ECDSA-P384"), data_slice, |b, data| {
            b.iter(|| {
                let signature = p384_sk.sign(black_box(data)).unwrap();
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ECDSA-P521"), data_slice, |b, data| {
            b.iter(|| {
                let signature = p521_sk.sign(black_box(data)).unwrap();
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ML-DSA-44"), data_slice, |b, data| {
            b.iter(|| {
                let signature = mldsa44_sk.sign(black_box(data), &[]).unwrap();
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ML-DSA-65"), data_slice, |b, data| {
            b.iter(|| {
                let signature = mldsa65_sk.sign(black_box(data), &[]).unwrap();
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ML-DSA-87"), data_slice, |b, data| {
            b.iter(|| {
                let signature = mldsa87_sk.sign(black_box(data), &[]).unwrap();
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("MLDSA44-Ed25519-SHA512"), data_slice, |b, data| {
            b.iter(|| {
                let signature = mldsa44_ed25519_sk.sign(black_box(data), &[]).unwrap();
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("MLDSA65-Ed25519-SHA512"), data_slice, |b, data| {
            b.iter(|| {
                let signature = mldsa65_ed25519_sk.sign(black_box(data), &[]).unwrap();
                black_box(signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("MLDSA87-Ed448-SHAKE256"), data_slice, |b, data| {
            b.iter(|| {
                let signature = mldsa87_ed448_sk.sign(black_box(data), &[]).unwrap();
                black_box(signature);
            });
        });

        // SLH-DSA signing is much slower than the other algorithms, especially
        // for the `s` variants. Keep the existing algorithms at their default
        // Criterion settings and reduce the sampling only for these entries.
        group.sample_size(10);
        group.warm_up_time(Duration::from_millis(500));
        group.measurement_time(Duration::from_secs(2));

        group.bench_with_input(BenchmarkId::from_parameter("SLH-DSA-SHA2-128s"), data_slice, |b, data| {
            let mut signature = [0u8; SlhDsaSha2_128sSecretKey::SIGNATURE_SIZE];
            b.iter(|| {
                slh_sha2_128s_sk
                    .sign_with_rand_into(&mut signature, black_box(data), b"", &slh_sha2_128s_rand)
                    .unwrap();
                black_box(&signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("SLH-DSA-SHA2-256s"), data_slice, |b, data| {
            let mut signature = [0u8; SlhDsaSha2_256sSecretKey::SIGNATURE_SIZE];
            b.iter(|| {
                slh_sha2_256s_sk
                    .sign_with_rand_into(&mut signature, black_box(data), b"", &slh_sha2_256s_rand)
                    .unwrap();
                black_box(&signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("SLH-DSA-SHAKE-256s"), data_slice, |b, data| {
            let mut signature = [0u8; SlhDsaShake_256sSecretKey::SIGNATURE_SIZE];
            b.iter(|| {
                slh_shake_256s_sk
                    .sign_with_rand_into(&mut signature, black_box(data), b"", &slh_shake_256s_rand)
                    .unwrap();
                black_box(&signature);
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("SLH-DSA-SHAKE-256f"), data_slice, |b, data| {
            let mut signature = [0u8; SlhDsaShake_256fSecretKey::SIGNATURE_SIZE];
            b.iter(|| {
                slh_shake_256f_sk
                    .sign_with_rand_into(&mut signature, black_box(data), b"", &slh_shake_256f_rand)
                    .unwrap();
                black_box(&signature);
            });
        });

        group.finish();
    }
}

fn bench_verify(c: &mut Criterion) {
    let ed25519_sk = black_box(SecretKey::generate().unwrap());
    let ed25519_pk = black_box(ed25519_sk.public_key());

    let ed448_sk = black_box(Ed448SecretKey::generate().unwrap());
    let ed448_pk = black_box(ed448_sk.public_key());

    let p256_sk = black_box(p256::SecretKey::generate().unwrap());
    let p256_pk = p256_sk.public_key();
    let p384_sk = black_box(p384::SecretKey::generate().unwrap());
    let p384_pk = p384_sk.public_key();
    let p521_sk = black_box(p521::SecretKey::generate().unwrap());
    let p521_pk = p521_sk.public_key();

    let mldsa44_sk = MlDsa44SecretKey::new(&[0u8; 32]);
    let mldsa44_pk = mldsa44_sk.public_key();
    let mldsa65_sk = MlDsa65SecretKey::new(&[0u8; 32]);
    let mldsa65_pk = mldsa65_sk.public_key();
    let mldsa87_sk = MlDsa87SecretKey::new(&[0u8; 32]);
    let mldsa87_pk = mldsa87_sk.public_key();
    let mldsa44_ed25519_sk = MlDsa44Ed25519Sha512SecretKey::new(&[0u8; 64]);
    let mldsa44_ed25519_pk = mldsa44_ed25519_sk.public_key();
    let mldsa65_ed25519_sk = MlDsa65Ed25519Sha512SecretKey::new(&[0u8; 64]);
    let mldsa65_ed25519_pk = mldsa65_ed25519_sk.public_key();
    let mldsa87_ed448_sk = MlDsa87Ed448Shake256SecretKey::new(&[0u8; 89]);
    let mldsa87_ed448_pk = mldsa87_ed448_sk.public_key();
    let slh_sha2_128s_sk = SlhDsaSha2_128sSecretKey::new(&[0u8; 48]);
    let slh_sha2_128s_pk = slh_sha2_128s_sk.public_key();
    let slh_sha2_128s_rand: [u8; 16] = slh_sha2_128s_sk.seed()[32..].try_into().unwrap();
    let slh_sha2_256s_sk = SlhDsaSha2_256sSecretKey::new(&[0u8; 96]);
    let slh_sha2_256s_pk = slh_sha2_256s_sk.public_key();
    let slh_sha2_256s_rand: [u8; 32] = slh_sha2_256s_sk.seed()[64..].try_into().unwrap();
    let slh_shake_256s_sk = SlhDsaShake_256sSecretKey::new(&[0u8; 96]);
    let slh_shake_256s_pk = slh_shake_256s_sk.public_key();
    let slh_shake_256s_rand: [u8; 32] = slh_shake_256s_sk.seed()[64..].try_into().unwrap();
    let slh_shake_256f_sk = SlhDsaShake_256fSecretKey::new(&[0u8; 96]);
    let slh_shake_256f_pk = slh_shake_256f_sk.public_key();
    let slh_shake_256f_rand: [u8; 32] = slh_shake_256f_sk.seed()[64..].try_into().unwrap();

    for &size in DATA_SIZES {
        let mut group = c.benchmark_group(format!("verify/{size}"));
        group.throughput(Throughput::Bytes(size as u64));

        let data = vec![0xA5_u8; size];
        let data_slice = data.as_slice();

        group.bench_with_input(BenchmarkId::from_parameter("Ed25519"), data_slice, |b, data| {
            let signature = ed25519_sk.sign(data);
            b.iter(|| {
                black_box(ed25519_pk.verify(black_box(data), black_box(&signature)).is_ok());
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("Ed448"), data_slice, |b, data| {
            let signature = ed448_sk.sign(data);
            b.iter(|| {
                black_box(ed448_pk.verify(black_box(data), black_box(&signature)).is_ok());
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ECDSA-P256"), data_slice, |b, data| {
            let signature = p256_sk.sign(data).unwrap();
            b.iter(|| {
                black_box(p256_pk.verify(black_box(data), black_box(&signature)).is_ok());
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ECDSA-P384"), data_slice, |b, data| {
            let signature = p384_sk.sign(data).unwrap();
            b.iter(|| {
                black_box(p384_pk.verify(black_box(data), black_box(&signature)).is_ok());
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ECDSA-P521"), data_slice, |b, data| {
            let signature = p521_sk.sign(data).unwrap();
            b.iter(|| {
                black_box(p521_pk.verify(black_box(data), black_box(&signature)).is_ok());
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ML-DSA-44"), data_slice, |b, data| {
            let signature = mldsa44_sk.sign(data, &[]).unwrap();
            b.iter(|| {
                black_box(mldsa44_pk.verify(black_box(data), black_box(&signature), &[]).is_ok());
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ML-DSA-65"), data_slice, |b, data| {
            let signature = mldsa65_sk.sign(data, &[]).unwrap();
            b.iter(|| {
                black_box(mldsa65_pk.verify(black_box(data), black_box(&signature), &[]).is_ok());
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("ML-DSA-87"), data_slice, |b, data| {
            let signature = mldsa87_sk.sign(data, &[]).unwrap();
            b.iter(|| {
                black_box(mldsa87_pk.verify(black_box(data), black_box(&signature), &[]).is_ok());
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("MLDSA44-Ed25519-SHA512"), data_slice, |b, data| {
            let signature = mldsa44_ed25519_sk.sign(data, &[]).unwrap();
            b.iter(|| {
                black_box(
                    mldsa44_ed25519_pk
                        .verify(black_box(data), black_box(&signature), &[])
                        .is_ok(),
                );
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("MLDSA65-Ed25519-SHA512"), data_slice, |b, data| {
            let signature = mldsa65_ed25519_sk.sign(data, &[]).unwrap();
            b.iter(|| {
                black_box(
                    mldsa65_ed25519_pk
                        .verify(black_box(data), black_box(&signature), &[])
                        .is_ok(),
                );
            });
        });

        group.bench_with_input(BenchmarkId::from_parameter("MLDSA87-Ed448-SHAKE256"), data_slice, |b, data| {
            let signature = mldsa87_ed448_sk.sign(data, &[]).unwrap();
            b.iter(|| {
                black_box(
                    mldsa87_ed448_pk
                        .verify(black_box(data), black_box(&signature), &[])
                        .is_ok(),
                );
            });
        });

        // See the matching comment in `bench_sign`: SLH-DSA is much slower,
        // so the reduced sampling applies only to these entries.
        group.sample_size(10);
        group.warm_up_time(Duration::from_millis(500));
        group.measurement_time(Duration::from_secs(2));

        let mut slh_sha2_128s_sig = [0u8; SlhDsaSha2_128sSecretKey::SIGNATURE_SIZE];
        slh_sha2_128s_sk
            .sign_with_rand_into(&mut slh_sha2_128s_sig, data_slice, b"", &slh_sha2_128s_rand)
            .unwrap();
        group.bench_with_input(BenchmarkId::from_parameter("SLH-DSA-SHA2-128s"), data_slice, |b, data| {
            b.iter(|| {
                black_box(
                    slh_sha2_128s_pk
                        .verify(black_box(data), black_box(&slh_sha2_128s_sig), b"")
                        .is_ok(),
                );
            });
        });

        let mut slh_sha2_256s_sig = [0u8; SlhDsaSha2_256sSecretKey::SIGNATURE_SIZE];
        slh_sha2_256s_sk
            .sign_with_rand_into(&mut slh_sha2_256s_sig, data_slice, b"", &slh_sha2_256s_rand)
            .unwrap();
        group.bench_with_input(BenchmarkId::from_parameter("SLH-DSA-SHA2-256s"), data_slice, |b, data| {
            b.iter(|| {
                black_box(
                    slh_sha2_256s_pk
                        .verify(black_box(data), black_box(&slh_sha2_256s_sig), b"")
                        .is_ok(),
                );
            });
        });

        let mut slh_shake_256s_sig = [0u8; SlhDsaShake_256sSecretKey::SIGNATURE_SIZE];
        slh_shake_256s_sk
            .sign_with_rand_into(&mut slh_shake_256s_sig, data_slice, b"", &slh_shake_256s_rand)
            .unwrap();
        group.bench_with_input(BenchmarkId::from_parameter("SLH-DSA-SHAKE-256s"), data_slice, |b, data| {
            b.iter(|| {
                black_box(
                    slh_shake_256s_pk
                        .verify(black_box(data), black_box(&slh_shake_256s_sig), b"")
                        .is_ok(),
                );
            });
        });

        let mut slh_shake_256f_sig = [0u8; SlhDsaShake_256fSecretKey::SIGNATURE_SIZE];
        slh_shake_256f_sk
            .sign_with_rand_into(&mut slh_shake_256f_sig, data_slice, b"", &slh_shake_256f_rand)
            .unwrap();
        group.bench_with_input(BenchmarkId::from_parameter("SLH-DSA-SHAKE-256f"), data_slice, |b, data| {
            b.iter(|| {
                black_box(
                    slh_shake_256f_pk
                        .verify(black_box(data), black_box(&slh_shake_256f_sig), b"")
                        .is_ok(),
                );
            });
        });

        group.finish();
    }
}

fn bench_ecdh(c: &mut Criterion) {
    let p256_sk = black_box(p256::SecretKey::generate().unwrap());
    let p256_peer = p256::SecretKey::generate().unwrap().public_key();
    let p384_sk = black_box(p384::SecretKey::generate().unwrap());
    let p384_peer = p384::SecretKey::generate().unwrap().public_key();
    let p521_sk = black_box(p521::SecretKey::generate().unwrap());
    let p521_peer = p521::SecretKey::generate().unwrap().public_key();

    let mut group = c.benchmark_group("ecdh");
    group.bench_function("ECDH-P256", |b| {
        b.iter(|| black_box(p256_sk.ecdh(black_box(&p256_peer)).unwrap()));
    });
    group.bench_function("ECDH-P384", |b| {
        b.iter(|| black_box(p384_sk.ecdh(black_box(&p384_peer)).unwrap()));
    });
    group.bench_function("ECDH-P521", |b| {
        b.iter(|| black_box(p521_sk.ecdh(black_box(&p521_peer)).unwrap()));
    });
    group.finish();
}

fn bench_mldsa_keygen(c: &mut Criterion) {
    let seed = [0u8; 32];
    let mut group = c.benchmark_group("mldsa-keygen");
    group.bench_function("ML-DSA-44", |b| {
        b.iter(|| black_box(MlDsa44SecretKey::new(&seed)));
    });
    group.bench_function("ML-DSA-65", |b| {
        b.iter(|| black_box(MlDsa65SecretKey::new(&seed)));
    });
    group.bench_function("ML-DSA-87", |b| {
        b.iter(|| black_box(MlDsa87SecretKey::new(&seed)));
    });
    group.bench_function("MLDSA44-Ed25519-SHA512", |b| {
        let seed = [0u8; 64];
        b.iter(|| black_box(MlDsa44Ed25519Sha512SecretKey::new(&seed)));
    });
    group.bench_function("MLDSA65-Ed25519-SHA512", |b| {
        let seed = [0u8; 64];
        b.iter(|| black_box(MlDsa65Ed25519Sha512SecretKey::new(&seed)));
    });
    group.bench_function("MLDSA87-Ed448-SHAKE256", |b| {
        let seed = [0u8; 89];
        b.iter(|| black_box(MlDsa87Ed448Shake256SecretKey::new(&seed)));
    });
    group.finish();
}

criterion_group!(benches, bench_sign, bench_verify, bench_ecdh, bench_mldsa_keygen);
criterion_main!(benches);
