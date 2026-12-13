//! Interoperability tests against quiche (RFC 9000 v1).
//!
//! quiche 0.30 only supports QUIC v1, so these tests cover v1, Retry, and
//! DATAGRAM. Enable them with `--features quiche`; BoringSSL is built from
//! source and needs CMake and Perl.

#![cfg(feature = "quiche")]

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use bytes::Bytes;
use quic::{
    Endpoint, EndpointConfig, ServerConfig, SystemRandom, TransportConfig,
    rustls::{ClientConfigImpl, ServerConfigImpl},
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    version,
};
use tokio::time::timeout;

const ALPN: &[u8] = b"interop";
const MAX_DATAGRAM: usize = 1350;

fn our_server_tls() -> Arc<rustls::ServerConfig> {
    // quiche uses BoringSSL, which in this test build does not negotiate
    // ML-DSA certificates. Use the P-256 test certificate instead.
    let certs = vec![CertificateDer::from(include_bytes!("./assets/cert.der").to_vec())];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(include_bytes!("./assets/key.der").to_vec()));
    let provider = Arc::new(crypto_rustls::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.max_early_data_size = 0;
    Arc::new(config)
}

fn our_client_tls(root_der: &[u8]) -> Arc<rustls::ClientConfig> {
    let provider = Arc::new(crypto_rustls::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(root_der.to_vec())).unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.enable_early_data = false;
    Arc::new(config)
}

async fn our_server(retry: bool) -> (SocketAddr, quic::Endpoint) {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let mut rng = SystemRandom::new();
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let crypto = Arc::new(ServerConfigImpl::new(our_server_tls()).unwrap());
    let mut config = ServerConfig::new(crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()));
    config.transport_config(Arc::new(transport));
    let mut endpoint_config = EndpointConfig::new(reset);
    endpoint_config.retry(retry);
    let endpoint = Endpoint::new(endpoint_config, Some(config), socket, quic::default_runtime().unwrap()).unwrap();
    (addr, endpoint)
}

async fn our_client(server: SocketAddr, root_der: &[u8]) -> quic::Connection {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let endpoint = Endpoint::new(EndpointConfig::new(reset), None, socket, quic::default_runtime().unwrap()).unwrap();
    let crypto = Arc::new(ClientConfigImpl::new(our_client_tls(root_der)).unwrap());
    let mut config = quic::ClientConfig::new(crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()));
    config.transport_config(Arc::new(transport));
    endpoint
        .connect_with(config, server, "example.com")
        .unwrap()
        .await
        .unwrap()
}

fn quiche_client_config() -> quiche::Config {
    let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
    config.verify_peer(false);
    config.set_application_protos(&[ALPN]).unwrap();
    config.set_max_idle_timeout(10_000);
    config.set_max_recv_udp_payload_size(MAX_DATAGRAM);
    config.set_max_send_udp_payload_size(MAX_DATAGRAM);
    config.set_initial_max_data(10_000_000);
    config.set_initial_max_stream_data_bidi_local(1_000_000);
    config.set_initial_max_stream_data_bidi_remote(1_000_000);
    config.set_initial_max_streams_bidi(100);
    config.set_initial_max_streams_uni(100);
    config.enable_dgram(true, 64, 64);
    config
}

fn quiche_server_config() -> quiche::Config {
    let mut config = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
    config
        .load_cert_chain_from_pem_file(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/assets/cert.pem"))
        .unwrap();
    config
        .load_priv_key_from_pem_file(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/assets/key.pem"))
        .unwrap();
    config.set_application_protos(&[ALPN]).unwrap();
    config.set_max_idle_timeout(10_000);
    config.set_max_recv_udp_payload_size(MAX_DATAGRAM);
    config.set_max_send_udp_payload_size(MAX_DATAGRAM);
    config.set_initial_max_data(10_000_000);
    config.set_initial_max_stream_data_bidi_local(1_000_000);
    config.set_initial_max_stream_data_bidi_remote(1_000_000);
    config.set_initial_max_streams_bidi(100);
    config.set_initial_max_streams_uni(100);
    config.enable_dgram(true, 64, 64);
    config
}

fn spawn_quiche_server() -> (SocketAddr, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
    let addr = socket.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let handle = std::thread::spawn(move || {
        let mut config = quiche_server_config();
        let mut conns: Vec<(quiche::Connection, SocketAddr)> = Vec::new();
        let mut buf = [0u8; 65535];
        let mut out = [0u8; MAX_DATAGRAM];
        while !stop_flag.load(Ordering::Acquire) {
            if let Some((conn, _)) = conns.first_mut() {
                // Echo stream data back on the same stream.
                let readable: Vec<u64> = conn.readable().collect();
                for id in readable {
                    let mut data = vec![0u8; 16 * 1024];
                    loop {
                        match conn.stream_recv(id, &mut data) {
                            Ok((n, fin)) => {
                                if n > 0 || fin {
                                    let _ = conn.stream_send(id, &data[..n], fin);
                                }
                                if fin || n == 0 {
                                    break;
                                }
                            }
                            Err(quiche::Error::Done) => break,
                            Err(_) => break,
                        }
                    }
                }
                while let Ok(n) = conn.dgram_recv(&mut buf) {
                    let _ = conn.dgram_send(&buf[..n]);
                }
                loop {
                    match conn.send(&mut out) {
                        Ok((len, info)) => {
                            let _ = socket.send_to(&out[..len], info.to);
                        }
                        Err(quiche::Error::Done) => break,
                        Err(_) => break,
                    }
                }
                if conn.timeout().is_some_and(|timeout| timeout.is_zero()) {
                    conn.on_timeout();
                }
            }
            match socket.recv_from(&mut buf) {
                Ok((len, from)) => {
                    if let Some((conn, _)) = conns.first_mut() {
                        let _ = conn.recv(
                            &mut buf[..len],
                            quiche::RecvInfo {
                                from,
                                to: addr,
                            },
                        );
                    } else {
                        let scid = quiche::ConnectionId::from_ref(&[0x11; 16]);
                        match quiche::accept(&scid, None, addr, from, &mut config) {
                            Ok(mut conn) => {
                                let _ = conn.recv(
                                    &mut buf[..len],
                                    quiche::RecvInfo {
                                        from,
                                        to: addr,
                                    },
                                );
                                conns.push((conn, from));
                            }
                            Err(_) => {}
                        }
                    }
                }
                Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                }
                Err(_) => break,
            }
        }
    });
    (addr, stop, handle)
}

fn spawn_quiche_client(server: SocketAddr) -> (Arc<AtomicBool>, std::thread::JoinHandle<()>, mpsc::Receiver<Vec<u8>>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(2))).unwrap();
        let local = socket.local_addr().unwrap();
        let mut config = quiche_client_config();
        let scid = quiche::ConnectionId::from_ref(&[0x22; 16]);
        let mut conn = match quiche::connect(Some("example.com"), &scid, local, server, &mut config) {
            Ok(conn) => conn,
            Err(_) => return,
        };
        let mut sent = false;
        let mut received = Vec::new();
        let mut buf = [0u8; 65535];
        let mut out = [0u8; MAX_DATAGRAM];
        while !stop_flag.load(Ordering::Acquire) {
            if conn.is_established() && !sent {
                if conn.stream_send(0, b"hello stdx", true).is_ok() {
                    sent = true;
                }
            }
            let readable: Vec<u64> = conn.readable().collect();
            for id in readable {
                let mut data = vec![0u8; 16 * 1024];
                if let Ok((n, fin)) = conn.stream_recv(id, &mut data) {
                    received.extend_from_slice(&data[..n]);
                    if fin {
                        let _ = tx.send(std::mem::take(&mut received));
                        return;
                    }
                }
            }
            loop {
                match conn.send(&mut out) {
                    Ok((len, info)) => {
                        let _ = socket.send_to(&out[..len], info.to);
                    }
                    Err(quiche::Error::Done) => break,
                    Err(_) => break,
                }
            }
            if conn.timeout().is_some_and(|timeout| timeout.is_zero()) {
                conn.on_timeout();
            }
            match socket.recv_from(&mut buf) {
                Ok((len, from)) => {
                    let _ = conn.recv(
                        &mut buf[..len],
                        quiche::RecvInfo {
                            from,
                            to: local,
                        },
                    );
                }
                Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                }
                Err(_) => break,
            }
            if conn.is_closed() {
                break;
            }
        }
    });
    (stop, handle, rx)
}

#[tokio::test(flavor = "multi_thread")]
async fn quiche_client_to_our_server() {
    let (addr, endpoint) = our_server(false).await;
    let server = tokio::spawn(async move {
        let incoming = endpoint.accept().await.unwrap();
        let connection = incoming.accept().unwrap().await.unwrap();
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let mut data = Vec::new();
        while let Some(chunk) = recv.read_chunk(4096, true).await.unwrap() {
            data.extend_from_slice(&chunk.bytes);
        }
        send.write_all(&data).await.unwrap();
        send.finish().unwrap();
        let _ = connection.closed().await;
    });

    let (stop, handle, rx) = spawn_quiche_client(addr);
    let received = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("quiche client should receive the echo");
    assert_eq!(received, b"hello stdx");
    stop.store(true, Ordering::Release);
    let _ = handle.join();
    let _ = timeout(Duration::from_secs(5), server).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn our_client_to_quiche_server() {
    let (addr, stop, handle) = spawn_quiche_server();
    let root = include_bytes!("./assets/ca.der");
    let connection = our_client(addr, root).await;
    let (mut send, mut recv) = connection.open_bi().await.unwrap();
    send.write_all(b"hello quiche").await.unwrap();
    send.finish().unwrap();
    let mut data = Vec::new();
    while let Some(chunk) = recv.read_chunk(4096, true).await.unwrap() {
        data.extend_from_slice(&chunk.bytes);
    }
    assert_eq!(data, b"hello quiche");
    connection.close(0, b"done");
    stop.store(true, Ordering::Release);
    let _ = handle.join();
}

#[tokio::test(flavor = "multi_thread")]
async fn quiche_client_to_our_retry_server() {
    let (addr, endpoint) = our_server(true).await;
    let server = tokio::spawn(async move {
        let incoming = endpoint.accept().await.unwrap();
        let connection = incoming.accept().unwrap().await.unwrap();
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let mut data = Vec::new();
        while let Some(chunk) = recv.read_chunk(4096, true).await.unwrap() {
            data.extend_from_slice(&chunk.bytes);
        }
        send.write_all(&data).await.unwrap();
        send.finish().unwrap();
        let _ = connection.closed().await;
    });

    let (stop, handle, rx) = spawn_quiche_client(addr);
    let received = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("quiche client should complete Retry and receive the echo");
    assert_eq!(received, b"hello stdx");
    stop.store(true, Ordering::Release);
    let _ = handle.join();
    let _ = timeout(Duration::from_secs(5), server).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn our_client_datagram_to_quiche_server() {
    let (addr, stop, handle) = spawn_quiche_server();
    let root = include_bytes!("./assets/ca.der");
    let connection = our_client(addr, root).await;
    connection.send_datagram(Bytes::from_static(b"datagram")).unwrap();
    let received = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(data) = connection.recv_datagram() {
                return data;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("quiche server should echo the datagram");
    assert_eq!(&received[..], b"datagram");
    connection.close(0, b"done");
    stop.store(true, Ordering::Release);
    let _ = handle.join();
}
