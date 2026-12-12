#![cfg(not(target_arch = "wasm32"))]

//! Resolver integration tests over local UDP, TCP, and a fake DoH transport.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use dns::{
    A, AAAA, Alpn, BoxFuture, CNAME, CacheConfig, DohEndpoint, DohResponse, DohTransport, Error, IpHint, IpStrategy,
    Message, Name, NameServer, OpCode, RData, Record, RecordType, Resolver, ResolverConfig, ResolverOptions,
    ResponseCode, SVCB, SvcParamKey, SvcParamValue,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    sync::{Barrier, Notify},
    task::JoinHandle,
};

fn response_for(query: &Message, address: Ipv4Addr, ttl: u32) -> Message {
    let answer = query
        .queries
        .first()
        .map(|question| Record::from_rdata(question.name.clone(), ttl, RData::A(A(address))));
    response_with(query, answer.into_iter().collect())
}

fn response_with(query: &Message, answers: Vec<Record>) -> Message {
    let mut response = Message::response(query.metadata.id, OpCode::Query);
    response.metadata.recursion_desired = query.metadata.recursion_desired;
    response.metadata.recursion_available = true;
    for question in &query.queries {
        response.add_query(question.clone());
    }
    for answer in answers {
        response.add_answer(answer);
    }
    response
}

fn nxdomain_response(query: &Message) -> Message {
    let mut response = response_with(query, Vec::new());
    response.metadata.response_code = ResponseCode::NXDomain;
    response
}

fn question_matches(query: &Message, name: &str, record_type: RecordType) -> bool {
    query
        .queries
        .first()
        .is_some_and(|question| question.name.to_utf8() == name && question.query_type == record_type)
}

fn name(value: &str) -> Name {
    let mut name = Name::from_utf8(value).unwrap();
    name.set_fqdn(true);
    name
}

fn options() -> ResolverOptions {
    ResolverOptions {
        timeout: Duration::from_secs(2),
        attempts: 1,
        ip_strategy: IpStrategy::Ipv4Only,
        ..ResolverOptions::default()
    }
}

fn udp_config(port: u16) -> ResolverConfig {
    let mut server = NameServer::udp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    server.port = port;
    ResolverConfig::new(vec![server])
}

async fn serve_udp(socket: UdpSocket, address: Ipv4Addr, truncated: bool, count: Arc<AtomicUsize>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = [0u8; 65_535];
        loop {
            let Ok((len, peer)) = socket.recv_from(&mut buffer).await else {
                break;
            };
            let Ok(query) = Message::from_vec(&buffer[..len]) else {
                continue;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let mut response = if truncated {
                let mut response = Message::response(query.metadata.id, OpCode::Query);
                for question in &query.queries {
                    response.add_query(question.clone());
                }
                response.metadata.truncation = true;
                response
            } else {
                response_for(&query, address, 60)
            };
            response.metadata.recursion_available = true;
            let Ok(bytes) = response.to_vec() else {
                continue;
            };
            let _ = socket.send_to(&bytes, peer).await;
        }
    })
}

async fn serve_tcp(listener: TcpListener, address: Ipv4Addr, count: Arc<AtomicUsize>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let count = count.clone();
            tokio::spawn(async move {
                let Ok(len) = stream.read_u16().await else {
                    return;
                };
                let mut query = vec![0u8; len as usize];
                if stream.read_exact(&mut query).await.is_err() {
                    return;
                }
                let Ok(query) = Message::from_vec(&query) else {
                    return;
                };
                count.fetch_add(1, Ordering::SeqCst);
                let response = response_for(&query, address, 60);
                let Ok(bytes) = response.to_vec() else {
                    return;
                };
                let Ok(len) = u16::try_from(bytes.len()) else {
                    return;
                };
                let _ = stream.write_all(&len.to_be_bytes()).await;
                let _ = stream.write_all(&bytes).await;
                let _ = stream.flush().await;
            });
        }
    })
}

#[tokio::test]
async fn resolves_over_udp_and_caches() {
    let address = Ipv4Addr::new(192, 0, 2, 10);
    let count = Arc::new(AtomicUsize::new(0));
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let server = serve_udp(socket, address, false, count.clone()).await;

    let resolver = Resolver::with_options(udp_config(port), options());
    let first = resolver.lookup_ip("example.test").await.unwrap();
    let second = resolver.lookup_ip("example.test").await.unwrap();

    assert_eq!(first, vec![IpAddr::V4(address)]);
    assert_eq!(second, first);
    assert_eq!(count.load(Ordering::SeqCst), 1);

    server.abort();
}

#[tokio::test]
async fn retries_over_tcp_when_udp_is_truncated() {
    let address = Ipv4Addr::new(192, 0, 2, 20);
    let udp_count = Arc::new(AtomicUsize::new(0));
    let tcp_count = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();

    let tcp_server = serve_tcp(listener, address, tcp_count.clone()).await;
    let udp_server = serve_udp(udp, address, true, udp_count.clone()).await;

    let resolver = Resolver::with_options(udp_config(port), options());
    let addresses = resolver.lookup_ip("example.test").await.unwrap();

    assert_eq!(addresses, vec![IpAddr::V4(address)]);
    assert_eq!(udp_count.load(Ordering::SeqCst), 1);
    assert_eq!(tcp_count.load(Ordering::SeqCst), 1);

    udp_server.abort();
    tcp_server.abort();
}

#[tokio::test]
async fn full_udp_datagrams_fall_back_to_tcp() {
    let address = Ipv4Addr::new(192, 0, 2, 21);
    let udp_count = Arc::new(AtomicUsize::new(0));
    let tcp_count = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();

    let tcp_server = serve_tcp(listener, address, tcp_count.clone()).await;
    let udp_counter = udp_count.clone();
    let udp_server = tokio::spawn(async move {
        let mut buffer = [0u8; 4096];
        if let Ok((_, peer)) = udp.recv_from(&mut buffer).await {
            udp_counter.fetch_add(1, Ordering::SeqCst);
            let _ = udp.send_to(&[0u8; 4096], peer).await;
        }
    });

    let resolver = Resolver::with_options(udp_config(port), options());
    let addresses = resolver.lookup_ip("example.test").await.unwrap();

    assert_eq!(addresses, vec![IpAddr::V4(address)]);
    assert_eq!(udp_count.load(Ordering::SeqCst), 1);
    assert_eq!(tcp_count.load(Ordering::SeqCst), 1);

    udp_server.abort();
    tcp_server.abort();
}

#[tokio::test]
async fn zero_length_tcp_responses_are_rejected_without_pooling() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_server = accepts.clone();
    let server = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        accepts_server.fetch_add(1, Ordering::SeqCst);
        let mut query = [0u8; 2];
        let _ = stream.read_exact(&mut query).await;
        let _ = stream.write_all(&[0, 0]).await;
        let _ = stream.flush().await;
    });

    let mut name_server = NameServer::tcp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    name_server.port = port;
    let resolver = Resolver::with_options(ResolverConfig::new(vec![name_server]), options());
    let error = resolver.lookup_ip("example.test").await.unwrap_err();
    assert!(matches!(error, Error::Decode(_) | Error::QuestionMismatch));

    server.await.unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 1);
}

struct FakeDoh {
    count: Arc<AtomicUsize>,
    address: Ipv4Addr,
}

impl DohTransport for FakeDoh {
    fn exchange<'a>(
        &'a self,
        _endpoint: &'a DohEndpoint<'a>,
        query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>> {
        let count = self.count.clone();
        let address = self.address;
        Box::pin(async move {
            let query = Message::from_vec(query)?;
            count.fetch_add(1, Ordering::SeqCst);
            let body = Bytes::from(response_for(&query, address, 60).to_vec()?);
            Ok(DohResponse {
                body,
                age: None,
            })
        })
    }
}

type Responder = Arc<dyn Fn(&Message) -> (Message, Option<Duration>) + Send + Sync>;

struct ScriptedDoh {
    count: Arc<AtomicUsize>,
    responder: Responder,
}

impl DohTransport for ScriptedDoh {
    fn exchange<'a>(
        &'a self,
        _endpoint: &'a DohEndpoint<'a>,
        query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>> {
        let count = self.count.clone();
        let responder = self.responder.clone();
        Box::pin(async move {
            let query = Message::from_vec(query)?;
            count.fetch_add(1, Ordering::SeqCst);
            let (response, age) = responder(&query);
            Ok(DohResponse {
                body: Bytes::from(response.to_vec()?),
                age,
            })
        })
    }
}

fn doh_resolver(responder: Responder, options: ResolverOptions) -> (Arc<AtomicUsize>, Resolver) {
    let count = Arc::new(AtomicUsize::new(0));
    let server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
    let resolver =
        Resolver::with_options(ResolverConfig::new(vec![server]), options).with_doh_transport(Arc::new(ScriptedDoh {
            count: count.clone(),
            responder,
        }));
    (count, resolver)
}

struct ConcurrencyDoh {
    current: Arc<AtomicUsize>,
    maximum: Arc<AtomicUsize>,
    address: Ipv4Addr,
}

impl DohTransport for ConcurrencyDoh {
    fn exchange<'a>(
        &'a self,
        _endpoint: &'a DohEndpoint<'a>,
        query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>> {
        let current = self.current.clone();
        let maximum = self.maximum.clone();
        let address = self.address;
        Box::pin(async move {
            let query = Message::from_vec(query)?;
            let now = current.fetch_add(1, Ordering::SeqCst) + 1;
            maximum.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            current.fetch_sub(1, Ordering::SeqCst);
            Ok(DohResponse {
                body: Bytes::from(response_for(&query, address, 60).to_vec()?),
                age: None,
            })
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transport_concurrency_is_bounded() {
    let address = Ipv4Addr::new(192, 0, 2, 92);
    let current = Arc::new(AtomicUsize::new(0));
    let maximum = Arc::new(AtomicUsize::new(0));
    let server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
    let mut options = options();
    options.cache.enabled = false;
    options.max_inflight = 2;
    let resolver = Arc::new(
        Resolver::with_options(ResolverConfig::new(vec![server]), options).with_doh_transport(Arc::new(
            ConcurrencyDoh {
                current,
                maximum: maximum.clone(),
                address,
            },
        )),
    );

    let mut tasks = Vec::new();
    for i in 0..10 {
        let resolver = resolver.clone();
        tasks.push(tokio::spawn(async move { resolver.lookup_ip(&format!("host{i}.test")).await }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().unwrap(), vec![IpAddr::V4(address)]);
    }
    assert!(
        maximum.load(Ordering::SeqCst) <= 2,
        "observed {} concurrent exchanges",
        maximum.load(Ordering::SeqCst)
    );
    assert!(maximum.load(Ordering::SeqCst) > 1, "the test did not exercise concurrency");
}

struct OversizedDoh;

impl DohTransport for OversizedDoh {
    fn exchange<'a>(
        &'a self,
        _endpoint: &'a DohEndpoint<'a>,
        _query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>> {
        Box::pin(async move {
            Ok(DohResponse {
                body: Bytes::from(vec![0u8; 65_536]),
                age: None,
            })
        })
    }
}

#[tokio::test]
async fn oversized_doh_bodies_are_rejected() {
    let server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
    let resolver =
        Resolver::with_options(ResolverConfig::new(vec![server]), options()).with_doh_transport(Arc::new(OversizedDoh));
    assert!(matches!(
        resolver.lookup_ip("example.test").await,
        Err(Error::MessageTooLarge {
            limit: 65_535
        })
    ));
}

struct SlowDoh {
    count: Arc<AtomicUsize>,
    address: Ipv4Addr,
}

impl DohTransport for SlowDoh {
    fn exchange<'a>(
        &'a self,
        _endpoint: &'a DohEndpoint<'a>,
        query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>> {
        let count = self.count.clone();
        let address = self.address;
        Box::pin(async move {
            let query = Message::from_vec(query)?;
            count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(25)).await;
            Ok(DohResponse {
                body: Bytes::from(response_for(&query, address, 60).to_vec()?),
                age: None,
            })
        })
    }
}

#[tokio::test]
async fn concurrent_lookups_are_deduplicated() {
    let address = Ipv4Addr::new(192, 0, 2, 90);
    let count = Arc::new(AtomicUsize::new(0));
    let server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
    let mut options = options();
    options.cache.enabled = false;
    let resolver =
        Resolver::with_options(ResolverConfig::new(vec![server]), options).with_doh_transport(Arc::new(SlowDoh {
            count: count.clone(),
            address,
        }));

    let (first, second) = tokio::join!(resolver.lookup_ip("example.test"), resolver.lookup_ip("example.test"));
    assert_eq!(first.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(second.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

/// A DoH transport whose first exchange announces itself and then stalls.
struct GateDoh {
    count: Arc<AtomicUsize>,
    started: Arc<Notify>,
    address: Ipv4Addr,
    delay: Duration,
}

impl DohTransport for GateDoh {
    fn exchange<'a>(
        &'a self,
        _endpoint: &'a DohEndpoint<'a>,
        query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>> {
        let count = self.count.clone();
        let started = self.started.clone();
        let address = self.address;
        let delay = self.delay;
        Box::pin(async move {
            let query = Message::from_vec(query)?;
            let call = count.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                started.notify_one();
                tokio::time::sleep(delay).await;
            }
            let body = Bytes::from(response_for(&query, address, 60).to_vec()?);
            Ok(DohResponse {
                body,
                age: None,
            })
        })
    }
}

/// A DoH transport that panics on its first exchange and succeeds afterwards.
struct PanicOnceDoh {
    count: Arc<AtomicUsize>,
    started: Arc<Notify>,
    address: Ipv4Addr,
}

impl DohTransport for PanicOnceDoh {
    fn exchange<'a>(
        &'a self,
        _endpoint: &'a DohEndpoint<'a>,
        query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>> {
        let count = self.count.clone();
        let started = self.started.clone();
        let address = self.address;
        Box::pin(async move {
            let query = Message::from_vec(query)?;
            let call = count.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                started.notify_one();
                tokio::time::sleep(Duration::from_millis(100)).await;
                panic!("simulated malformed-response panic");
            }
            let body = Bytes::from(response_for(&query, address, 60).to_vec()?);
            Ok(DohResponse {
                body,
                age: None,
            })
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_lookups_are_deduplicated_multithread() {
    const CALLERS: usize = 64;

    let address = Ipv4Addr::new(192, 0, 2, 91);
    for _ in 0..20 {
        let count = Arc::new(AtomicUsize::new(0));
        let server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
        let mut options = options();
        options.cache.enabled = false;
        let resolver = Arc::new(
            Resolver::with_options(ResolverConfig::new(vec![server]), options).with_doh_transport(Arc::new(SlowDoh {
                count: count.clone(),
                address,
            })),
        );

        let barrier = Arc::new(Barrier::new(CALLERS));
        let mut handles = Vec::with_capacity(CALLERS);
        for _ in 0..CALLERS {
            let resolver = resolver.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                resolver.lookup_ip("example.test").await
            }));
        }

        for handle in handles {
            assert_eq!(handle.await.unwrap().unwrap(), vec![IpAddr::V4(address)]);
        }
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "concurrent identical lookups must share one upstream exchange"
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_leader_does_not_break_waiters() {
    let address = Ipv4Addr::new(192, 0, 2, 92);
    let count = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
    let mut options = options();
    options.cache.enabled = false;
    let resolver = Arc::new(
        Resolver::with_options(ResolverConfig::new(vec![server]), options).with_doh_transport(Arc::new(GateDoh {
            count: count.clone(),
            started: started.clone(),
            address,
            delay: Duration::from_secs(2),
        })),
    );

    let leader = {
        let resolver = resolver.clone();
        tokio::spawn(async move { resolver.lookup_ip("cancel.test").await })
    };
    started.notified().await;

    let waiter = {
        let resolver = resolver.clone();
        tokio::spawn(async move { resolver.lookup_ip("cancel.test").await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    leader.abort();
    assert!(leader.await.unwrap_err().is_cancelled());

    let waiter = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("a waiter must not hang behind a cancelled leader")
        .unwrap();
    assert_eq!(waiter.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(count.load(Ordering::SeqCst), 2);

    // The resolver must remain usable for the same key.
    assert_eq!(resolver.lookup_ip("cancel.test").await.unwrap(), vec![IpAddr::V4(address)]);
}

#[cfg(panic = "unwind")]
#[cfg(not(target_arch = "wasm32"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn panicking_leader_does_not_break_waiters() {
    let address = Ipv4Addr::new(192, 0, 2, 93);
    let count = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
    let mut options = options();
    options.cache.enabled = false;
    let resolver = Arc::new(
        Resolver::with_options(ResolverConfig::new(vec![server]), options).with_doh_transport(Arc::new(PanicOnceDoh {
            count: count.clone(),
            started: started.clone(),
            address,
        })),
    );

    let leader = {
        let resolver = resolver.clone();
        tokio::spawn(async move { resolver.lookup_ip("panic.test").await })
    };
    started.notified().await;

    let waiter = {
        let resolver = resolver.clone();
        tokio::spawn(async move { resolver.lookup_ip("panic.test").await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert!(leader.await.unwrap_err().is_panic());

    let waiter = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("a waiter must not hang behind a panicking leader")
        .unwrap();
    assert_eq!(waiter.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(count.load(Ordering::SeqCst), 2);

    // The resolver must remain usable for the same key.
    assert_eq!(resolver.lookup_ip("panic.test").await.unwrap(), vec![IpAddr::V4(address)]);
}

#[tokio::test]
async fn different_queries_are_not_coalesced() {
    let address = Ipv4Addr::new(192, 0, 2, 94);
    let responder: Responder = Arc::new(move |query| (response_for(query, address, 60), None));
    let mut options = options();
    options.cache.enabled = false;
    let (count, resolver) = doh_resolver(responder, options);

    let (first, second) = tokio::join!(resolver.lookup_ip("one.test"), resolver.lookup_ip("two.test"));
    assert_eq!(first.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(second.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn resolves_over_doh_transport() {
    let address = Ipv4Addr::new(192, 0, 2, 30);
    let count = Arc::new(AtomicUsize::new(0));
    let mut server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
    server.port = 443;
    let resolver =
        Resolver::with_options(ResolverConfig::new(vec![server]), options()).with_doh_transport(Arc::new(FakeDoh {
            count: count.clone(),
            address,
        }));

    let addresses = resolver.lookup_ip("example.test").await.unwrap();
    assert_eq!(addresses, vec![IpAddr::V4(address)]);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn missing_doh_transport_is_an_error() {
    let server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test");
    let resolver = Resolver::with_options(ResolverConfig::new(vec![server]), options());
    let error = resolver.lookup_ip("example.test").await.unwrap_err();
    assert!(matches!(error, Error::Doh(_)));
}

#[tokio::test]
async fn follows_cname_chains() {
    let responder: Responder = Arc::new(|query| {
        if question_matches(query, "example.test.", RecordType::A) {
            let answer = Record::from_rdata(name("example.test."), 60, RData::CNAME(CNAME(name("alias.test."))));
            (response_with(query, vec![answer]), None)
        } else if question_matches(query, "alias.test.", RecordType::A) {
            (response_for(query, Ipv4Addr::new(192, 0, 2, 50), 60), None)
        } else {
            (nxdomain_response(query), None)
        }
    });
    let (count, resolver) = doh_resolver(responder, options());
    let addresses = resolver.lookup_ip("example.test").await.unwrap();

    assert_eq!(addresses, vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 50))]);
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn lookup_https_follows_alias_mode() {
    let responder: Responder = Arc::new(|query| {
        if question_matches(query, "example.test.", RecordType::HTTPS) {
            let answer = Record::from_rdata(
                name("example.test."),
                60,
                RData::HTTPS(SVCB::new(0, name("svc.example.test."), Vec::new())),
            );
            (response_with(query, vec![answer]), None)
        } else if question_matches(query, "svc.example.test.", RecordType::HTTPS) {
            let params = vec![
                (
                    SvcParamKey::Alpn,
                    SvcParamValue::Alpn(Alpn(vec!["h2".to_owned(), "h3".to_owned()])),
                ),
                (SvcParamKey::Port, SvcParamValue::Port(8443)),
                (
                    SvcParamKey::Ipv4Hint,
                    SvcParamValue::Ipv4Hint(IpHint(vec![A(Ipv4Addr::new(192, 0, 2, 44))])),
                ),
            ];
            let answer = Record::from_rdata(
                name("svc.example.test."),
                60,
                RData::HTTPS(SVCB::new(1, name("svc.example.test."), params)),
            );
            (response_with(query, vec![answer]), None)
        } else {
            (nxdomain_response(query), None)
        }
    });
    let (count, resolver) = doh_resolver(responder, options());
    let records = resolver.lookup_https("example.test").await.unwrap();

    assert_eq!(records.len(), 1);
    assert_eq!(records[0].target.as_deref(), Some("svc.example.test"));
    assert_eq!(records[0].port, Some(8443));
    assert!(records[0].alpn.iter().any(|alpn| alpn == "h3"));
    assert_eq!(records[0].ipv4_hint, vec![Ipv4Addr::new(192, 0, 2, 44)]);
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn negative_responses_are_cached() {
    let responder: Responder = Arc::new(|query| (nxdomain_response(query), None));
    let mut options = options();
    options.cache = CacheConfig {
        negative_min_ttl: Duration::from_secs(60),
        ..CacheConfig::default()
    };
    let (count, resolver) = doh_resolver(responder, options);

    assert!(resolver.lookup_ip("missing.test").await.is_err());
    assert!(resolver.lookup_ip("missing.test").await.is_err());
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn expired_positive_cache_is_refreshed() {
    let responder: Responder = Arc::new(|query| (response_for(query, Ipv4Addr::new(192, 0, 2, 60), 60), None));
    let mut options = options();
    options.cache = CacheConfig {
        positive_max_ttl: Duration::from_millis(50),
        ..CacheConfig::default()
    };
    let (count, resolver) = doh_resolver(responder, options);

    assert_eq!(
        resolver.lookup_ip("example.test").await.unwrap(),
        vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 60))]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        resolver.lookup_ip("example.test").await.unwrap(),
        vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 60))]
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn doh_age_reduces_the_cache_ttl() {
    let responder: Responder = Arc::new(|query| {
        (
            response_for(query, Ipv4Addr::new(192, 0, 2, 70), 60),
            Some(Duration::from_secs(60)),
        )
    });
    let (count, resolver) = doh_resolver(responder, options());

    assert_eq!(
        resolver.lookup_ip("example.test").await.unwrap(),
        vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 70))]
    );
    assert_eq!(
        resolver.lookup_ip("example.test").await.unwrap(),
        vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 70))]
    );
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

async fn serve_tcp_reuse(
    listener: TcpListener,
    address: Ipv4Addr,
    accepts: Arc<AtomicUsize>,
    queries: Arc<AtomicUsize>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            accepts.fetch_add(1, Ordering::SeqCst);
            let queries = queries.clone();
            tokio::spawn(async move {
                while let Ok(len) = stream.read_u16().await {
                    let mut query = vec![0u8; len as usize];
                    if stream.read_exact(&mut query).await.is_err() {
                        break;
                    }
                    let Ok(query) = Message::from_vec(&query) else {
                        break;
                    };
                    queries.fetch_add(1, Ordering::SeqCst);
                    let response = response_for(&query, address, 60);
                    let Ok(bytes) = response.to_vec() else {
                        break;
                    };
                    let Ok(len) = u16::try_from(bytes.len()) else {
                        break;
                    };
                    if stream.write_all(&len.to_be_bytes()).await.is_err()
                        || stream.write_all(&bytes).await.is_err()
                        || stream.flush().await.is_err()
                    {
                        break;
                    }
                }
            });
        }
    })
}

#[tokio::test]
async fn tcp_connections_are_reused() {
    let address = Ipv4Addr::new(192, 0, 2, 80);
    let accepts = Arc::new(AtomicUsize::new(0));
    let queries = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = serve_tcp_reuse(listener, address, accepts.clone(), queries.clone()).await;

    let mut name_server = NameServer::tcp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    name_server.port = port;
    let mut options = options();
    options.cache.enabled = false;
    let resolver = Resolver::with_options(ResolverConfig::new(vec![name_server]), options);

    assert_eq!(resolver.lookup_ip("example.test").await.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(resolver.lookup_ip("example.test").await.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(accepts.load(Ordering::SeqCst), 1);
    assert_eq!(queries.load(Ordering::SeqCst), 2);

    server.abort();
}

#[tokio::test]
async fn tcp_name_servers_are_supported() {
    let address = Ipv4Addr::new(192, 0, 2, 40);
    let count = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = serve_tcp(listener, address, count.clone()).await;

    let mut name_server = NameServer::tcp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    name_server.port = port;
    let resolver = Resolver::with_options(ResolverConfig::new(vec![name_server]), options());
    let addresses = resolver.lookup_ip("example.test").await.unwrap();

    assert_eq!(addresses, vec![IpAddr::V4(address)]);
    assert_eq!(count.load(Ordering::SeqCst), 1);

    server.abort();
}

#[tokio::test]
async fn ip_strategy_is_enforced_for_dns_answers() {
    let responder: Responder = Arc::new(|query| {
        let owner = query.queries[0].name.clone();
        (
            response_with(
                query,
                vec![
                    Record::from_rdata(owner.clone(), 60, RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))),
                    Record::from_rdata(owner, 60, RData::AAAA(AAAA(Ipv6Addr::LOCALHOST))),
                ],
            ),
            None,
        )
    });

    for (strategy, expected_len, allow_v4, allow_v6) in [
        (IpStrategy::Ipv4Only, 1, true, false),
        (IpStrategy::Ipv6Only, 1, false, true),
        (IpStrategy::Ipv4AndIpv6, 2, true, true),
    ] {
        let mut opts = options();
        opts.cache.enabled = false;
        opts.ip_strategy = strategy;
        let (_count, resolver) = doh_resolver(responder.clone(), opts);
        let addresses = resolver.lookup_ip("both.test").await.unwrap();
        assert_eq!(addresses.len(), expected_len, "{strategy:?}");
        assert_eq!(addresses.iter().any(IpAddr::is_ipv4), allow_v4, "{strategy:?}");
        assert_eq!(addresses.iter().any(IpAddr::is_ipv6), allow_v6, "{strategy:?}");
    }
}

#[tokio::test]
async fn unrelated_answers_are_not_used() {
    let responder: Responder = Arc::new(|query| {
        if question_matches(query, "victim.test.", RecordType::A) {
            (
                response_with(
                    query,
                    vec![
                        Record::from_rdata(name("victim.test."), 60, RData::CNAME(CNAME(name("alias.test.")))),
                        Record::from_rdata(name("attacker.test."), 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 66)))),
                    ],
                ),
                None,
            )
        } else {
            (nxdomain_response(query), None)
        }
    });
    let (_count, resolver) = doh_resolver(responder, options());
    let error = resolver.lookup_ip("victim.test").await.unwrap_err();
    assert!(matches!(error, Error::NoRecords { .. }), "{error:?}");
}

#[tokio::test]
async fn doh_age_is_applied_to_returned_ttls() {
    let responder: Responder = Arc::new(|query| {
        (
            response_for(query, Ipv4Addr::new(192, 0, 2, 30), 60),
            Some(Duration::from_secs(30)),
        )
    });
    let (count, resolver) = doh_resolver(responder, options());
    let first = resolver.query("age.test", RecordType::A).await.unwrap();
    let second = resolver.query("age.test", RecordType::A).await.unwrap();
    assert!(first.answers[0].ttl <= 30, "first TTL was {}", first.answers[0].ttl);
    assert!(second.answers[0].ttl <= 30, "second TTL was {}", second.answers[0].ttl);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn multiple_questions_are_rejected() {
    let responder: Responder = Arc::new(|query| {
        let mut response = response_for(query, Ipv4Addr::new(192, 0, 2, 31), 60);
        let mut extra = query.queries[0].clone();
        extra.name = name("other.test.");
        response.add_query(extra);
        (response, None)
    });
    let (_count, resolver) = doh_resolver(responder, options());
    let error = resolver.lookup_ip("question.test").await.unwrap_err();
    assert!(matches!(error, Error::QuestionMismatch), "{error:?}");
}

async fn serve_tcp_close_after_response(listener: TcpListener, address: Ipv4Addr) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Ok(len) = stream.read_u16().await else {
                    return;
                };
                let mut query = vec![0u8; len as usize];
                if stream.read_exact(&mut query).await.is_err() {
                    return;
                }
                let Ok(query) = Message::from_vec(&query) else {
                    return;
                };
                let response = response_for(&query, address, 60);
                let Ok(bytes) = response.to_vec() else {
                    return;
                };
                let Ok(len) = u16::try_from(bytes.len()) else {
                    return;
                };
                let _ = stream.write_all(&len.to_be_bytes()).await;
                let _ = stream.write_all(&bytes).await;
                let _ = stream.flush().await;
                // Close immediately after the response. A pool that trusts
                // closed idle connections will fail the next lookup.
            });
        }
    })
}

#[tokio::test]
async fn tcp_pool_recovers_from_two_stale_connections() {
    let address = Ipv4Addr::new(192, 0, 2, 32);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = serve_tcp_close_after_response(listener, address).await;

    let mut name_server = NameServer::tcp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    name_server.port = port;
    let mut opts = options();
    opts.cache.enabled = false;
    let resolver = Resolver::with_options(ResolverConfig::new(vec![name_server]), opts);

    let (first, second) = tokio::join!(resolver.lookup_ip("one.test"), resolver.lookup_ip("two.test"));
    assert_eq!(first.unwrap(), vec![IpAddr::V4(address)]);
    assert_eq!(second.unwrap(), vec![IpAddr::V4(address)]);
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(resolver.lookup_ip("three.test").await.unwrap(), vec![IpAddr::V4(address)]);
    server.abort();
}

#[tokio::test]
async fn tcp_truncated_flag_is_rejected() {
    let address = Ipv4Addr::new(192, 0, 2, 33);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Ok(len) = stream.read_u16().await else {
                    return;
                };
                let mut query = vec![0u8; len as usize];
                if stream.read_exact(&mut query).await.is_err() {
                    return;
                }
                let Ok(query) = Message::from_vec(&query) else {
                    return;
                };
                let mut response = response_for(&query, address, 60);
                response.metadata.truncation = true;
                let Ok(bytes) = response.to_vec() else {
                    return;
                };
                let Ok(len) = u16::try_from(bytes.len()) else {
                    return;
                };
                let _ = stream.write_all(&len.to_be_bytes()).await;
                let _ = stream.write_all(&bytes).await;
                let _ = stream.flush().await;
            });
        }
    });

    let mut name_server = NameServer::tcp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    name_server.port = port;
    let resolver = Resolver::with_options(ResolverConfig::new(vec![name_server]), options());
    let error = resolver.query("truncated.test", RecordType::A).await.unwrap_err();
    assert!(matches!(error, Error::Truncated), "{error:?}");
    server.abort();
}

#[tokio::test]
async fn https_alias_self_loop_and_long_chain_are_errors() {
    let responder: Responder = Arc::new(|query| {
        if query.queries[0].query_type != RecordType::HTTPS {
            return (nxdomain_response(query), None);
        }
        let current = query.queries[0].name.to_utf8();
        let next = if current.starts_with("self.") {
            "self.test."
        } else if current.starts_with("h0.") {
            "h1.test."
        } else if current.starts_with("h1.") {
            "h2.test."
        } else if current.starts_with("h2.") {
            "h3.test."
        } else if current.starts_with("h3.") {
            "h4.test."
        } else if current.starts_with("h4.") {
            "h5.test."
        } else {
            "h6.test."
        };
        let answer = Record::from_rdata(
            query.queries[0].name.clone(),
            60,
            RData::HTTPS(SVCB::new(0, name(next), Vec::new())),
        );
        (response_with(query, vec![answer]), None)
    });
    let (_count, resolver) = doh_resolver(responder, options());
    assert!(matches!(
        resolver.lookup_https("self.test").await.unwrap_err(),
        Error::AliasLoop
    ));
    assert!(matches!(resolver.lookup_https("h0.test").await.unwrap_err(), Error::AliasLoop));
}

#[tokio::test]
async fn lookup_ip_caps_addresses() {
    let responder: Responder = Arc::new(|query| {
        let owner = query.queries[0].name.clone();
        let answers = (0..2000u32)
            .map(|i| {
                Record::from_rdata(
                    owner.clone(),
                    60,
                    RData::A(A(Ipv4Addr::from(u32::from_be_bytes([10, 0, (i >> 8) as u8, i as u8])))),
                )
            })
            .collect();
        (response_with(query, answers), None)
    });
    let mut opts = options();
    opts.cache.enabled = false;
    let (_count, resolver) = doh_resolver(responder, opts);
    let addresses = resolver.lookup_ip("many.test").await.unwrap();
    assert!(addresses.len() <= 32);
    assert_eq!(
        addresses.len(),
        addresses
            .iter()
            .copied()
            .collect::<std::collections::HashSet<_>>()
            .len()
    );
}

#[tokio::test]
async fn search_domains_do_not_amplify_lookups() {
    let responder: Responder = Arc::new(|query| (nxdomain_response(query), None));
    let mut opts = options();
    opts.cache.enabled = false;
    let mut config = ResolverConfig::new(vec![NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "dns.example.test")]);
    config.search = (0..20).map(|i| format!("s{i}.test")).collect();
    let count = Arc::new(AtomicUsize::new(0));
    let resolver = Resolver::with_options(config, opts).with_doh_transport(Arc::new(ScriptedDoh {
        count: count.clone(),
        responder,
    }));
    let _ = resolver.lookup_ip("host").await;
    assert!(
        count.load(Ordering::SeqCst) <= 8,
        "upstream queries: {}",
        count.load(Ordering::SeqCst)
    );
}

#[test]
fn huge_hostname_is_rejected_without_large_allocation() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let resolver = Resolver::new(ResolverConfig::default());
    let host = "a".repeat(1 << 20);
    let (result, counters) = alloc_counter::measure(|| runtime.block_on(async { resolver.lookup_ip(&host).await }));
    assert!(matches!(result, Err(Error::InvalidName { .. })));
    assert!(
        counters.bytes < 64 * 1024,
        "oversized hostname allocated {} bytes",
        counters.bytes
    );
}

#[test]
fn udp_lookup_allocations_are_bounded() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let address = Ipv4Addr::new(192, 0, 2, 34);
    let socket = runtime.block_on(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))).unwrap();
    let port = socket.local_addr().unwrap().port();
    let server = runtime.block_on(serve_udp(socket, address, false, Arc::new(AtomicUsize::new(0))));

    let mut name_server = NameServer::udp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    name_server.port = port;
    let mut opts = options();
    opts.cache.enabled = false;
    let resolver = Resolver::with_options(ResolverConfig::new(vec![name_server]), opts);

    let (result, counters) =
        alloc_counter::measure(|| runtime.block_on(async { resolver.lookup_ip("alloc.udp.test").await }));
    assert_eq!(result.unwrap(), vec![IpAddr::V4(address)]);
    assert!(counters.bytes < 24 * 1024, "UDP lookup allocated {} bytes", counters.bytes);
    server.abort();
}

#[test]
fn cache_hit_allocations_are_bounded() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let responder: Responder = Arc::new(|query| (response_for(query, Ipv4Addr::new(192, 0, 2, 35), 300), None));
    let (_count, resolver) = doh_resolver(responder, options());
    runtime.block_on(async { resolver.lookup_ip("alloc.cache.test").await.unwrap() });

    const ITERS: u64 = 100;
    let (_, counters) = alloc_counter::measure(|| {
        runtime.block_on(async {
            for _ in 0..ITERS {
                resolver.lookup_ip("alloc.cache.test").await.unwrap();
            }
        });
    });
    assert!(
        counters.calls / ITERS <= 4,
        "cache hit made {} allocation calls",
        counters.calls / ITERS
    );
    assert!(
        counters.bytes / ITERS < 1024,
        "cache hit allocated {} bytes",
        counters.bytes / ITERS
    );
}

#[tokio::test]
async fn query_arc_reuses_the_cached_message() {
    let responder: Responder = Arc::new(|query| (response_for(query, Ipv4Addr::new(192, 0, 2, 36), 300), None));
    let (_count, resolver) = doh_resolver(responder, options());
    let first = resolver.query_arc("shared.test", RecordType::A).await.unwrap();
    let second = resolver.query_arc("shared.test", RecordType::A).await.unwrap();
    assert!(Arc::ptr_eq(&first, &second));
}

#[tokio::test]
async fn oversized_responses_are_not_cached() {
    let responder: Responder = Arc::new(|query| {
        let owner = query.queries[0].name.clone();
        let answers = (0..2000u32)
            .map(|i| {
                Record::from_rdata(
                    owner.clone(),
                    60,
                    RData::A(A(Ipv4Addr::from(u32::from_be_bytes([10, 0, (i >> 8) as u8, i as u8])))),
                )
            })
            .collect();
        (response_with(query, answers), None)
    });
    let (count, resolver) = doh_resolver(responder, options());
    resolver.lookup_ip("oversized.test").await.unwrap();
    resolver.lookup_ip("oversized.test").await.unwrap();
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "a response estimated above max_entry_bytes must not be cached"
    );
}

#[test]
fn hostile_header_counts_do_not_allocate() {
    let mut bytes = vec![0u8; 12];
    bytes[4..6].copy_from_slice(&1u16.to_be_bytes());
    bytes[6..8].copy_from_slice(&u16::MAX.to_be_bytes());
    bytes[8..10].copy_from_slice(&u16::MAX.to_be_bytes());
    bytes[10..12].copy_from_slice(&u16::MAX.to_be_bytes());
    let (result, counters) = alloc_counter::measure(|| dns::Message::from_vec(&bytes));
    assert!(result.is_err());
    assert!(
        counters.bytes < 64 * 1024,
        "malicious header allocated {} bytes",
        counters.bytes
    );
}

#[test]
fn parsing_and_dropping_does_not_leak() {
    let mut message = Message::response(1, OpCode::Query);
    message.add_query(dns::Query::query(name("example.test."), RecordType::A));
    message.add_answer(Record::from_rdata(
        name("example.test."),
        60,
        RData::A(A(Ipv4Addr::new(192, 0, 2, 1))),
    ));
    let bytes = message.to_vec().unwrap();
    let ((), counters) = alloc_counter::measure(|| {
        let parsed = Message::from_vec(&bytes).unwrap();
        drop(parsed);
    });
    assert_eq!(counters.live_bytes, 0, "parsed message leaked {} bytes", counters.live_bytes);
}

#[tokio::test]
async fn zero_length_udp_datagrams_are_ignored() {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let address = Ipv4Addr::new(192, 0, 2, 55);
    let server = tokio::spawn(async move {
        let mut buffer = [0u8; 4096];
        let (len, peer) = socket.recv_from(&mut buffer).await.unwrap();
        let query = Message::from_vec(&buffer[..len]).unwrap();
        socket.send_to(&[], peer).await.unwrap();
        let response = response_for(&query, address, 60).to_vec().unwrap();
        socket.send_to(&response, peer).await.unwrap();
    });

    let mut name_server = NameServer::udp(IpAddr::V4(Ipv4Addr::LOCALHOST));
    name_server.port = port;
    let mut opts = options();
    opts.cache.enabled = false;
    let resolver = Resolver::with_options(ResolverConfig::new(vec![name_server]), opts);
    let result = tokio::time::timeout(Duration::from_secs(2), resolver.lookup_ip("zero.test"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, vec![IpAddr::V4(address)]);
    server.await.unwrap();
}
