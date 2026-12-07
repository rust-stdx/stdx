//! Password-based file encryption, as a command-line tool.
//!
//! `crypt` encrypts a file with a password and decrypts it again. The file
//! format is designed so that the encrypted size reveals only a Padmé size
//! class rather than the exact plaintext length.
//!
//! # Usage
//!
//! ```text
//! crypt <encrypt|decrypt> <in> <out>
//! ```
//!
//! The password is read from the terminal without echo. When encrypting it is
//! requested twice. The input and output paths must differ; both files are
//! processed in full, so large inputs are held in memory.
//!
//! # Scheme
//!
//! Encryption draws a fresh 32-byte random nonce seed and derives an Argon2id
//! root key from the password and a salt derived from that seed. The root key
//! is expanded with SHAKE256 into domain-separated subkeys for the two AEADs.
//! The plaintext is padded and then encrypted with AEGIS-256, and the result is
//! wrapped once more with XChaCha20-Poly1305. Both layers use a distinct,
//! seed-derived nonce.
//!
//! The output file is:
//!
//! ```text
//! nonce_seed (32) || XChaCha20-Poly1305( AEGIS-256( padding_size || plaintext || padding ) )
//! ```
//!
//! `padding_size` is a little-endian `u64` holding the number of padding
//! bytes. The padding is random data sized so that the plaintext plus padding
//! region matches [`padme::padded_len`], which hides the exact plaintext
//! length behind a small number of size classes. Length hiding only concerns
//! the size; the padding bytes themselves are inside both authenticated layers
//! and are discarded on decryption.
//!
//! # Security notes
//!
//! * The password is the only secret. An attacker holding the encrypted file
//!   can try passwords offline, so use a strong, unique password.
//! * Argon2id is deliberately expensive (about 1 GiB of memory and 8 passes by
//!   default) to slow down guessing.
//! * The tool provides confidentiality and integrity, not deniability: a wrong
//!   password or a modified file fails authentication instead of producing
//!   garbled plaintext.

use std::{env, fs, process};

use crypto::{Aead, Xof, aegis::Aegis256, chacha::XChaCha20Poly1305, sha3::Shake256};
use random::{Rng, SystemRng, TryRng};
use zeroize::{Zeroize, Zeroizing};

const KEY_LENGTH: usize = 32;
const NONCE_SEED_LENGTH: usize = 32;
const PADDING_SIZE_LENGTH: usize = size_of::<u64>();

const KDF_INFO_XCHACHA20_POLY1305_KEY: &str = "crypt XChaCha20-Poly1305 key";
const KDF_INFO_XCHACHA20_POLY1305_NONCE: &str = "crypt XChaCha20-Poly1305 nonce";
const XCHACHA20_POLY1305_NONCE_LENGTH: usize = 24;

const KDF_INFO_AEGIS256_KEY: &str = "crypt AEGIS-256 key";
const KDF_INFO_AEGIS256_NONCE: &str = "crypt AEGIS-256 nonce";
const AEGIS256_NONCE_LENGTH: usize = 32;
const AEGIS256_TAG_LENGTH: usize = 32;

const ARGON2_SALT_LENGTH: usize = 32;
const ARGON2_ITERATIONS: u32 = 8;
const ARGON2_MEMORY_KB: u32 = 1024 * 1024; // 1 GiB
const ARGON2_LANES: u32 = 4;
const KDF_INFO_ARGON2_SALT: &str = "crypt Argon2 salt";

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 4 {
        print_help_and_exit(1);
    }

    let action = &args[1];
    let file_in = &args[2];
    let file_out = &args[3];

    let (confirm_password, encrypt_mode) = match action.as_str() {
        "encrypt" => (true, true),
        "decrypt" => (false, false),
        _ => print_help_and_exit(1),
    };

    let mut password = match ask_for_password(confirm_password) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Error: {e}");
            process::exit(1);
        }
    };

    let fn_ptr: fn(&[u8], &[u8]) -> Result<Vec<u8>, String> = if encrypt_mode { encrypt } else { decrypt };
    let result = process_file(password.as_bytes(), file_in, file_out, fn_ptr);
    password.zeroize();

    if let Err(e) = result {
        eprintln!("Error: {e}");
        process::exit(1);
    }
}

fn process_file(
    password: &[u8],
    file_in: &str,
    file_out: &str,
    f: fn(&[u8], &[u8]) -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    if file_in == file_out {
        return Err("input file can't be the same as output file".to_string());
    }

    let mut data_in = fs::read(file_in).map_err(|e| format!("error reading [{file_in}]: {e}"))?;

    let mut data_out = f(password, &data_in)?;

    let write_result = fs::write(file_out, &data_out).map_err(|e| format!("error writing to [{file_out}]: {e}"));

    data_in.zeroize();
    data_out.zeroize();

    write_result
}

/// Production Argon2id parameters used by the CLI.
fn production_params() -> crypto::argon2::Params {
    crypto::argon2::Params {
        iterations: ARGON2_ITERATIONS,
        memory: ARGON2_MEMORY_KB,
        parallelism: ARGON2_LANES,
    }
}

/// Pads `plaintext` for the inner encryption layer.
///
/// The returned buffer is `padding_size (u64 LE) || plaintext || padding`,
/// where the padding length comes from [`padme`] and the padding bytes are
/// random. Returns an error if the padded length cannot be represented.
fn pad(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let padding_len = padme::padding_len(plaintext.len());

    let total_len = plaintext
        .len()
        .checked_add(PADDING_SIZE_LENGTH)
        .and_then(|len| len.checked_add(padding_len))
        .ok_or_else(|| "plaintext is too large to pad".to_string())?;

    let mut padded = vec![0u8; total_len];
    padded[..PADDING_SIZE_LENGTH].copy_from_slice(&(padding_len as u64).to_le_bytes());
    padded[PADDING_SIZE_LENGTH..PADDING_SIZE_LENGTH + plaintext.len()].copy_from_slice(plaintext);

    random::thread_rng().fill_bytes(&mut padded[PADDING_SIZE_LENGTH + plaintext.len()..]);

    Ok(padded)
}

/// Strips the padding added by [`pad`].
///
/// The AEAD layer has already authenticated the buffer, so the padding
/// contents are not inspected; only the encoded length is used. Returns an
/// error if the buffer is too short to contain the size or if the size points
/// outside the buffer.
fn unpad(padded: &[u8]) -> Result<&[u8], String> {
    let header = padded
        .get(..PADDING_SIZE_LENGTH)
        .ok_or_else(|| "decrypted data is too short to contain the padding size".to_string())?;
    let padding_len = u64::from_le_bytes(header.try_into().unwrap());
    let padding_len =
        usize::try_from(padding_len).map_err(|_| "decrypted data has an invalid padding size".to_string())?;

    let data_end = padded
        .len()
        .checked_sub(padding_len)
        .filter(|&end| end >= PADDING_SIZE_LENGTH)
        .ok_or_else(|| "decrypted data has an invalid padding size".to_string())?;

    Ok(&padded[PADDING_SIZE_LENGTH..data_end])
}

// Returns nonce_seed (32 bytes) || xchacha20_poly1305_ciphertext
//
// xchacha20_poly1305_nonce = derive_key(nonce_seed, "...", 24)
// aegis256_nonce           = derive_key(nonce_seed, "...", 32)
// argon2_salt              = derive_key(nonce_seed, "...", 32)
fn encrypt(password: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    encrypt_with_params(password, plaintext, &production_params())
}

/// Encrypt `plaintext` with `password` using explicit Argon2id parameters.
fn encrypt_with_params(password: &[u8], plaintext: &[u8], params: &crypto::argon2::Params) -> Result<Vec<u8>, String> {
    let mut nonce_seed = [0u8; NONCE_SEED_LENGTH];
    SystemRng
        .try_fill_bytes(&mut nonce_seed)
        .map_err(|error| format!("failed to obtain system entropy: {error}"))?;

    let xchacha20_nonce = derive_key::<XCHACHA20_POLY1305_NONCE_LENGTH>(&nonce_seed, KDF_INFO_XCHACHA20_POLY1305_NONCE);
    let aegis256_nonce = derive_key::<AEGIS256_NONCE_LENGTH>(&nonce_seed, KDF_INFO_AEGIS256_NONCE);
    let argon2_salt = derive_key::<ARGON2_SALT_LENGTH>(&nonce_seed, KDF_INFO_ARGON2_SALT);

    let root_key = argon2_derive_key(password, argon2_salt.as_slice(), params)?;

    let aegis256_key = derive_key::<KEY_LENGTH>(root_key.as_slice(), KDF_INFO_AEGIS256_KEY);
    let xchacha20_key = derive_key::<KEY_LENGTH>(root_key.as_slice(), KDF_INFO_XCHACHA20_POLY1305_KEY);

    // Encrypt inner layer with AEGIS-256
    let aegis = Aegis256::<AEGIS256_TAG_LENGTH>::new(&aegis256_key);
    let mut inner_buf = pad(plaintext)?;
    let tag = aegis
        .encrypt_in_place(&mut inner_buf, aegis256_nonce.as_slice(), &[])
        .map_err(|e| e.to_string())?;
    inner_buf.extend_from_slice(tag.as_ref());

    // Encrypt outer layer with XChaCha20-Poly1305
    let cipher = XChaCha20Poly1305::new(&xchacha20_key);
    let outer_ciphertext = cipher
        .encrypt(&inner_buf, &*xchacha20_nonce, &[])
        .map_err(|e| e.to_string())?;

    let mut result = Vec::with_capacity(NONCE_SEED_LENGTH + outer_ciphertext.len());
    result.extend_from_slice(&nonce_seed);
    result.extend_from_slice(&outer_ciphertext);

    Ok(result)
}

fn decrypt(password: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    decrypt_with_params(password, ciphertext, &production_params())
}

/// Decrypt `ciphertext` with `password` using explicit Argon2id parameters.
fn decrypt_with_params(password: &[u8], ciphertext: &[u8], params: &crypto::argon2::Params) -> Result<Vec<u8>, String> {
    if ciphertext.len() < (NONCE_SEED_LENGTH + XChaCha20Poly1305::TAG_SIZE) {
        return Err("ciphertext is too short".to_string());
    }

    let nonce_seed = &ciphertext[..NONCE_SEED_LENGTH];
    let ciphertext = &ciphertext[NONCE_SEED_LENGTH..];

    let xchacha20_nonce = derive_key::<XCHACHA20_POLY1305_NONCE_LENGTH>(nonce_seed, KDF_INFO_XCHACHA20_POLY1305_NONCE);
    let aegis256_nonce = derive_key::<AEGIS256_NONCE_LENGTH>(nonce_seed, KDF_INFO_AEGIS256_NONCE);
    let argon2_salt = derive_key::<ARGON2_SALT_LENGTH>(nonce_seed, KDF_INFO_ARGON2_SALT);

    let root_key = argon2_derive_key(password, argon2_salt.as_slice(), params)?;

    let aegis256_key = derive_key::<KEY_LENGTH>(root_key.as_slice(), KDF_INFO_AEGIS256_KEY);
    let xchacha20_key = derive_key::<KEY_LENGTH>(root_key.as_slice(), KDF_INFO_XCHACHA20_POLY1305_KEY);

    // Decrypt outer layer with XChaCha20-Poly1305
    let cipher = XChaCha20Poly1305::new(&xchacha20_key);
    let inner_ciphertext = cipher
        .decrypt(ciphertext, &*xchacha20_nonce, &[])
        .map_err(|e| format!("error decrypting data with XChaCha20-Poly1305: {e}"))?;

    // Decrypt inner layer with AEGIS-256
    if inner_ciphertext.len() < AEGIS256_TAG_LENGTH {
        return Err("ciphertext is too short for AEGIS-256 tag".to_string());
    }

    let aegis = Aegis256::<AEGIS256_TAG_LENGTH>::new(&aegis256_key);
    let tag_pos = inner_ciphertext.len() - AEGIS256_TAG_LENGTH;
    let tag: [u8; AEGIS256_TAG_LENGTH] = inner_ciphertext[tag_pos..].try_into().unwrap();
    let mut plaintext_buf = inner_ciphertext[..tag_pos].to_vec();
    aegis
        .decrypt_in_place(&mut plaintext_buf, aegis256_nonce.as_slice(), &[], &tag)
        .map_err(|_| "error decrypting data with AEGIS-256: authentication failed".to_string())?;

    Ok(unpad(&plaintext_buf)?.to_vec())
}

fn derive_key<const N: usize>(root_key: &[u8], info: &str) -> Zeroizing<[u8; N]> {
    let mut out = Zeroizing::new([0u8; N]);

    let mut shake = Shake256::new();
    shake.absorb(root_key);
    shake.absorb(&(root_key.len() as u64).to_le_bytes());
    shake.absorb(info.as_bytes());
    shake.absorb(&(info.len() as u64).to_le_bytes());
    shake.absorb(&(N as u64).to_le_bytes());
    shake.squeeze(out.as_mut_slice());

    return out;
}

fn argon2_derive_key(
    password: &[u8],
    salt: &[u8],
    params: &crypto::argon2::Params,
) -> Result<Zeroizing<[u8; KEY_LENGTH]>, String> {
    let mut key = Zeroizing::new([0u8; KEY_LENGTH]);
    crypto::argon2::derive_key(key.as_mut_slice(), password, salt, &[], &[], params)
        .map_err(|e| format!("error deriving key with argon2: {e}"))?;

    Ok(key)
}

fn ask_for_password(confirm: bool) -> Result<String, String> {
    eprint!("Password: ");
    let password = term::read_password().map_err(|e| format!("error reading password: {e}"))?;
    eprintln!();

    if password.is_empty() {
        return Err("password is empty".to_string());
    }

    if confirm {
        eprint!("Confirm Password: ");
        let confirmation = term::read_password().map_err(|e| format!("error reading password confirmation: {e}"))?;
        eprintln!();

        if password != confirmation {
            return Err("passwords don't match".to_string());
        }
    }

    Ok(password)
}

fn print_help_and_exit(exit_code: i32) -> ! {
    eprintln!("usage: crypt <encrypt|decrypt> <in> <out>");
    process::exit(exit_code);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestCase {
        password: &'static str,
        data: &'static str,
    }

    fn test_cases() -> Vec<TestCase> {
        vec![
            TestCase {
                password: "",
                data: "",
            },
            TestCase {
                password: "password",
                data: "",
            },
            TestCase {
                password: "",
                data: "data",
            },
            TestCase {
                password: "password",
                data: "data",
            },
            TestCase {
                password: "password",
                // echo -n 'data' | shasum -a 512, repeated
                data: "77c7ce9a5d86bb386d443bb96390faa120633158699c8844c30b13ab0bf92760b7e4416aea397db91b4ac0e5dd56b8ef7e4b066162ab1fdc088319ce6defc87677c7ce9a5d86bb386d443bb96390faa120633158699c8844c30b13ab0bf92760b7e4416aea397db91b4ac0e5dd56b8ef7e4b066162ab1fdc088319ce6defc87677c7ce9a5d86bb386d443bb96390faa120633158699c8844c30b13ab0bf92760b7e4416aea397db91b4ac0e5dd56b8ef7e4b066162ab1fdc088319ce6defc876",
            },
        ]
    }

    /// Lightweight Argon2id parameters so the test suite stays fast and
    /// memory-friendly. The full production parameters are exercised by
    /// `test_encrypt_decrypt_full_params`, which is ignored by default.
    fn test_params() -> crypto::argon2::Params {
        crypto::argon2::Params {
            iterations: 2,
            memory: 64,
            parallelism: 1,
        }
    }

    fn roundtrip(test: &TestCase, params: &crypto::argon2::Params, i: usize) {
        let password = test.password.as_bytes();
        let data = test.data.as_bytes();

        let ciphertext = encrypt_with_params(password, data, params)
            .unwrap_or_else(|e| panic!("error encrypting data [{}]: {}", i, e));

        // Ciphertext must not equal plaintext
        assert!(
            ciphertext != data && (data.is_empty() || &ciphertext[..data.len()] != data),
            "ciphertext == data for {}",
            i
        );

        let plaintext = decrypt_with_params(password, &ciphertext, params)
            .unwrap_or_else(|e| panic!("error decrypting data [{}]: {}", i, e));

        // Wrong password must fail
        let mut wrong_password = test.password.to_string();
        wrong_password.push('1');
        let ciphertext2 = ciphertext.clone();
        let wrong_result = decrypt_with_params(wrong_password.as_bytes(), &ciphertext2, params);
        assert!(
            wrong_result.is_err(),
            "expected error when using invalid password decrypting data for [{}]",
            i
        );

        assert_eq!(
            plaintext,
            data,
            "data ({}) != decrypted plaintext ({}) for {}",
            test.data,
            String::from_utf8_lossy(&plaintext),
            i
        );
    }

    #[test]
    fn test_pad_layout_matches_padme() {
        for len in [0usize, 1, 2, 3, 7, 8, 15, 16, 31, 32, 100, 1024] {
            let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let padded = pad(&data).unwrap_or_else(|e| panic!("error padding {len} bytes: {e}"));

            let expected_padding = padme::padding_len(len);
            assert_eq!(padded.len(), PADDING_SIZE_LENGTH + padme::padded_len(len), "len {len}");

            let encoded = u64::from_le_bytes(padded[..PADDING_SIZE_LENGTH].try_into().unwrap());
            assert_eq!(encoded as usize, expected_padding, "len {len}");
            assert_eq!(&padded[PADDING_SIZE_LENGTH..PADDING_SIZE_LENGTH + len], &data[..], "len {len}");

            let unpadded = unpad(&padded).unwrap_or_else(|e| panic!("error unpadding {len} bytes: {e}"));
            assert_eq!(unpadded, &data[..], "len {len}");
        }
    }

    #[test]
    fn test_unpad_rejects_invalid_payloads() {
        assert!(unpad(&[]).is_err());
        assert!(unpad(&[0u8; PADDING_SIZE_LENGTH - 1]).is_err());

        // Padding size larger than the bytes following the header.
        let mut padded = 9u64.to_le_bytes().to_vec();
        padded.extend_from_slice(&[0u8; 8]);
        assert!(unpad(&padded).is_err());
    }

    #[test]
    fn test_encrypt_decrypt() {
        let params = test_params();
        for (i, test) in test_cases().iter().enumerate() {
            roundtrip(test, &params, i);
        }
    }

    #[test]
    #[ignore = "uses production Argon2id parameters (1 GiB, 8 passes); run manually with --ignored"]
    fn test_encrypt_decrypt_full_params() {
        let params = production_params();
        // A single case is enough to validate the production profile without
        // dominating the test runtime.
        roundtrip(&test_cases()[3], &params, 3);
    }
}
