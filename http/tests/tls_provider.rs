//! Per-connection TLS configuration selection.

#![allow(clippy::result_large_err)]

mod common;

use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use common::{StaticDns, ca_certificate, server_config};
use http::{
    Client, Method, Request, Response,
    server::{BoxFuture, ConnectionMeta, HttpServer, HttpServerConfig, TlsConfigProvider},
};
use rustls::{ServerConfig, server::ClientHello};
use tokio::sync::watch;

async fn handler(_request: Request) -> Result<Response, Response> {
    Ok(Response::from_text("ok"))
}

struct Running {
    port: u16,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<Result<(), http::server::Error>>,
}

impl Running {
    async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.task.await;
    }
}

async fn run(provider: Option<Arc<dyn TlsConfigProvider>>, handshake_timeout: Duration) -> Running {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (shutdown, mut rx) = watch::channel(false);
    let config = HttpServerConfig {
        tls: Some(Arc::new(server_config(&[b"http/1.1"]))),
        tls_provider: provider,
        http2: None,
        handshake_timeout,
        ..Default::default()
    };
    let task = tokio::spawn(
        HttpServer::new(handler, config)
            .shutdown(async move {
                let _ = rx.changed().await;
            })
            .serve(listener),
    );
    Running {
        port,
        shutdown,
        task,
    }
}

fn client() -> Client {
    Client::new()
        .add_root_certificate(ca_certificate())
        .dns_resolver(StaticDns::new().with("example.com", vec![Ipv4Addr::LOCALHOST.into()]))
        .build()
        .expect("client")
}

async fn get(port: u16) -> Result<Response, http::Error> {
    client()
        .send(Request::new(Method::GET, format!("https://example.com:{port}/")).expect("request"))
        .await
}

#[derive(Default)]
struct Recording {
    seen: Mutex<Vec<(Option<String>, Vec<String>, Option<u16>)>>,
    config: Mutex<Option<Arc<ServerConfig>>>,
}

impl TlsConfigProvider for Recording {
    fn get_tls_config<'a>(
        &'a self,
        meta: &'a ConnectionMeta,
        hello: ClientHello<'a>,
    ) -> BoxFuture<'a, Option<Arc<ServerConfig>>> {
        self.seen.lock().expect("seen").push((
            hello.server_name().map(ToOwned::to_owned),
            hello
                .alpn()
                .map(|protocols| {
                    protocols
                        .map(|value| String::from_utf8_lossy(value).into_owned())
                        .collect()
                })
                .unwrap_or_default(),
            meta.peer.as_socket_addr().map(|address| address.port()),
        ));
        let config = self.config.lock().expect("config").clone();
        Box::pin(async move { config })
    }
}

#[tokio::test]
async fn the_provider_is_called_with_sni_and_peer() {
    let provider = Arc::new(Recording::default());
    *provider.config.lock().expect("config") = Some(Arc::new(server_config(&[b"http/1.1"])));
    let server = run(Some(provider.clone()), Duration::from_secs(2)).await;

    let response = get(server.port).await.expect("request");
    assert_eq!(response.status(), http::StatusCode::OK);
    assert_eq!(&response.bytes().await.expect("body")[..], b"ok");

    {
        let seen = provider.seen.lock().expect("seen");
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].0.as_deref(), Some("example.com"));
        assert!(seen[0].1.iter().any(|protocol| protocol == "http/1.1"), "{seen:?}");
        assert!(seen[0].2.is_some(), "the peer address is available");
    }

    server.shutdown().await;
}

#[tokio::test]
async fn none_uses_the_base_config() {
    struct NoOverride;
    impl TlsConfigProvider for NoOverride {
        fn get_tls_config<'a>(
            &'a self,
            _meta: &'a ConnectionMeta,
            _hello: ClientHello<'a>,
        ) -> BoxFuture<'a, Option<Arc<ServerConfig>>> {
            Box::pin(async move { None })
        }
    }

    let server = run(Some(Arc::new(NoOverride)), Duration::from_secs(2)).await;
    let response = get(server.port).await.expect("request");
    assert_eq!(response.status(), http::StatusCode::OK);
    server.shutdown().await;
}

#[tokio::test]
async fn a_slow_provider_is_cut_by_the_handshake_timeout() {
    struct Slow;
    impl TlsConfigProvider for Slow {
        fn get_tls_config<'a>(
            &'a self,
            _meta: &'a ConnectionMeta,
            _hello: ClientHello<'a>,
        ) -> BoxFuture<'a, Option<Arc<ServerConfig>>> {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                None
            })
        }
    }

    let server = run(Some(Arc::new(Slow)), Duration::from_millis(100)).await;
    let result = tokio::time::timeout(Duration::from_secs(2), get(server.port)).await;
    let failed = match &result {
        Err(_) => true,
        Ok(inner) => inner.is_err(),
    };
    assert!(failed, "{result:?}");
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_acme_handshake_completes_and_closes() {
    struct Acme;
    impl TlsConfigProvider for Acme {
        fn get_tls_config<'a>(
            &'a self,
            _meta: &'a ConnectionMeta,
            hello: ClientHello<'a>,
        ) -> BoxFuture<'a, Option<Arc<ServerConfig>>> {
            let acme = hello
                .alpn()
                .is_some_and(|mut protocols| protocols.any(|protocol| protocol == b"acme-tls/1"));
            Box::pin(async move { acme.then(|| Arc::new(server_config(&[b"acme-tls/1"]))) })
        }
    }

    let server = run(Some(Arc::new(Acme)), Duration::from_secs(2)).await;

    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_certificate()).expect("root");
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(crypto_rustls::default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"acme-tls/1".to_vec()];

    let mut stream = rustls::StreamOwned::new(
        rustls::ClientConnection::new(
            Arc::new(config),
            rustls::pki_types::ServerName::try_from("example.com").expect("name"),
        )
        .expect("connection"),
        std::net::TcpStream::connect(("127.0.0.1", server.port)).expect("connect"),
    );
    while stream.conn.is_handshaking() {
        stream.conn.complete_io(&mut stream.sock).expect("handshake");
    }
    assert_eq!(stream.conn.alpn_protocol(), Some(&b"acme-tls/1"[..]));

    // `acme-tls/1` matches no HTTP protocol, so the server closes the
    // connection after the handshake, as RFC 8737 requires.
    let mut buffer = [0u8; 1];
    let read = std::io::Read::read(&mut stream, &mut buffer);
    assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");

    server.shutdown().await;
}
