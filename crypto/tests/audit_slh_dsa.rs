//! Cross-check SLH-DSA against the OpenSSL 3.5 command-line implementation.
//!
//! The test is skipped cleanly when `openssl` is unavailable or was built
//! without SLH-DSA. OpenSSL is asked to generate a key from the same three
//! FIPS 205 seeds, sign deterministically, and verify a signature produced by
//! this crate.

#![cfg(all(feature = "std", not(target_arch = "wasm32")))]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use crypto::slh_dsa::{
    SlhDsaSha2_128fSecretKey, SlhDsaSha2_256fSecretKey, SlhDsaShake_128fSecretKey, SlhDsaShake_256fSecretKey,
};

fn openssl_supports(algorithm: &str) -> bool {
    let Ok(output) = Command::new("openssl").args(["list", "-signature-algorithms"]).output() else {
        return false;
    };
    return String::from_utf8_lossy(&output.stdout).contains(algorithm);
}

fn run_openssl(args: &[&str]) -> bool {
    return Command::new("openssl")
        .args(args)
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
}

fn temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("stdx-slhdsa-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    return dir;
}

fn spki(oid: &[u8], public_key: &[u8]) -> Vec<u8> {
    // AlgorithmIdentifier: SEQUENCE { OID }, parameters absent.
    let mut algorithm = vec![0x30, 0x0b, 0x06, 0x09];
    algorithm.extend_from_slice(oid);

    // BIT STRING with zero unused bits.
    let mut bit_string = vec![0x03, (public_key.len() + 1) as u8, 0x00];
    bit_string.extend_from_slice(public_key);

    let content_len = algorithm.len() + bit_string.len();
    assert!(content_len < 128, "SPKI length needs long-form DER");
    let mut der = vec![0x30, content_len as u8];
    der.extend_from_slice(&algorithm);
    der.extend_from_slice(&bit_string);
    return der;
}

fn check_one<Key>(dir: &Path, algorithm: &str, seed: &[u8]) -> bool
where
    Key: SecretKeyLike,
{
    let key = Key::from_seed(seed);
    let public = key.public_key_bytes();
    let message = b"OpenSSL SLH-DSA interop";
    let local_signature = key.deterministic_bytes(message);

    let key_path = dir.join("key.pem");
    let msg_path = dir.join("msg.bin");
    let sig_path = dir.join("sig.bin");
    let pub_path = dir.join("pub.der");
    let local_sig_path = dir.join("local.sig");

    let hex_seed = hex::encode(seed);
    if !run_openssl(&[
        "genpkey",
        "-algorithm",
        algorithm,
        "-pkeyopt",
        &format!("hexseed:{hex_seed}"),
        "-out",
        key_path.to_str().unwrap(),
    ]) {
        eprintln!("skipping {algorithm}: openssl genpkey failed");
        return false;
    }

    fs::write(&msg_path, message).unwrap();
    if !run_openssl(&[
        "pkeyutl",
        "-sign",
        "-inkey",
        key_path.to_str().unwrap(),
        "-rawin",
        "-in",
        msg_path.to_str().unwrap(),
        "-out",
        sig_path.to_str().unwrap(),
        "-pkeyopt",
        "deterministic:1",
    ]) {
        eprintln!("skipping {algorithm}: openssl deterministic signing failed");
        return false;
    }

    let openssl_signature = fs::read(&sig_path).unwrap();
    assert_eq!(
        openssl_signature.as_slice(),
        local_signature.as_slice(),
        "{algorithm}: deterministic signatures differ"
    );

    let oid = Key::oid();
    fs::write(&pub_path, spki(oid, &public)).unwrap();
    fs::write(&local_sig_path, &local_signature).unwrap();
    assert!(
        run_openssl(&[
            "pkeyutl",
            "-verify",
            "-pubin",
            "-inkey",
            pub_path.to_str().unwrap(),
            "-keyform",
            "DER",
            "-rawin",
            "-in",
            msg_path.to_str().unwrap(),
            "-sigfile",
            local_sig_path.to_str().unwrap(),
        ]),
        "{algorithm}: OpenSSL rejected our signature"
    );

    return true;
}

trait SecretKeyLike {
    fn from_seed(seed: &[u8]) -> Self;
    fn public_key_bytes(&self) -> Vec<u8>;
    fn deterministic_bytes(&self, message: &[u8]) -> Vec<u8>;
    fn oid() -> &'static [u8];
}

macro_rules! impl_secret_key_like {
    ($ty:ty, $seed_size:expr, $n:expr, $sig_size:expr) => {
        impl SecretKeyLike for $ty {
            fn from_seed(seed: &[u8]) -> Self {
                let seed: &[u8; $seed_size] = seed.try_into().unwrap();
                return <$ty>::new(seed);
            }

            fn public_key_bytes(&self) -> Vec<u8> {
                return self.public_key().to_bytes().to_vec();
            }

            fn deterministic_bytes(&self, message: &[u8]) -> Vec<u8> {
                let public = self.public_key().to_bytes();
                let rand: [u8; $n] = public[..$n].try_into().unwrap();
                let mut signature = [0u8; $sig_size];
                self.sign_with_rand_into(&mut signature, message, b"", &rand)
                    .unwrap();
                return signature.to_vec();
            }

            fn oid() -> &'static [u8] {
                return <$ty>::PARAMETER_SET.oid();
            }
        }
    };
}

impl_secret_key_like!(SlhDsaSha2_128fSecretKey, 48, 16, 17_088);
impl_secret_key_like!(SlhDsaSha2_256fSecretKey, 96, 32, 49_856);
impl_secret_key_like!(SlhDsaShake_128fSecretKey, 48, 16, 17_088);
impl_secret_key_like!(SlhDsaShake_256fSecretKey, 96, 32, 49_856);

macro_rules! interop_test {
    ($name:ident, $ty:ty, $algorithm:literal, $seed_size:expr) => {
        #[test]
        fn $name() {
            if !openssl_supports($algorithm) {
                eprintln!("skipping {}: openssl lacks SLH-DSA support", $algorithm);
                return;
            }
            let dir = temp_dir();
            let seed = [0x11u8; $seed_size];
            let result = check_one::<$ty>(&dir, $algorithm, &seed);
            let _ = fs::remove_dir_all(&dir);
            assert!(result);
        }
    };
}

interop_test!(openssl_sha2_128f, SlhDsaSha2_128fSecretKey, "SLH-DSA-SHA2-128f", 48);
interop_test!(openssl_sha2_256f, SlhDsaSha2_256fSecretKey, "SLH-DSA-SHA2-256f", 96);
interop_test!(openssl_shake_128f, SlhDsaShake_128fSecretKey, "SLH-DSA-SHAKE-128f", 48);
interop_test!(openssl_shake_256f, SlhDsaShake_256fSecretKey, "SLH-DSA-SHAKE-256f", 96);

#[test]
fn malformed_inputs_do_not_panic() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use crypto::slh_dsa::{
        SLH_DSA_SHA2_128F_PUBLIC_KEY_SIZE, SLH_DSA_SHA2_128F_SECRET_KEY_SIZE, SLH_DSA_SHA2_128F_SIGNATURE_SIZE,
        SlhDsaSha2_128fPublicKey, SlhDsaSha2_128fSecretKey,
    };

    let seed = [0x21u8; 48];
    let key = SlhDsaSha2_128fSecretKey::new(&seed);
    let public = key.public_key();

    let no_panic = |f: &dyn Fn()| {
        assert!(catch_unwind(AssertUnwindSafe(f)).is_ok());
    };

    for len in [
        0usize,
        1,
        15,
        16,
        17,
        100,
        SLH_DSA_SHA2_128F_SIGNATURE_SIZE - 1,
        SLH_DSA_SHA2_128F_SIGNATURE_SIZE,
        SLH_DSA_SHA2_128F_SIGNATURE_SIZE + 1,
    ] {
        let bytes = vec![0xa5u8; len];
        no_panic(&|| {
            let _ = public.verify_slice(b"message", &bytes, b"");
        });
        no_panic(&|| {
            let _ = SlhDsaSha2_128fSecretKey::try_from(bytes.as_slice());
        });
        no_panic(&|| {
            let _ = SlhDsaSha2_128fPublicKey::try_from(bytes.as_slice());
        });
    }

    no_panic(&|| {
        let key = SlhDsaSha2_128fSecretKey::from_bytes(&[0u8; SLH_DSA_SHA2_128F_SECRET_KEY_SIZE]);
        let public = key.public_key().to_bytes();
        let rand: [u8; 16] = public[..16].try_into().unwrap();
        let mut signature = [0u8; SLH_DSA_SHA2_128F_SIGNATURE_SIZE];
        let _ = key.sign_with_rand_into(&mut signature, b"", &[0u8; 256], &rand);
    });
    no_panic(&|| {
        let _ = SlhDsaSha2_128fPublicKey::from_bytes(&[0u8; SLH_DSA_SHA2_128F_PUBLIC_KEY_SIZE]).verify_slice(
            b"",
            &[0u8; SLH_DSA_SHA2_128F_SIGNATURE_SIZE],
            b"",
        );
    });
}
