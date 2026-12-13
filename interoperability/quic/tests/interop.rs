//! Loopback interoperability tests against quinn.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use quic::{
    Endpoint, EndpointConfig, ServerConfig, SystemRandom, TransportConfig,
    rustls::{ClientConfigImpl, ServerConfigImpl},
};
use quinn::{ClientConfig as QuinnClientConfig, ServerConfig as QuinnServerConfig, crypto::rustls::QuicClientConfig};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    version,
};
use tokio::time::timeout;

const ALPN: &[u8] = b"interop";

fn certs() -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
    (
        vec![
            CertificateDer::from(include_bytes!("../../../http/tests/assets/mldsa65-leaf-cert.der").to_vec()),
            CertificateDer::from(include_bytes!("../../../http/tests/assets/mldsa65-ca-cert.der").to_vec()),
        ],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            include_bytes!("../../../http/tests/assets/mldsa65-leaf-key.der").to_vec(),
        )),
    )
}

fn server_tls() -> Arc<rustls::ServerConfig> {
    let (certs, key) = certs();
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

fn client_tls() -> Arc<rustls::ClientConfig> {
    let provider = Arc::new(crypto_rustls::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(
            include_bytes!("../../../http/tests/assets/mldsa65-ca-cert.der").to_vec(),
        ))
        .unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![ALPN.to_vec()];
    config.enable_early_data = false;
    Arc::new(config)
}

async fn our_server() -> (SocketAddr, quic::Endpoint) {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let mut rng = SystemRandom::new();
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let crypto = Arc::new(ServerConfigImpl::new(server_tls()).unwrap());
    let mut config = ServerConfig::new(crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()));
    config.transport_config(Arc::new(transport));
    let endpoint = Endpoint::new(
        EndpointConfig::new(reset),
        Some(config),
        socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    (addr, endpoint)
}

async fn our_client(server: SocketAddr) -> quic::Connection {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let endpoint = Endpoint::new(EndpointConfig::new(reset), None, socket, quic::default_runtime().unwrap()).unwrap();
    let crypto = Arc::new(ClientConfigImpl::new(client_tls()).unwrap());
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

async fn quinn_server() -> (SocketAddr, quinn::Endpoint) {
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from((*server_tls()).clone()).unwrap();
    let config = QuinnServerConfig::with_crypto(Arc::new(crypto));
    let endpoint = quinn::Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = endpoint.local_addr().unwrap();
    (addr, endpoint)
}

async fn quinn_client(server: SocketAddr) -> quinn::Connection {
    let crypto = QuicClientConfig::try_from((*client_tls()).clone()).unwrap();
    let config = QuinnClientConfig::new(Arc::new(crypto));
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(config);
    endpoint.connect(server, "example.com").unwrap().await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn our_client_to_quinn_server() {
    let (addr, endpoint) = quinn_server().await;
    let server = tokio::spawn(async move {
        let connection = endpoint.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        let mut data = Vec::new();
        while let Ok(Some(chunk)) = recv.read_chunk(4096, true).await {
            if chunk.bytes.is_empty() {
                break;
            }
            data.extend_from_slice(&chunk.bytes);
        }
        send.write_all(&data).await.unwrap();
        send.finish().unwrap();
        connection.closed().await;
    });

    let connection = our_client(addr).await;
    let (mut send, mut recv) = connection.open_bi().await.unwrap();
    send.write_all(b"hello quinn").await.unwrap();
    send.finish().unwrap();
    let mut data = Vec::new();
    while let Some(chunk) = recv.read_chunk(4096, true).await.unwrap() {
        data.extend_from_slice(&chunk.bytes);
    }
    assert_eq!(data, b"hello quinn");
    connection.close(0, b"done");
    let _ = timeout(Duration::from_secs(5), server).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn quinn_client_to_our_server() {
    let (addr, endpoint) = our_server().await;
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

    let connection = quinn_client(addr).await;
    let (mut send, mut recv) = connection.open_bi().await.unwrap();
    send.write_all(b"hello stdx").await.unwrap();
    send.finish().unwrap();
    let mut data = Vec::new();
    while let Ok(Some(chunk)) = recv.read_chunk(4096, true).await {
        if chunk.bytes.is_empty() {
            break;
        }
        data.extend_from_slice(&chunk.bytes);
    }
    assert_eq!(data, b"hello stdx");
    connection.close(0u32.into(), b"done");
    let _ = timeout(Duration::from_secs(5), server).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn datagrams_between_our_server_and_quinn_client() {
    let (addr, endpoint) = our_server().await;
    let server = tokio::spawn(async move {
        let incoming = endpoint.accept().await.unwrap();
        let connection = incoming.accept().unwrap().await.unwrap();
        let data = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(data) = connection.recv_datagram() {
                    return data;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(&data[..], b"datagram");
        let _ = connection.closed().await;
    });

    let connection = quinn_client(addr).await;
    // quinn's DATAGRAM extension is optional in its transport config.
    connection.send_datagram(Bytes::from_static(b"datagram")).unwrap();
    connection.close(0u32.into(), b"done");
    let _ = timeout(Duration::from_secs(5), server).await;
}
