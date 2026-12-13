#![cfg(feature = "tokio")]

use std::{sync::Arc, time::Duration};

use quic::{
    Endpoint, EndpointConfig, ServerConfig, SystemRandom, TransportConfig,
    rustls::{ClientConfigImpl, ServerConfigImpl},
};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    version,
};

fn tls_configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    let certs = vec![
        CertificateDer::from(include_bytes!("../../http/tests/assets/mldsa65-leaf-cert.der").to_vec()),
        CertificateDer::from(include_bytes!("../../http/tests/assets/mldsa65-ca-cert.der").to_vec()),
    ];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        include_bytes!("../../http/tests/assets/mldsa65-leaf-key.der").to_vec(),
    ));
    let provider = Arc::new(crypto_rustls::default_provider());
    let mut server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    server.alpn_protocols = vec![b"h3".to_vec()];
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from(
            include_bytes!("../../http/tests/assets/mldsa65-ca-cert.der").to_vec(),
        ))
        .unwrap();
    let mut client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client.alpn_protocols = vec![b"h3".to_vec()];
    client.enable_early_data = false;
    (Arc::new(server), Arc::new(client))
}

#[tokio::test]
async fn handshake_and_echo() {
    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    echo_handshake(client_socket).await;
}

/// A client bound to an IPv6 socket must be able to reach an IPv4 server.
///
/// macOS rejects a raw IPv4 `sockaddr` on an IPv6 socket, so the endpoint maps
/// the destination to an IPv4-mapped IPv6 address.
#[tokio::test]
async fn dual_stack_client_reaches_ipv4_server() {
    let Ok(client_socket) = std::net::UdpSocket::bind("[::]:0") else {
        return;
    };
    echo_handshake(client_socket).await;
}

async fn echo_handshake(client_socket: std::net::UdpSocket) {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    transport.receive_window(quic::VarInt::from_u32(1024 * 1024));
    transport.stream_receive_window(quic::VarInt::from_u32(256 * 1024));
    server_config.transport_config(Arc::new(transport));
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let (client_conn, server_conn) = tokio::time::timeout(Duration::from_secs(10), async {
        let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
        tokio::join!(connecting, async {
            let incoming = server.accept().await.unwrap();
            incoming.accept().unwrap().await
        })
    })
    .await
    .expect("handshake timed out");
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();

    assert_eq!(
        client_conn
            .handshake_data()
            .and_then(|data| data.downcast::<quic::HandshakeData>().ok())
            .and_then(|d| d.protocol),
        Some(b"h3".to_vec())
    );

    let (mut send, _recv) = client_conn.open_bi().await.unwrap();
    send.write_all(b"hello").await.unwrap();
    send.finish().unwrap();

    let (_server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    let mut buf = [0u8; 5];
    let n = server_recv.read(&mut buf).await.unwrap().unwrap();
    assert_eq!(&buf[..n], b"hello");

    client_conn.close(0, b"done");
    server_conn.close(0, b"done");
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        client_conn.closed().await;
        server_conn.closed().await;
    })
    .await;
}

/// Establishes a connection and returns the `(client, server)` handles.
///
/// Both sides use short idle timeouts so a stalled test fails quickly
/// instead of hanging for the default timeout.
async fn handshake_connections() -> (quic::Connection, quic::Connection) {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    server_config.transport_config(Arc::new(transport));
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let (client, server) = tokio::time::timeout(Duration::from_secs(10), async {
        let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
        tokio::join!(connecting, async {
            let incoming = server.accept().await.unwrap();
            incoming.accept().unwrap().await
        })
    })
    .await
    .expect("handshake timed out");
    (client.unwrap(), server.unwrap())
}

/// Polls `future` once and then drops it, like `tokio::select!` does when
/// another branch completes first.
///
/// The future must not complete on the first poll: the point of the helper is
/// to drop a future whose command has been sent but whose reply has not
/// arrived yet.
async fn poll_once_then_drop<F>(future: F)
where
    F: Future,
    F::Output: core::fmt::Debug,
{
    tokio::pin!(future);
    tokio::select! {
        biased;
        result = &mut future => panic!("future completed early: {result:?}"),
        _ = std::future::ready(()) => {}
    }
}

/// A cancelled `accept_bi` must not lose a stream that was already queued.
///
/// The connection actor pops the stream from its accept queue when it
/// processes the accept command. If the accept future is dropped before the
/// reply is delivered, the stream must go back to the queue, or the peer waits
/// for a response that never comes.
#[tokio::test]
async fn cancelled_accept_bi_keeps_the_stream() {
    let (client, server) = handshake_connections().await;

    let (mut send, _recv) = client.open_bi().await.unwrap();
    send.write_all(b"hello").await.unwrap();
    // Let the stream reach the server's accept queue before cancelling.
    tokio::time::sleep(Duration::from_millis(50)).await;

    poll_once_then_drop(server.accept_bi()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (_send, mut recv) = tokio::time::timeout(Duration::from_secs(1), server.accept_bi())
        .await
        .expect("a cancelled accept must not lose the stream")
        .unwrap();
    let mut buf = [0u8; 5];
    let n = recv.read(&mut buf).await.unwrap().unwrap();
    assert_eq!(&buf[..n], b"hello");
}

/// A cancelled `accept_uni` must not lose a stream that was already queued.
#[tokio::test]
async fn cancelled_accept_uni_keeps_the_stream() {
    let (client, server) = handshake_connections().await;

    let mut send = client.open_uni().await.unwrap();
    send.write_all(b"hi").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    poll_once_then_drop(server.accept_uni()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut recv = tokio::time::timeout(Duration::from_secs(1), server.accept_uni())
        .await
        .expect("a cancelled accept must not lose the stream")
        .unwrap();
    let mut buf = [0u8; 2];
    let n = recv.read(&mut buf).await.unwrap().unwrap();
    assert_eq!(&buf[..n], b"hi");
}

/// A cancelled `open_bi` must not leak the stream it opened.
///
/// The abandoned stream is reset and stopped, so the peer sees a dead stream
/// instead of the client silently holding stream credit for a stream that
/// nobody owns.
#[tokio::test]
async fn cancelled_open_bi_abandons_the_stream() {
    let (client, server) = handshake_connections().await;

    poll_once_then_drop(client.open_bi()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (_send, mut recv) = tokio::time::timeout(Duration::from_secs(1), server.accept_bi())
        .await
        .expect("a cancelled open must reset the stream instead of leaking it")
        .unwrap();
    let mut buf = [0u8; 1];
    let error = recv.read(&mut buf).await.unwrap_err();
    assert!(matches!(error, quic::ReadError::Reset(_)), "{error:?}");
}

/// A cancelled `open_uni` must not leak the stream it opened.
#[tokio::test]
async fn cancelled_open_uni_abandons_the_stream() {
    let (client, server) = handshake_connections().await;

    poll_once_then_drop(client.open_uni()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut recv = tokio::time::timeout(Duration::from_secs(1), server.accept_uni())
        .await
        .expect("a cancelled open must reset the stream instead of leaking it")
        .unwrap();
    let mut buf = [0u8; 1];
    let error = recv.read(&mut buf).await.unwrap_err();
    assert!(matches!(error, quic::ReadError::Reset(_)), "{error:?}");
}

async fn run_handshake(version: quic::protocol::version::Version, retry: bool) {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    server_config.transport_config(Arc::new(transport));
    let mut endpoint_config = EndpointConfig::new(reset.clone());
    endpoint_config.retry(retry);
    let server = Endpoint::new(
        endpoint_config,
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    client_config.version(version);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();

    let (mut send, _recv) = client_conn.open_bi().await.unwrap();
    send.write_all(b"version").await.unwrap();
    send.finish().unwrap();
    let (_server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    let mut buf = [0u8; 7];
    let n = server_recv.read(&mut buf).await.unwrap().unwrap();
    assert_eq!(&buf[..n], b"version");

    client_conn.close(0, b"done");
    server_conn.close(0, b"done");
}

#[tokio::test]
async fn handshake_v2() {
    run_handshake(quic::protocol::version::Version::V2, false).await;
}

#[tokio::test]
async fn handshake_with_retry() {
    run_handshake(quic::protocol::version::Version::V1, true).await;
}

#[tokio::test]
async fn handshake_v2_with_retry() {
    run_handshake(quic::protocol::version::Version::V2, true).await;
}

#[tokio::test]
async fn keep_alive_prevents_idle_timeout() {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_millis(400)).unwrap()));
    // Keep-alives are sent well inside the idle timeout so a quiet connection
    // stays open without application traffic.
    transport.keep_alive_interval(Some(Duration::from_millis(50)));
    server_config.transport_config(Arc::new(transport));
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_millis(400)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();

    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(client_conn.close_reason().is_none(), "client idle timed out");
    assert!(server_conn.close_reason().is_none(), "server idle timed out");

    let (mut send, _recv) = client_conn.open_bi().await.unwrap();
    send.write_all(b"alive").await.unwrap();
    send.finish().unwrap();
    let (_server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    let mut buf = [0u8; 5];
    let n = server_recv.read(&mut buf).await.unwrap().unwrap();
    assert_eq!(&buf[..n], b"alive");

    client_conn.close(0, b"done");
    server_conn.close(0, b"done");
}

async fn wait_for_connection_count(endpoint: &Endpoint, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if endpoint.connection_count() == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "connection count did not reach {expected}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn dropping_connecting_cancels_the_handshake() {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    server_config.max_incoming(8);
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let client_config = quic::ClientConfig::new(client_crypto);

    let connecting = client
        .connect_with(client_config.clone(), server_addr, "example.com")
        .unwrap();
    assert_eq!(client.connection_count(), 1);
    drop(connecting);

    // Dropping the only handle closes the connection immediately instead of
    // leaving the actor alive until the handshake or idle timeout.
    wait_for_connection_count(&client, 0).await;

    // Cancellation must not poison the endpoint.
    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();
    assert!(client_conn.close_reason().is_none());

    client_conn.close(0, b"done");
    server_conn.close(0, b"done");
}

#[tokio::test]
async fn dropping_incoming_cancels_the_server_handshake() {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    // Only one pre-handshake slot: the dropped incoming connection must free
    // it for the next client.
    server_config.max_incoming(1);
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let client_config = quic::ClientConfig::new(client_crypto);

    let connecting = client
        .connect_with(client_config.clone(), server_addr, "example.com")
        .unwrap();
    let incoming = server.accept().await.unwrap();
    drop(incoming);

    let result = tokio::time::timeout(Duration::from_secs(2), connecting)
        .await
        .expect("client handshake hung after the server dropped the incoming connection");
    assert!(result.is_err(), "client handshake unexpectedly succeeded");
    wait_for_connection_count(&server, 0).await;

    // The handshaking slot must be available again.
    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();
    assert!(client_conn.close_reason().is_none());

    client_conn.close(0, b"done");
    server_conn.close(0, b"done");
}

#[tokio::test]
async fn dropping_established_connection_closes_the_peer() {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let server_config = ServerConfig::new(server_crypto, token);
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let client_config = quic::ClientConfig::new(client_crypto);

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();

    drop(client_conn);
    let closed = tokio::time::timeout(Duration::from_secs(2), server_conn.closed())
        .await
        .expect("peer did not observe the close");
    assert!(
        matches!(
            closed,
            quic::ConnectionError::ConnectionClosed {
                code: 0,
                ..
            }
        ),
        "unexpected close reason: {closed:?}"
    );
    wait_for_connection_count(&client, 0).await;
    wait_for_connection_count(&server, 0).await;
}

#[tokio::test]
async fn key_update_round_trip() {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(10)).unwrap()));
    transport.receive_window(quic::VarInt::from_u32(8 * 1024 * 1024));
    transport.stream_receive_window(quic::VarInt::from_u32(8 * 1024 * 1024));
    server_config.transport_config(Arc::new(transport));
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(10)).unwrap()));
    transport.receive_window(quic::VarInt::from_u32(8 * 1024 * 1024));
    transport.stream_receive_window(quic::VarInt::from_u32(8 * 1024 * 1024));
    client_config.transport_config(Arc::new(transport));

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();

    // Force a client-initiated update before the first stream byte so the
    // server has to rotate on the very first short-header packet it sees.
    client_conn.force_key_update();
    let data = vec![0x5a; 256 * 1024];
    let (mut send, mut recv) = client_conn.open_bi().await.unwrap();
    send.write_all(&data).await.unwrap();
    send.finish().unwrap();

    let (mut server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    let mut received = vec![0u8; data.len()];
    server_recv.read_exact(&mut received).await.unwrap();
    assert_eq!(received, data);

    // The server now has the client's new phase. Force its own update and
    // send the echo under a second new phase.
    server_conn.force_key_update();
    server_send.write_all(&data[..64 * 1024]).await.unwrap();
    server_send.finish().unwrap();

    let mut echo = vec![0u8; 64 * 1024];
    recv.read_exact(&mut echo).await.unwrap();
    assert_eq!(echo, data[..64 * 1024]);

    client_conn.close(0, b"done");
    server_conn.close(0, b"done");
}

fn encode_version_negotiation(dcid: &[u8], scid: &[u8], versions: &[u32]) -> Vec<u8> {
    let mut out = vec![0xc0, 0, 0, 0, 0];
    out.push(dcid.len() as u8);
    out.extend_from_slice(dcid);
    out.push(scid.len() as u8);
    out.extend_from_slice(scid);
    for version in versions {
        out.extend_from_slice(&version.to_be_bytes());
    }
    out
}

#[tokio::test]
async fn version_negotiation_falls_back_to_v1() {
    use quic::protocol::{
        packet::{PacketHeader, parse_invariant},
        version::{VERSION_1, VERSION_2, Version},
    };

    let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = server.local_addr().unwrap();
    let (_server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    client_config.version(Version::V2);
    client_config.supported_versions(vec![VERSION_2, VERSION_1]);

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();

    let mut buf = vec![0u8; 2048];
    let (n, peer) = tokio::time::timeout(Duration::from_secs(2), server.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let first = bytes::Bytes::copy_from_slice(&buf[..n]);
    let (header, _) = parse_invariant(&first, 8, false).unwrap();
    let PacketHeader::Long {
        version,
        dst_cid,
        src_cid,
        ..
    } = header
    else {
        panic!("expected an Initial packet");
    };
    assert_eq!(version, Version::V2);

    // Reply with a Version Negotiation that only offers v1.
    let vn = encode_version_negotiation(src_cid.as_bytes(), dst_cid.as_bytes(), &[VERSION_1]);
    server.send_to(&vn, peer).await.unwrap();

    let mut saw_v1 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let Ok(Ok((n, _))) = tokio::time::timeout_at(deadline, server.recv_from(&mut buf)).await else {
            break;
        };
        let packet = bytes::Bytes::copy_from_slice(&buf[..n]);
        let Ok((header, _)) = parse_invariant(&packet, 8, false) else {
            continue;
        };
        let PacketHeader::Long {
            version,
            dst_cid: new_dcid,
            ..
        } = header
        else {
            continue;
        };
        if version == Version::V1 {
            assert_ne!(new_dcid, dst_cid, "fallback must use a fresh destination CID");
            saw_v1 = true;
            break;
        }
    }
    assert!(saw_v1, "client did not retry with the negotiated version");

    drop(connecting);
}

#[tokio::test]
async fn client_migration_validates_a_new_path() {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    transport.max_concurrent_bidi_streams(quic::VarInt::from_u32(16));
    server_config.transport_config(Arc::new(transport));
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();

    // Force a path validation and CID rotation. The address is unchanged, but
    // the connection must complete the PATH_CHALLENGE/PATH_RESPONSE exchange
    // and keep data flowing under the newly selected peer CID.
    let cid_before = client_conn.remote_connection_id().unwrap();
    assert!(client_conn.migrate(server_addr), "migration should be accepted");

    let (mut send, mut recv) = client_conn.open_bi().await.unwrap();
    send.write_all(b"hello after migration").await.unwrap();
    let (mut server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    let mut buf = [0u8; 21];
    server_recv.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"hello after migration");

    server_send.write_all(b"migrated").await.unwrap();
    server_send.finish().unwrap();
    let mut reply = [0u8; 8];
    recv.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"migrated");
    assert_ne!(client_conn.remote_connection_id().unwrap(), cid_before);
}

#[tokio::test]
async fn preferred_address_is_used_after_handshake() {
    use std::net::SocketAddrV4;

    use quic::protocol::{cid::ConnectionId, transport_params::PreferredAddress};

    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let preferred_cid = ConnectionId::new(&[0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58]).unwrap();
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    transport.preferred_address(Some(PreferredAddress {
        ipv4: Some(SocketAddrV4::new(
            match server_addr.ip() {
                std::net::IpAddr::V4(ip) => ip,
                std::net::IpAddr::V6(_) => std::net::Ipv4Addr::LOCALHOST,
            },
            server_addr.port(),
        )),
        ipv6: None,
        connection_id: preferred_cid.clone(),
        reset_token: [0x42; 16],
    }));
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    server_config.transport_config(Arc::new(transport));
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();

    // Give the client time to validate the advertised preferred address.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        client_conn.remote_connection_id().unwrap(),
        preferred_cid,
        "client should switch to the preferred-address CID"
    );

    let (mut send, mut recv) = client_conn.open_bi().await.unwrap();
    send.write_all(b"preferred").await.unwrap();
    send.finish().unwrap();
    let (mut server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    let mut buf = [0u8; 9];
    server_recv.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"preferred");
    server_send.write_all(b"ok").await.unwrap();
    server_send.finish().unwrap();
    let mut reply = [0u8; 2];
    recv.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"ok");
}

#[tokio::test]
async fn disable_active_migration_is_honored() {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    server_config.migration(false);
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, _server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    assert!(!client_conn.migrate(server_addr));
}

#[tokio::test]
async fn server_validates_a_rebound_client_address() {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    server_config.transport_config(Arc::new(transport));
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    // The relay hides the client's real source address from the server. When
    // the client later migrates to the server directly, the server sees a
    // NAT-rebinding-style address change and must validate it.
    let relay = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay.local_addr().unwrap();
    let relay_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        let mut client_peer = None;
        loop {
            let Ok((n, from)) = relay.recv_from(&mut buf).await else {
                break;
            };
            if from == server_addr {
                if let Some(peer) = client_peer {
                    let _ = relay.send_to(&buf[..n], peer).await;
                }
            } else {
                client_peer = Some(from);
                let _ = relay.send_to(&buf[..n], server_addr).await;
            }
        }
    });

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let connecting = client.connect_with(client_config, relay_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    let client_conn = client_conn.unwrap();
    let server_conn = server_conn.unwrap();
    assert_eq!(client_conn.remote_address(), relay_addr);
    assert_eq!(server_conn.remote_address(), relay_addr);

    assert!(client_conn.migrate(server_addr));
    let (mut send, mut recv) = client_conn.open_bi().await.unwrap();
    send.write_all(b"rebound").await.unwrap();
    let (mut server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    let mut buf = [0u8; 7];
    server_recv.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"rebound");
    server_send.write_all(b"ok").await.unwrap();
    server_send.finish().unwrap();
    let mut reply = [0u8; 2];
    recv.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"ok");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(client_conn.remote_address(), server_addr);
    assert_ne!(server_conn.remote_address(), relay_addr);
    relay_task.abort();
}

async fn connected_pair() -> (Endpoint, Endpoint, quic::Connection, quic::Connection) {
    let (server_tls, client_tls) = tls_configs();
    let mut rng = SystemRandom::new();
    let reset = Arc::new(quic::ResetKey::new(&mut rng).unwrap());
    let token = Arc::new(quic::protocol::token::TokenKey::new(&mut rng).unwrap());

    let server_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let server_addr = server_socket.local_addr().unwrap();
    let server_crypto = Arc::new(ServerConfigImpl::new(server_tls).unwrap());
    let mut server_config = ServerConfig::new(server_crypto, token);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    server_config.transport_config(Arc::new(transport));
    let server = Endpoint::new(
        EndpointConfig::new(reset.clone()),
        Some(server_config),
        server_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();

    let client_socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let client = Endpoint::new(
        EndpointConfig::new(reset),
        None,
        client_socket,
        quic::default_runtime().unwrap(),
    )
    .unwrap();
    let client_crypto = Arc::new(ClientConfigImpl::new(client_tls).unwrap());
    let mut client_config = quic::ClientConfig::new(client_crypto);
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(quic::IdleTimeout::try_from(Duration::from_secs(5)).unwrap()));
    client_config.transport_config(Arc::new(transport));

    let connecting = client.connect_with(client_config, server_addr, "example.com").unwrap();
    let (client_conn, server_conn) = tokio::join!(connecting, async {
        let incoming = server.accept().await.unwrap();
        incoming.accept().unwrap().await
    });
    (server, client, client_conn.unwrap(), server_conn.unwrap())
}

#[tokio::test]
async fn reset_stream_reaches_the_peer() {
    let (_server, _client, client_conn, server_conn) = connected_pair().await;

    let (mut send, _recv) = client_conn.open_bi().await.unwrap();
    send.reset(42).unwrap();

    let (_server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    let error = server_recv.read(&mut [0u8; 16]).await.unwrap_err();
    assert!(matches!(error, quic::ReadError::Reset(42)), "unexpected error: {error:?}");
}

#[tokio::test]
async fn stop_sending_reaches_the_peer() {
    let (_server, _client, client_conn, server_conn) = connected_pair().await;

    let (mut send, _recv) = client_conn.open_bi().await.unwrap();
    send.write_all(b"x").await.unwrap();
    let (_server_send, mut server_recv) = server_conn.accept_bi().await.unwrap();
    server_recv.stop(7).unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !send.is_stopped().await {
        assert!(tokio::time::Instant::now() < deadline, "STOP_SENDING did not arrive");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn facade_handles_many_concurrent_connections() {
    let mut tasks = Vec::new();
    for _ in 0..16 {
        tasks.push(tokio::spawn(async move {
            let (_server_endpoint, _client_endpoint, client, server) = connected_pair().await;
            let (mut send, mut recv) = client.open_bi().await.unwrap();
            send.write_all(b"hello").await.unwrap();
            send.finish().unwrap();

            let (mut server_send, mut server_recv) = server.accept_bi().await.unwrap();
            let mut body = [0u8; 5];
            server_recv.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"hello");
            server_send.write_all(b"ok").await.unwrap();
            server_send.finish().unwrap();

            let mut reply = [0u8; 2];
            recv.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"ok");
            client.close(0, b"done");
            server.close(0, b"done");
        }));
    }
    for task in tasks {
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("connection task timed out")
            .expect("connection task panicked");
    }
}

#[tokio::test]
async fn closed_connections_are_reaped() {
    let (server_endpoint, client_endpoint, client, server) = connected_pair().await;
    assert_eq!(client_endpoint.connection_count(), 1);
    assert_eq!(server_endpoint.connection_count(), 1);

    client.close(0, b"done");
    server.close(0, b"done");
    tokio::time::timeout(Duration::from_secs(5), client_endpoint.wait_idle())
        .await
        .expect("client endpoint did not become idle");
    tokio::time::timeout(Duration::from_secs(5), server_endpoint.wait_idle())
        .await
        .expect("server endpoint did not become idle");
    assert_eq!(client_endpoint.connection_count(), 0);
    assert_eq!(server_endpoint.connection_count(), 0);
}
