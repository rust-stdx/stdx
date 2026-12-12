//! Interoperability tests against the OpenSSL command-line tool.
//!
//! These tests cover key-exchange groups, TLS 1.3 cipher suites, and
//! certificate chains. They are skipped cleanly when `openssl` is unavailable
//! or does not support the group, cipher suite, or certificate key type being
//! tested. They exercise this provider against an independent implementation,
//! which is valuable because RFC 10024 does not publish TLS test vectors.
// OpenSSL interop tests use the OpenSSL command-line tool, which is not
// available on wasm32 or non-Unix targets. The entire file is excluded there,
// so the test binary still builds and runs cleanly on those platforms.
#![cfg(all(unix, not(target_arch = "wasm32")))]

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rustls::{
    CipherSuite, ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, ServerConfig, ServerConnection,
    SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, alg_id, pem::PemObject},
    sign::public_key_to_spki,
};

#[derive(Debug)]
struct AcceptAnyServerCert;

impl ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ECDSA_NISTP521_SHA512,
            SignatureScheme::ED25519,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ML_DSA_44,
            SignatureScheme::ML_DSA_65,
            SignatureScheme::ML_DSA_87,
        ]
    }
}

fn openssl_available() -> bool {
    Command::new("openssl")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn openssl_supports_group(group_name: &str) -> bool {
    // `s_client` validates the group before attempting the connection. A
    // well-formed group name produces a connection error; an unknown name
    // produces an SSL_CONF error.
    let out = Command::new("openssl")
        .args(["s_client", "-groups", group_name, "-connect", "127.0.0.1:1"])
        .output();
    match out {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stderr);
            !text.contains("SSL_CONF_cmd") && !text.contains("invalid argument")
        }
        Err(_) => false,
    }
}

fn openssl_supports_cipher(name: &str) -> bool {
    Command::new("openssl")
        .args(["ciphers", "-s", "-tls1_3", "-ciphersuites", name])
        .output()
        .map(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).contains(name))
        .unwrap_or(false)
}

fn cipher_name(suite: CipherSuite) -> &'static str {
    match suite {
        CipherSuite::TLS13_AES_128_GCM_SHA256 => "TLS_AES_128_GCM_SHA256",
        CipherSuite::TLS13_AES_256_GCM_SHA384 => "TLS_AES_256_GCM_SHA384",
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => "TLS_CHACHA20_POLY1305_SHA256",
        _ => "unsupported",
    }
}

fn scratch_dir() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("crypto_rustls_openssl_{}_{}_{}", std::process::id(), nonce, counter))
}

fn generate_certificate(dir: &Path) -> bool {
    Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "ec",
            "-pkeyopt",
            "ec_paramgen_curve:P-384",
            "-nodes",
            "-keyout",
        ])
        .arg(dir.join("key.pem"))
        .arg("-out")
        .arg(dir.join("cert.pem"))
        .args(["-subj", "/CN=localhost", "-days", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Accepts a connection, waiting at most ten seconds for one to arrive.
///
/// Returns `None` if no peer connects in time or the listener fails. The
/// returned stream is always in blocking mode, which rustls requires: the
/// listener is non-blocking so that acceptance can time out, and BSD-derived
/// platforms (macOS in particular) make an accepted socket inherit that
/// `O_NONBLOCK` flag, unlike Linux.
fn accept_with_timeout(listener: &TcpListener) -> Option<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                if stream.set_nonblocking(false).is_err() {
                    return None;
                }
                return Some(stream);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

fn wait_for_server(child: &mut Child, port: u16) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn provider_with_only(group: u16) -> CryptoProvider {
    let mut provider = crypto_rustls::default_provider();
    provider
        .kx_groups
        .retain(|candidate| u16::from(candidate.name()) == group);
    provider
}

fn provider_with_only_cipher(suite: CipherSuite) -> CryptoProvider {
    let mut provider = crypto_rustls::default_provider();
    provider.cipher_suites.retain(|candidate| candidate.suite() == suite);
    provider
}

fn client_config(provider: CryptoProvider) -> Arc<ClientConfig> {
    Arc::new(
        ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
            .with_no_client_auth(),
    )
}

fn client_config_with_roots(provider: CryptoProvider, roots: RootCertStore) -> Arc<ClientConfig> {
    Arc::new(
        ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

fn client_interop_with_openssl(group_name: &str, group_code: u16) {
    client_interop_with_openssl_and_provider(group_name, group_code, provider_with_only(group_code));
}

fn client_interop_with_openssl_and_provider(group_name: &str, group_code: u16, provider: CryptoProvider) {
    if !openssl_available() {
        eprintln!("skipping: openssl unavailable");
        return;
    }
    if !openssl_supports_group(group_name) {
        eprintln!("skipping: openssl does not support {group_name}");
        return;
    }

    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    if !generate_certificate(&dir) {
        eprintln!("skipping: could not generate an OpenSSL certificate");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut server = Command::new("openssl")
        .args(["s_server", "-accept", &format!("127.0.0.1:{port}"), "-cert"])
        .arg(dir.join("cert.pem"))
        .arg("-key")
        .arg(dir.join("key.pem"))
        .args(["-groups", group_name, "-tls1_3", "-www", "-quiet"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn openssl s_server");

    let ready = wait_for_server(&mut server, port);
    if !ready {
        let _ = server.kill();
        let _ = server.wait();
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!("skipping: openssl s_server could not start with {group_name}");
        return;
    }

    let config = client_config(provider);
    let mut stream = StreamOwned::new(
        ClientConnection::new(config, ServerName::try_from("localhost").unwrap()).unwrap(),
        TcpStream::connect(("127.0.0.1", port)).unwrap(),
    );

    stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
    stream.flush().unwrap();

    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    assert!(
        response.starts_with(b"HTTP/1.0 200") || response.starts_with(b"HTTP/1.1 200"),
        "unexpected response from openssl s_server: {:?}",
        String::from_utf8_lossy(&response[..response.len().min(64)])
    );

    assert_eq!(
        stream
            .conn
            .negotiated_key_exchange_group()
            .map(|group| u16::from(group.name())),
        Some(group_code)
    );

    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

fn client_cipher_interop_with_openssl(suite: CipherSuite) {
    if !openssl_available() {
        eprintln!("skipping: openssl unavailable");
        return;
    }
    let name = cipher_name(suite);
    if !openssl_supports_cipher(name) {
        eprintln!("skipping: openssl does not support {name}");
        return;
    }

    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    if !generate_certificate(&dir) {
        eprintln!("skipping: could not generate an OpenSSL certificate");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut server = Command::new("openssl")
        .args(["s_server", "-accept", &format!("127.0.0.1:{port}"), "-cert"])
        .arg(dir.join("cert.pem"))
        .arg("-key")
        .arg(dir.join("key.pem"))
        .args(["-ciphersuites", name, "-groups", "P-521", "-tls1_3", "-www", "-quiet"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn openssl s_server");

    if !wait_for_server(&mut server, port) {
        let _ = server.kill();
        let _ = server.wait();
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!("skipping: openssl s_server could not start with {name}");
        return;
    }

    let config = client_config(provider_with_only_cipher(suite));
    let mut stream = StreamOwned::new(
        ClientConnection::new(config, ServerName::try_from("localhost").unwrap()).unwrap(),
        TcpStream::connect(("127.0.0.1", port)).unwrap(),
    );

    stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
    stream.flush().unwrap();

    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    assert!(
        response.starts_with(b"HTTP/1.0 200") || response.starts_with(b"HTTP/1.1 200"),
        "unexpected response from openssl s_server with {name}: {:?}",
        String::from_utf8_lossy(&response[..response.len().min(64)])
    );
    assert_eq!(stream.conn.negotiated_cipher_suite().map(|suite| suite.suite()), Some(suite));

    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

fn server_cipher_interop_with_openssl(suite: CipherSuite) {
    if !openssl_available() {
        eprintln!("skipping: openssl unavailable");
        return;
    }
    let name = cipher_name(suite);
    if !openssl_supports_cipher(name) {
        eprintln!("skipping: openssl does not support {name}");
        return;
    }

    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    if !generate_certificate(&dir) {
        eprintln!("skipping: could not generate an OpenSSL certificate");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let cert = CertificateDer::from_pem_file(dir.join("cert.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(dir.join("key.pem")).unwrap();
    let server_config = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(provider_with_only_cipher(suite)))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let socket = accept_with_timeout(&listener).expect("openssl s_client did not connect");
        let mut stream = StreamOwned::new(ServerConnection::new(server_config).unwrap(), socket);
        let mut request = [0u8; 1024];
        let read = stream.read(&mut request).unwrap();
        assert!(request[..read].starts_with(b"GET "));
        stream
            .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        stream.flush().unwrap();
        assert_eq!(stream.conn.negotiated_cipher_suite().map(|suite| suite.suite()), Some(suite));
    });

    let mut child = Command::new("openssl")
        .args([
            "s_client",
            "-connect",
            &format!("127.0.0.1:{port}"),
            "-ciphersuites",
            name,
            "-groups",
            "P-521",
            "-tls1_3",
            "-quiet",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn openssl s_client");

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();

    let response = String::from_utf8_lossy(&output.stdout);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        response.contains("HTTP/1.0 200"),
        "unexpected response from our server through openssl s_client with {name}: {response:?}"
    );
}

#[derive(Clone, Copy, Debug)]
enum ChainKey {
    P256,
    P384,
    P521,
    Ed25519,
    Rsa2048,
}

impl ChainKey {
    fn label(self) -> &'static str {
        match self {
            Self::P256 => "P-256",
            Self::P384 => "P-384",
            Self::P521 => "P-521",
            Self::Ed25519 => "Ed25519",
            Self::Rsa2048 => "RSA-2048",
        }
    }

    fn key_args(self) -> &'static [&'static str] {
        match self {
            Self::P256 => &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256"],
            Self::P384 => &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-384"],
            Self::P521 => &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-521"],
            Self::Ed25519 => &["-newkey", "ed25519"],
            Self::Rsa2048 => &["-newkey", "rsa:2048"],
        }
    }

    fn digest_args(self) -> &'static [&'static str] {
        match self {
            Self::P256 | Self::Rsa2048 => &["-sha256"],
            // This provider binds each NIST curve to its matching hash, so
            // the certificate signature must use that hash too.
            Self::P384 => &["-sha384"],
            Self::P521 => &["-sha512"],
            // Ed25519 signatures are always self-hashed; passing a digest
            // selection to OpenSSL makes it reject the key on some versions.
            Self::Ed25519 => &[],
        }
    }

    /// Whether this provider has a signing key implementation for the leaf.
    ///
    /// P-256 and Ed25519 certificates can still be verified, but the provider
    /// no longer signs with P-256 or Ed25519 keys. RSA signing was never
    /// supported. The minimum signing curve is P-384.
    fn signing_supported(self) -> bool {
        matches!(self, Self::P384 | Self::P521)
    }
}

fn generate_chain(dir: &Path, kind: ChainKey) -> bool {
    let run = |command: &mut Command| {
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    };

    if !run(Command::new("openssl")
        .args(["req", "-x509"])
        .args(kind.key_args())
        .args(["-nodes", "-keyout"])
        .arg(dir.join("ca.key"))
        .arg("-out")
        .arg(dir.join("ca.pem"))
        .args(kind.digest_args())
        .args(["-subj", "/CN=crypto-rustls-test-ca", "-days", "1"]))
    {
        return false;
    }

    if !run(Command::new("openssl")
        .args(["req"])
        .args(kind.key_args())
        .args(["-nodes", "-keyout"])
        .arg(dir.join("leaf.key"))
        .arg("-out")
        .arg(dir.join("leaf.csr"))
        .args(kind.digest_args())
        .args(["-subj", "/CN=localhost"]))
    {
        return false;
    }

    if std::fs::write(dir.join("san.ext"), b"subjectAltName=DNS:localhost\n").is_err() {
        return false;
    }

    run(Command::new("openssl")
        .args(["x509", "-req", "-in"])
        .arg(dir.join("leaf.csr"))
        .args(["-CA"])
        .arg(dir.join("ca.pem"))
        .args(["-CAkey"])
        .arg(dir.join("ca.key"))
        .args(["-CAcreateserial"])
        .args(kind.digest_args())
        .arg("-out")
        .arg(dir.join("leaf.pem"))
        .args(["-days", "1", "-extfile"])
        .arg(dir.join("san.ext")))
}

fn server_interop_with_openssl(group_name: &str, group_code: u16) {
    if !openssl_available() {
        eprintln!("skipping: openssl unavailable");
        return;
    }
    if !openssl_supports_group(group_name) {
        eprintln!("skipping: openssl does not support {group_name}");
        return;
    }

    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    if !generate_certificate(&dir) {
        eprintln!("skipping: could not generate an OpenSSL certificate");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let cert = CertificateDer::from_pem_file(dir.join("cert.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(dir.join("key.pem")).unwrap();
    let server_config = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(provider_with_only(group_code)))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let socket = accept_with_timeout(&listener).expect("openssl s_client did not connect");
        let mut stream = StreamOwned::new(ServerConnection::new(server_config).unwrap(), socket);
        let mut request = [0u8; 1024];
        let read = stream.read(&mut request).unwrap();
        assert!(request[..read].starts_with(b"GET "));
        stream
            .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        stream.flush().unwrap();
        assert_eq!(
            stream
                .conn
                .negotiated_key_exchange_group()
                .map(|group| u16::from(group.name())),
            Some(group_code)
        );
    });

    let mut child = Command::new("openssl")
        .args([
            "s_client",
            "-connect",
            &format!("127.0.0.1:{port}"),
            "-groups",
            group_name,
            "-tls1_3",
            "-quiet",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn openssl s_client");

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();

    let response = String::from_utf8_lossy(&output.stdout);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        response.contains("HTTP/1.0 200"),
        "unexpected response from our server through openssl s_client: {response:?}"
    );
}

fn client_verifies_openssl_chain(kind: ChainKey) {
    if !openssl_available() {
        eprintln!("skipping: openssl unavailable");
        return;
    }

    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    if !generate_chain(&dir, kind) {
        eprintln!("skipping: could not generate an OpenSSL {} certificate chain", kind.label());
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mut server = Command::new("openssl")
        .args(["s_server", "-accept", &format!("127.0.0.1:{port}"), "-cert"])
        .arg(dir.join("leaf.pem"))
        .arg("-key")
        .arg(dir.join("leaf.key"))
        .args(["-groups", "P-521", "-tls1_3", "-www", "-quiet"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn openssl s_server");

    if !wait_for_server(&mut server, port) {
        let _ = server.kill();
        let _ = server.wait();
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!(
            "skipping: openssl s_server could not start with an {} certificate",
            kind.label()
        );
        return;
    }

    let ca = CertificateDer::from_pem_file(dir.join("ca.pem")).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(ca).unwrap();
    let config = client_config_with_roots(crypto_rustls::default_provider(), roots);

    let mut stream = StreamOwned::new(
        ClientConnection::new(config, ServerName::try_from("localhost").unwrap()).unwrap(),
        TcpStream::connect(("127.0.0.1", port)).unwrap(),
    );
    stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
    stream.flush().unwrap();

    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    assert!(
        response.starts_with(b"HTTP/1.0 200") || response.starts_with(b"HTTP/1.1 200"),
        "unexpected response from OpenSSL {} server: {:?}",
        kind.label(),
        String::from_utf8_lossy(&response[..response.len().min(64)])
    );
    assert_eq!(
        stream
            .conn
            .negotiated_key_exchange_group()
            .map(|group| u16::from(group.name())),
        Some(0x0019)
    );

    let _ = server.kill();
    let _ = server.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

fn openssl_verifies_our_chain(kind: ChainKey) {
    if !openssl_available() {
        eprintln!("skipping: openssl unavailable");
        return;
    }
    if !kind.signing_supported() {
        eprintln!("skipping: this provider cannot sign with an {} leaf key", kind.label());
        return;
    }

    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    if !generate_chain(&dir, kind) {
        eprintln!("skipping: could not generate a {} certificate chain", kind.label());
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let ca = CertificateDer::from_pem_file(dir.join("ca.pem")).unwrap();
    let leaf = CertificateDer::from_pem_file(dir.join("leaf.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(dir.join("leaf.key")).unwrap();
    let server_config = Arc::new(
        ServerConfig::builder_with_provider(Arc::new(crypto_rustls::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf, ca], key)
            .unwrap(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let socket = accept_with_timeout(&listener).expect("openssl s_client did not connect");
        let mut stream = StreamOwned::new(ServerConnection::new(server_config).unwrap(), socket);
        let mut request = [0u8; 1024];
        let read = stream.read(&mut request).unwrap();
        assert!(request[..read].starts_with(b"GET "));
        stream
            .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        stream.flush().unwrap();
        assert_eq!(
            stream
                .conn
                .negotiated_key_exchange_group()
                .map(|group| u16::from(group.name())),
            Some(0x0019)
        );
    });

    let mut child = Command::new("openssl")
        .args([
            "s_client",
            "-connect",
            &format!("127.0.0.1:{port}"),
            "-groups",
            "P-521",
            "-tls1_3",
            "-quiet",
            "-CAfile",
        ])
        .arg(dir.join("ca.pem"))
        .arg("-verify_return_error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn openssl s_client");

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();

    let response = String::from_utf8_lossy(&output.stdout);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        response.contains("HTTP/1.0 200"),
        "OpenSSL rejected the {} certificate chain from our server: {response:?}",
        kind.label()
    );
}

#[test]
fn x25519_mlkem768_client_interop_with_openssl() {
    client_interop_with_openssl("X25519MLKEM768", 0x11ec);
}

#[test]
fn x25519_mlkem768_server_interop_with_openssl() {
    server_interop_with_openssl("X25519MLKEM768", 0x11ec);
}

#[test]
fn secp384r1_mlkem1024_client_interop_with_openssl() {
    client_interop_with_openssl("SecP384r1MLKEM1024", 0x11ed);
}

#[test]
fn secp384r1_mlkem1024_server_interop_with_openssl() {
    server_interop_with_openssl("SecP384r1MLKEM1024", 0x11ed);
}

#[test]
fn x448_client_interop_with_openssl() {
    client_interop_with_openssl("X448", 0x001e);
}

#[test]
fn x448_server_interop_with_openssl() {
    server_interop_with_openssl("X448", 0x001e);
}

#[test]
fn secp521r1_client_interop_with_openssl() {
    client_interop_with_openssl("P-521", 0x0019);
}

#[test]
fn p256_fallback_client_interop_with_openssl() {
    client_interop_with_openssl_and_provider("P-256", 0x0017, crypto_rustls::p256_provider());
}

#[test]
fn secp521r1_server_interop_with_openssl() {
    server_interop_with_openssl("P-521", 0x0019);
}

#[test]
fn p521_signature_verified_by_openssl() {
    if !openssl_available() {
        eprintln!("skipping: openssl unavailable");
        return;
    }

    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();

    let key = crypto::p521::SecretKey::generate().unwrap();
    let message = b"crypto_rustls P-521 OpenSSL interop";
    let raw = key.sign(message).unwrap();
    let signature = crypto::encoding::ecdsa::encode_signature_der(&raw[..66], &raw[66..]);
    let public = public_key_to_spki(&alg_id::ECDSA_P521, key.public_key().to_bytes());

    std::fs::write(dir.join("signature.der"), &signature).unwrap();
    std::fs::write(dir.join("message.bin"), message).unwrap();
    std::fs::write(dir.join("public.der"), public.as_ref()).unwrap();

    let status = Command::new("openssl")
        .args(["dgst", "-sha512", "-verify"])
        .arg(dir.join("public.der"))
        .arg("-keyform")
        .arg("DER")
        .arg("-signature")
        .arg(dir.join("signature.der"))
        .arg(dir.join("message.bin"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run openssl dgst");

    let _ = std::fs::remove_dir_all(&dir);
    assert!(status.success(), "OpenSSL rejected the P-521 signature");
}

#[test]
fn p521_certificate_chain_verified_by_webpki() {
    if !openssl_available() {
        eprintln!("skipping: openssl unavailable");
        return;
    }

    let dir = scratch_dir();
    std::fs::create_dir_all(&dir).unwrap();
    if !generate_chain(&dir, ChainKey::P521) {
        eprintln!("skipping: could not generate a P-521 certificate chain");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    let ca = CertificateDer::from_pem_file(dir.join("ca.pem")).unwrap();
    let leaf = CertificateDer::from_pem_file(dir.join("leaf.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(dir.join("leaf.key")).unwrap();

    let provider = crypto_rustls::default_provider();
    let server = ServerConfig::builder_with_provider(Arc::new(provider.clone()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf, ca.clone()], key)
        .unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(ca).unwrap();
    let client = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let (client_sock, server_sock) = UnixStream::pair().unwrap();
    let client_conn = ClientConnection::new(Arc::new(client), ServerName::try_from("localhost").unwrap()).unwrap();
    let server_conn = ServerConnection::new(Arc::new(server)).unwrap();
    let mut client_stream = StreamOwned::new(client_conn, client_sock);
    let mut server_stream = StreamOwned::new(server_conn, server_sock);

    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 5];
        server_stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping!");
        server_stream.write_all(b"pong!").unwrap();
        server_stream.flush().unwrap();
    });

    client_stream.write_all(b"ping!").unwrap();
    client_stream.flush().unwrap();
    let mut buf = [0u8; 5];
    client_stream.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"pong!");
    handle.join().unwrap();

    assert_eq!(
        client_stream
            .conn
            .negotiated_key_exchange_group()
            .map(|group| u16::from(group.name())),
        Some(0x11ec)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tls13_aes_256_gcm_sha384_client_interop_with_openssl() {
    client_cipher_interop_with_openssl(CipherSuite::TLS13_AES_256_GCM_SHA384);
}

#[test]
fn tls13_aes_256_gcm_sha384_server_interop_with_openssl() {
    server_cipher_interop_with_openssl(CipherSuite::TLS13_AES_256_GCM_SHA384);
}

#[test]
fn tls13_chacha20_poly1305_sha256_client_interop_with_openssl() {
    client_cipher_interop_with_openssl(CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
}

#[test]
fn tls13_chacha20_poly1305_sha256_server_interop_with_openssl() {
    server_cipher_interop_with_openssl(CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
}

#[test]
fn tls13_aes_128_gcm_sha256_client_interop_with_openssl() {
    client_cipher_interop_with_openssl(CipherSuite::TLS13_AES_128_GCM_SHA256);
}

#[test]
fn tls13_aes_128_gcm_sha256_server_interop_with_openssl() {
    server_cipher_interop_with_openssl(CipherSuite::TLS13_AES_128_GCM_SHA256);
}

#[test]
fn p256_certificate_chain_verified_by_client() {
    client_verifies_openssl_chain(ChainKey::P256);
}

#[test]
fn p384_certificate_chain_verified_by_client() {
    client_verifies_openssl_chain(ChainKey::P384);
}

#[test]
fn p521_certificate_chain_verified_by_client() {
    client_verifies_openssl_chain(ChainKey::P521);
}

#[test]
fn ed25519_certificate_chain_verified_by_client() {
    client_verifies_openssl_chain(ChainKey::Ed25519);
}

#[test]
fn rsa2048_certificate_chain_verified_by_client() {
    client_verifies_openssl_chain(ChainKey::Rsa2048);
}

#[test]
fn p384_certificate_chain_verified_by_openssl() {
    openssl_verifies_our_chain(ChainKey::P384);
}

#[test]
fn p521_certificate_chain_verified_by_openssl() {
    openssl_verifies_our_chain(ChainKey::P521);
}
