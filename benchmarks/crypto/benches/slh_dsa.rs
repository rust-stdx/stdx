use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use crypto::slh_dsa::*;

macro_rules! bench_set {
    ($group:expr, $name:literal, $ty:ty, $n:expr) => {{
        let seed = [0u8; <$ty>::SEED_SIZE];
        let key = <$ty>::new(&seed);
        let public = key.public_key();
        let message = [0x5au8; 64];
        let rand: [u8; $n] = key.seed()[2 * $n..].try_into().unwrap();
        let mut signature = [0u8; <$ty>::SIGNATURE_SIZE];
        key.sign_with_rand_into(&mut signature, &message, b"", &rand).unwrap();

        $group.bench_function(concat!($name, "/keygen"), |b| {
            b.iter(|| {
                let key = <$ty>::new(black_box(&seed));
                black_box(key);
            });
        });
        $group.bench_function(concat!($name, "/sign"), |b| {
            b.iter(|| {
                key.sign_with_rand_into(&mut signature, black_box(&message), b"", &rand)
                    .unwrap();
                black_box(&signature);
            });
        });
        $group.bench_function(concat!($name, "/verify"), |b| {
            b.iter(|| {
                black_box(public.verify(black_box(&message), black_box(&signature), b"").is_ok());
            });
        });
    }};
}

fn bench_slh_dsa(c: &mut Criterion) {
    let mut group = c.benchmark_group("slh_dsa");
    group.sample_size(10);

    bench_set!(group, "SHA2-128s", SlhDsaSha2_128sSecretKey, 16);
    bench_set!(group, "SHA2-128f", SlhDsaSha2_128fSecretKey, 16);
    bench_set!(group, "SHA2-192s", SlhDsaSha2_192sSecretKey, 24);
    bench_set!(group, "SHA2-192f", SlhDsaSha2_192fSecretKey, 24);
    bench_set!(group, "SHA2-256s", SlhDsaSha2_256sSecretKey, 32);
    bench_set!(group, "SHA2-256f", SlhDsaSha2_256fSecretKey, 32);
    bench_set!(group, "SHAKE-128s", SlhDsaShake_128sSecretKey, 16);
    bench_set!(group, "SHAKE-128f", SlhDsaShake_128fSecretKey, 16);
    bench_set!(group, "SHAKE-192s", SlhDsaShake_192sSecretKey, 24);
    bench_set!(group, "SHAKE-192f", SlhDsaShake_192fSecretKey, 24);
    bench_set!(group, "SHAKE-256s", SlhDsaShake_256sSecretKey, 32);
    bench_set!(group, "SHAKE-256f", SlhDsaShake_256fSecretKey, 32);

    group.finish();
}

criterion_group!(benches, bench_slh_dsa);
criterion_main!(benches);
