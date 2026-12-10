//! End-to-end tests against the software TPM in `swtpm`.
//!
//! These tests are skipped when `swtpm` is not installed. They never touch a
//! hardware TPM.

#![cfg(all(target_os = "linux", feature = "std"))]

use std::{
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use tpm::{Auth, Hash, KeyTemplate, Pcr, SealOptions, Tpm};

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct Swtpm {
    child: Child,
    port: u16,
    control: u16,
    dir: PathBuf,
    _guard: MutexGuard<'static, ()>,
}

impl Swtpm {
    fn start() -> Option<Self> {
        Self::start_with_setup(false)
    }

    fn start_provisioned() -> Option<Self> {
        Self::start_with_setup(true)
    }

    fn start_with_setup(provision: bool) -> Option<Self> {
        let guard = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        if Command::new("swtpm").arg("--version").output().is_err() {
            return None;
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
        let port = listener.local_addr().ok()?.port();
        drop(listener);
        let control = port.checked_add(1)?;
        let dir = std::env::temp_dir().join(format!("stdx-tpm-test-{}-{}", std::process::id(), port));
        std::fs::create_dir_all(&dir).ok()?;
        let state = dir.join("state");
        std::fs::create_dir_all(&state).ok()?;

        if provision && !provision_ek_cert(&dir, &state) {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }

        let log = dir.join("swtpm.log");
        let Some(child) = Self::spawn(&state, port, control, &log) else {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        };
        Some(Self {
            child,
            port,
            control,
            dir,
            _guard: guard,
        })
    }

    fn spawn(state: &std::path::Path, port: u16, control: u16, log: &std::path::Path) -> Option<Child> {
        let child = Command::new("swtpm")
            .args([
                "socket",
                "--tpm2",
                "--tpmstate",
                &format!("dir={}", state.display()),
                "--server",
                &format!("type=tcp,port={port}"),
                "--ctrl",
                &format!("type=tcp,port={control}"),
                "--flags",
                "not-need-init,startup-clear",
                "--log",
                &format!("file={}", log.display()),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(child);
            }
            thread::sleep(Duration::from_millis(50));
        }
        let mut child = child;
        let _ = child.kill();
        let _ = child.wait();
        None
    }

    fn restart(&mut self) {
        let pid = self.child.id().to_string();
        let status = Command::new("kill").args(["-TERM", &pid]).status();
        assert!(status.is_ok_and(|status| status.success()), "could not stop swtpm");
        let _ = self.child.wait();
        let state = self.dir.join("state");
        let log = self.dir.join("swtpm.log");
        let child = Self::spawn(&state, self.port, self.control, &log).expect("could not restart swtpm");
        self.child = child;
    }

    fn tpm(&self) -> Tpm {
        for _ in 0..50 {
            match Tpm::open_tcp("127.0.0.1", self.port) {
                Ok(tpm) => return tpm,
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
        panic!("could not open swtpm on port {}", self.port);
    }
}

fn provision_ek_cert(dir: &std::path::Path, state: &std::path::Path) -> bool {
    if Command::new("swtpm_setup").arg("--help").output().is_err()
        || Command::new("openssl").arg("version").output().is_err()
    {
        return false;
    }
    let localca = dir.join("localca");
    if std::fs::create_dir_all(&localca).is_err() {
        return false;
    }
    let key = localca.join("signkey.pem");
    let cert = localca.join("issuercert.pem");
    let status = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            &key.display().to_string(),
            "-out",
            &cert.display().to_string(),
            "-days",
            "3650",
            "-subj",
            "/CN=stdx tpm test",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !status.is_ok_and(|status| status.success()) {
        return false;
    }
    let localca_conf = dir.join("swtpm-localca.conf");
    let setup_conf = dir.join("swtpm_setup.conf");
    let localca_body = format!(
        "statedir = {}\nsigningkey = {}\nissuercert = {}\ncertserial = {}\n",
        localca.display(),
        key.display(),
        cert.display(),
        localca.join("certserial").display()
    );
    let setup_body = format!(
        "create_certs_tool = /usr/bin/swtpm_localca\ncreate_certs_tool_config = {}\ncreate_certs_tool_options = /etc/swtpm-localca.options\n",
        localca_conf.display()
    );
    if std::fs::write(&localca_conf, localca_body).is_err() || std::fs::write(&setup_conf, setup_body).is_err() {
        return false;
    }
    Command::new("swtpm_setup")
        .args([
            "--tpm2",
            "--tpmstate",
            &state.display().to_string(),
            "--config",
            &setup_conf.display().to_string(),
            "--create-ek-cert",
            "--pcr-banks",
            "sha256",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

impl Drop for Swtpm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn random_and_pcr() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let mut random = [0u8; 48];
    tpm.fill_random(&mut random).unwrap();
    assert!(random.iter().any(|byte| *byte != 0));
    let values = tpm.pcr_read(&[Pcr::sha256(0), Pcr::sha256(7)]).unwrap();
    assert_eq!(values.len(), 2);
    assert!(values.iter().all(|value| value.digest.len() == 32));
}

#[test]
fn create_sign_verify() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let key = tpm.create_key(KeyTemplate::EcdsaP256).unwrap();
    let digest = Hash::Sha256.hash(b"message");
    let signature = tpm.sign(&key, Hash::Sha256, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
    let wrong = Hash::Sha256.hash(b"other message");
    assert!(signature.verify(key.public_key(), &wrong).is_err());
}

#[test]
fn seal_and_unseal() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let options = SealOptions::new()
        .pcr(Pcr::sha256(0))
        .auth(Auth::new(b"passphrase").unwrap());
    let sealed = tpm.seal(b"top secret", options).unwrap();
    let encoded = sealed.to_bytes().unwrap();
    let decoded = tpm::SealedBlob::from_bytes(&encoded).unwrap();
    let secret = tpm.unseal(&decoded, Auth::new(b"passphrase").unwrap()).unwrap();
    assert_eq!(&*secret, b"top secret");
}

#[test]
fn quote_and_verify() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let ak = tpm.create_attestation_key().unwrap();
    let selection = [Pcr::sha256(0), Pcr::sha256(7)];
    let nonce = [0x42u8; 32];
    let quote = tpm.quote(&ak, &selection, &nonce).unwrap();
    let values = tpm.pcr_read(&selection).unwrap();
    quote.verify(&selection, &nonce, &values).unwrap();
}

#[test]
fn pcr_extend_changes_value() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let pcr = Pcr::sha256(16);
    let before = tpm.pcr_read(&[pcr]).unwrap()[0].digest.clone();
    tpm.pcr_extend(pcr, &Hash::Sha256.hash(b"measurement")).unwrap();
    let after = tpm.pcr_read(&[pcr]).unwrap()[0].digest.clone();
    assert_ne!(before, after);
}

#[test]
fn wrong_auth_fails() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let sealed = tpm
        .seal(
            b"secret",
            SealOptions::new()
                .pcr(Pcr::sha256(0))
                .auth(Auth::new(b"right").unwrap()),
        )
        .unwrap();
    let error = tpm.unseal(&sealed, Auth::new(b"wrong").unwrap()).unwrap_err();
    assert!(matches!(error, tpm::Error::AuthFailed), "{error:?}");
}

#[test]
fn changed_pcr_fails_unseal() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let pcr = Pcr::sha256(16);
    let sealed = tpm.seal(b"secret", SealOptions::new().pcr(pcr)).unwrap();
    tpm.pcr_extend(pcr, &Hash::Sha256.hash(b"change")).unwrap();
    let error = tpm.unseal(&sealed, Auth::empty()).unwrap_err();
    assert!(matches!(error, tpm::Error::PolicyFailed), "{error:?}");
}

#[test]
fn quote_rejects_wrong_nonce() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let ak = tpm.create_attestation_key().unwrap();
    let selection = [Pcr::sha256(0)];
    let quote = tpm.quote(&ak, &selection, b"nonce-one").unwrap();
    let values = tpm.pcr_read(&selection).unwrap();
    assert!(quote.verify(&selection, b"nonce-two", &values).is_err());
}

#[test]
fn corrupted_blob_fails() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let sealed = tpm.seal(b"secret", SealOptions::new().pcr(Pcr::sha256(0))).unwrap();
    let mut bytes = sealed.to_bytes().unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    let corrupted = tpm::SealedBlob::from_bytes(&bytes).unwrap();
    assert!(tpm.unseal(&corrupted, Auth::empty()).is_err());
}

#[test]
fn read_ek_certificate() {
    let Some(swtpm) = Swtpm::start_provisioned() else {
        eprintln!("swtpm_setup/openssl not available; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    for algorithm in [tpm::EkAlgorithm::Rsa2048, tpm::EkAlgorithm::EccP384] {
        let certificate = tpm.ek_certificate(algorithm).unwrap();
        let certificate = certificate.expect("swtpm_setup provisions EK certificates");
        assert_eq!(certificate.der.first(), Some(&0x30));
        assert!(certificate.der.len() > 100);
    }
}

#[test]
fn quote_is_accepted_by_tpm2_checkquote() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_checkquote").arg("--help").output().is_err() {
        eprintln!("tpm2_checkquote not installed; skipping");
        return;
    }
    let mut tpm = swtpm.tpm();
    let ak = tpm.create_attestation_key().unwrap();
    let selection = [Pcr::sha256(0), Pcr::sha256(7)];
    let nonce = [0x5au8; 32];
    let quote = tpm.quote(&ak, &selection, &nonce).unwrap();
    drop(tpm);

    let dir = std::env::temp_dir().join(format!("stdx-tpm-quote-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let public = dir.join("ak.pub");
    let message = dir.join("quote.msg");
    let signature = dir.join("quote.sig");
    let pcr = dir.join("quote.pcr");

    let mut public_bytes = Vec::with_capacity(ak.public_area().len() + 2);
    public_bytes.extend_from_slice(&(ak.public_area().len() as u16).to_be_bytes());
    public_bytes.extend_from_slice(ak.public_area());
    std::fs::write(&public, public_bytes).unwrap();
    std::fs::write(&message, quote.attestation()).unwrap();
    std::fs::write(&signature, quote.signature_bytes()).unwrap();

    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let pcr_status = Command::new("tpm2_pcrread")
        .args([
            "sha256:0,7",
            "--pcrs_format",
            "serialized",
            "-o",
            &pcr.display().to_string(),
        ])
        .env("TPM2TOOLS_TCTI", &tcti)
        .output()
        .unwrap();
    assert!(
        pcr_status.status.success(),
        "tpm2_pcrread failed: {}",
        String::from_utf8_lossy(&pcr_status.stderr)
    );

    let output = Command::new("tpm2_checkquote")
        .args([
            "-u",
            &public.display().to_string(),
            "-m",
            &message.display().to_string(),
            "-s",
            &signature.display().to_string(),
            "-f",
            &pcr.display().to_string(),
            "-q",
            &hex::encode(nonce),
        ])
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "tpm2_checkquote rejected the quote: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn seal_with_auth_only() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let sealed = tpm
        .seal(b"secret", SealOptions::new().auth(Auth::new(b"passphrase").unwrap()))
        .unwrap();
    assert_eq!(&*tpm.unseal(&sealed, Auth::new(b"passphrase").unwrap()).unwrap(), b"secret");
    assert!(tpm.unseal(&sealed, Auth::new(b"wrong").unwrap()).is_err());
}

#[test]
fn create_sign_verify_p384() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let key = tpm.create_key(KeyTemplate::EcdsaP384).unwrap();
    let digest = Hash::Sha384.hash(b"message");
    let signature = tpm.sign(&key, Hash::Sha384, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
}

#[test]
fn rsa_encrypt_to_public_key_and_decrypt() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let key = tpm.create_key(KeyTemplate::Rsa2048).unwrap();
    let ciphertext = key.public_key().encrypt_oaep(b"secret", b"").unwrap();
    let plaintext = tpm.rsa_decrypt(&key, &ciphertext).unwrap();
    assert_eq!(&*plaintext, b"secret");

    let labelled = key.public_key().encrypt_oaep(b"labelled", b"ctx\0").unwrap();
    let plaintext = tpm.rsa_decrypt_with_label(&key, &labelled, b"ctx\0").unwrap();
    assert_eq!(&*plaintext, b"labelled");
    assert!(tpm.rsa_decrypt(&key, &labelled).is_err());
}

#[test]
fn create_sign_verify_p521() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let key = tpm.create_key(KeyTemplate::EcdsaP521).unwrap();
    let digest = Hash::Sha512.hash(b"message");
    let signature = tpm.sign(&key, Hash::Sha512, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();

    let crypto_key = key.public_key().to_p521().unwrap();
    crypto_key
        .verify_digest(
            digest.as_slice().try_into().unwrap(),
            &match &signature {
                tpm::Signature::Ecdsa {
                    r,
                    s,
                    ..
                } => {
                    let mut raw = [0u8; 132];
                    raw[66 - r.len()..66].copy_from_slice(r);
                    raw[132 - s.len()..132].copy_from_slice(s);
                    raw
                }
                _ => panic!("expected ECDSA signature"),
            },
        )
        .unwrap();
}

#[test]
fn ecdh_p384_matches_software_ecdh() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let alice = tpm.create_key(KeyTemplate::EcdhP384).unwrap();
    let bob = crypto::p384::SecretKey::generate().unwrap();
    let bob_public = bob.public_key();
    let bob_secret = bob.ecdh(&alice.public_key().to_p384().unwrap()).unwrap();
    let alice_secret = tpm.ecdh_zgen(&alice, &tpm::PublicKey::from_p384(&bob_public)).unwrap();
    assert_eq!(&*alice_secret, &bob_secret);
}

#[test]
fn ecdh_p521_matches_software_ecdh() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let alice = tpm.create_key(KeyTemplate::EcdhP521).unwrap();
    let bob = crypto::p521::SecretKey::generate().unwrap();
    let bob_public = bob.public_key();
    let bob_secret = bob.ecdh(&alice.public_key().to_p521().unwrap()).unwrap();
    let alice_secret = tpm.ecdh_zgen(&alice, &tpm::PublicKey::from_p521(&bob_public)).unwrap();
    assert_eq!(&*alice_secret, &bob_secret);
}

#[test]
fn ecdh_rejects_mismatched_curves() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let p384 = tpm.create_key(KeyTemplate::EcdhP384).unwrap();
    let p521 = crypto::p521::SecretKey::generate().unwrap();
    assert!(matches!(
        tpm.ecdh_zgen(&p384, &tpm::PublicKey::from_p521(&p521.public_key())),
        Err(tpm::Error::InvalidArgument(_))
    ));
}

#[test]
fn key_blob_round_trip() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let blob = tpm
        .create_key_blob(KeyTemplate::EcdsaP256, Auth::new(b"key-pin").unwrap())
        .unwrap();
    let bytes = blob.to_bytes().unwrap();
    drop(tpm);

    let mut tpm = swtpm.tpm();
    let blob = tpm::KeyBlob::from_bytes(&bytes).unwrap();
    let key = tpm.load_key_blob(&blob, Auth::new(b"key-pin").unwrap()).unwrap();
    let digest = Hash::Sha256.hash(b"blob key");
    let signature = tpm.sign(&key, Hash::Sha256, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
}

#[test]
fn persistent_key_round_trip() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let handle = tpm::PersistentHandle::new(0x8100_0001).unwrap();
    let mut tpm = swtpm.tpm();
    let key = tpm
        .create_key_with_auth(KeyTemplate::EcdsaP256, Auth::new(b"key-pin").unwrap())
        .unwrap();
    tpm.persist(&key, handle).unwrap();
    drop(tpm);

    let mut tpm = swtpm.tpm();
    let key = tpm.load_persistent(handle, Auth::new(b"key-pin").unwrap()).unwrap();
    let digest = Hash::Sha256.hash(b"persistent key");
    let signature = tpm.sign(&key, Hash::Sha256, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
    tpm.evict(handle).unwrap();
}

#[test]
fn persistent_handle_collision_is_rejected() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let handle = tpm::PersistentHandle::new(0x8100_0002).unwrap();
    let mut tpm = swtpm.tpm();
    let first = tpm.create_key(KeyTemplate::EcdsaP256).unwrap();
    tpm.persist(&first, handle).unwrap();
    tpm.flush(&first).unwrap();
    let second = tpm.create_key(KeyTemplate::EcdsaP256).unwrap();
    assert!(matches!(tpm.persist(&second, handle), Err(tpm::Error::PersistentHandleInUse)));
    tpm.flush(&second).unwrap();
    tpm.evict(handle).unwrap();
}

#[test]
fn key_auth_is_used_for_signing() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let key = tpm
        .create_key_with_auth(KeyTemplate::EcdsaP256, Auth::new(b"key-pin").unwrap())
        .unwrap();
    let digest = Hash::Sha256.hash(b"authenticated key");
    let signature = tpm.sign(&key, Hash::Sha256, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
}

#[test]
fn owner_auth_is_used_for_parent_creation() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_changeauth").arg("--help").output().is_err() {
        eprintln!("tpm2_changeauth not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let status = Command::new("tpm2_changeauth")
        .args(["-c", "o", "owner-pin"])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_changeauth failed");

    let mut tpm = Tpm::open_tcp("127.0.0.1", swtpm.port)
        .unwrap()
        .with_owner_auth(Auth::new(b"owner-pin").unwrap());
    let key = tpm.create_key(KeyTemplate::EcdsaP256).unwrap();
    let digest = Hash::Sha256.hash(b"owner auth");
    let signature = tpm.sign(&key, Hash::Sha256, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
}

#[test]
fn lockout_status_is_readable() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let mut tpm = swtpm.tpm();
    let status = tpm.lockout_status().unwrap();
    assert!(status.max_auth_fail > 0);
    assert!(status.interval > 0);
    assert!(status.recovery > 0);
}

#[test]
fn nv_counter_read_and_increment() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_nvdefine").arg("--help").output().is_err() {
        eprintln!("tpm2_nvdefine not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let status = Command::new("tpm2_nvdefine")
        .args([
            "-C",
            "o",
            "-s",
            "8",
            "-a",
            "ownerread|ownerwrite|nt=counter",
            "0x01500016",
        ])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_nvdefine failed");

    let index = tpm::CounterIndex::new(0x0150_0016).unwrap();
    let mut tpm = swtpm.tpm();
    assert_eq!(tpm.nv_counter_read(index).unwrap(), 0);
    tpm.nv_counter_increment(index).unwrap();
    assert_eq!(tpm.nv_counter_read(index).unwrap(), 1);
}

#[test]
fn persistent_key_survives_swtpm_restart() {
    let Some(mut swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    let handle = tpm::PersistentHandle::new(0x8100_0004).unwrap();
    let mut tpm = swtpm.tpm();
    let key = tpm
        .create_key_with_auth(KeyTemplate::EcdsaP256, Auth::new(b"key-pin").unwrap())
        .unwrap();
    tpm.persist(&key, handle).unwrap();
    drop(tpm);

    swtpm.restart();

    let mut tpm = swtpm.tpm();
    let key = tpm.load_persistent(handle, Auth::new(b"key-pin").unwrap()).unwrap();
    let digest = Hash::Sha256.hash(b"after restart");
    let signature = tpm.sign(&key, Hash::Sha256, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
    tpm.evict(handle).unwrap();
}

#[test]
fn owner_auth_is_used_for_persistent_management() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_changeauth").arg("--help").output().is_err() {
        eprintln!("tpm2_changeauth not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let status = Command::new("tpm2_changeauth")
        .args(["-c", "o", "owner-pin"])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_changeauth failed");

    let handle = tpm::PersistentHandle::new(0x8100_0005).unwrap();
    let mut tpm = Tpm::open_tcp("127.0.0.1", swtpm.port)
        .unwrap()
        .with_owner_auth(Auth::new(b"owner-pin").unwrap());
    let key = tpm.create_key(KeyTemplate::EcdsaP256).unwrap();
    tpm.persist(&key, handle).unwrap();
    // Reading or evicting a persistent object may need a free transient slot.
    tpm.flush(&key).unwrap();
    tpm.evict(handle).unwrap();
}

#[test]
fn wrong_owner_auth_fails() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_changeauth").arg("--help").output().is_err() {
        eprintln!("tpm2_changeauth not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let status = Command::new("tpm2_changeauth")
        .args(["-c", "o", "owner-pin"])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_changeauth failed");

    let mut tpm = Tpm::open_tcp("127.0.0.1", swtpm.port)
        .unwrap()
        .with_owner_auth(Auth::new(b"wrong-pin").unwrap());
    assert!(matches!(tpm.create_key(KeyTemplate::EcdsaP256), Err(tpm::Error::AuthFailed)));
}

#[test]
fn owner_auth_is_used_for_nv_counters() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_changeauth").arg("--help").output().is_err()
        || Command::new("tpm2_nvdefine").arg("--help").output().is_err()
    {
        eprintln!("tpm2-tools not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let status = Command::new("tpm2_changeauth")
        .args(["-c", "o", "owner-pin"])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_changeauth failed");
    let status = Command::new("tpm2_nvdefine")
        .args([
            "-C",
            "o",
            "-P",
            "owner-pin",
            "-s",
            "8",
            "-a",
            "ownerread|ownerwrite|nt=counter",
            "0x01500017",
        ])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_nvdefine failed");

    let index = tpm::CounterIndex::new(0x0150_0017).unwrap();
    let mut tpm = Tpm::open_tcp("127.0.0.1", swtpm.port)
        .unwrap()
        .with_owner_auth(Auth::new(b"owner-pin").unwrap());
    assert_eq!(tpm.nv_counter_read(index).unwrap(), 0);
    tpm.nv_counter_increment(index).unwrap();
    assert_eq!(tpm.nv_counter_read(index).unwrap(), 1);
}

#[test]
fn nv_counter_api_rejects_non_counters() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_nvdefine").arg("--help").output().is_err() {
        eprintln!("tpm2_nvdefine not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let status = Command::new("tpm2_nvdefine")
        .args(["-C", "o", "-s", "8", "-a", "ownerread|ownerwrite", "0x01500018"])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_nvdefine failed");

    let index = tpm::CounterIndex::new(0x0150_0018).unwrap();
    let mut tpm = swtpm.tpm();
    assert!(matches!(tpm.nv_counter_read(index), Err(tpm::Error::InvalidArgument(_))));
    assert!(matches!(tpm.nv_counter_increment(index), Err(tpm::Error::InvalidArgument(_))));
}

#[test]
fn endorsement_auth_is_used_for_the_salt_key() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_changeauth").arg("--help").output().is_err() {
        eprintln!("tpm2_changeauth not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let status = Command::new("tpm2_changeauth")
        .args(["-c", "e", "endorsement-pin"])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_changeauth failed");

    let mut tpm = Tpm::open_tcp("127.0.0.1", swtpm.port)
        .unwrap()
        .with_endorsement_auth(Auth::new(b"endorsement-pin").unwrap());
    let key = tpm.create_key(KeyTemplate::EcdsaP256).unwrap();
    let digest = Hash::Sha256.hash(b"endorsement auth");
    let signature = tpm.sign(&key, Hash::Sha256, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
}

#[test]
fn wrong_endorsement_auth_fails() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_changeauth").arg("--help").output().is_err() {
        eprintln!("tpm2_changeauth not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    let status = Command::new("tpm2_changeauth")
        .args(["-c", "e", "endorsement-pin"])
        .env("TPM2TOOLS_TCTI", &tcti)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "tpm2_changeauth failed");

    let mut tpm = Tpm::open_tcp("127.0.0.1", swtpm.port)
        .unwrap()
        .with_endorsement_auth(Auth::new(b"wrong-pin").unwrap());
    assert!(matches!(tpm.create_key(KeyTemplate::EcdsaP256), Err(tpm::Error::AuthFailed)));
}

#[test]
fn both_hierarchy_auths_work_together() {
    let Some(swtpm) = Swtpm::start() else {
        eprintln!("swtpm not installed; skipping");
        return;
    };
    if Command::new("tpm2_changeauth").arg("--help").output().is_err() {
        eprintln!("tpm2_changeauth not installed; skipping");
        return;
    }
    let tcti = format!("swtpm:host=127.0.0.1,port={}", swtpm.port);
    for (hierarchy, pin) in [("o", "owner-pin"), ("e", "endorsement-pin")] {
        let status = Command::new("tpm2_changeauth")
            .args(["-c", hierarchy, pin])
            .env("TPM2TOOLS_TCTI", &tcti)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "tpm2_changeauth failed");
    }

    let mut tpm = Tpm::open_tcp("127.0.0.1", swtpm.port)
        .unwrap()
        .with_owner_auth(Auth::new(b"owner-pin").unwrap())
        .with_endorsement_auth(Auth::new(b"endorsement-pin").unwrap());
    let key = tpm.create_key(KeyTemplate::EcdsaP256).unwrap();
    let digest = Hash::Sha256.hash(b"both hierarchies");
    let signature = tpm.sign(&key, Hash::Sha256, &digest).unwrap();
    signature.verify(key.public_key(), &digest).unwrap();
}
