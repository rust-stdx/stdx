//! End-to-end DNS-over-HTTPS test using the `http` transport adapter.

#![cfg(all(feature = "dns", feature = "http2"))]

mod common;

use std::{
    convert::Infallible,
    net::{IpAddr, Ipv4Addr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
#[cfg(feature = "http3")]
use common::http3::{H3RequestStream, h3_server};
use common::request;
use hickory_proto::{
    op::{Message, OpCode},
    rr::{RData, Record, rdata::A},
};
use http::{DohNameServer, DohProtocol, Method, NameServer, NameServerProtocol, ResolverConfig, StatusCode};

async fn h2_doh_server() -> (common::TestServer, Arc<AtomicUsize>) {
    let queries = Arc::new(AtomicUsize::new(0));
    let handler: common::Handler = {
        let queries = queries.clone();
        Arc::new(move |request| {
            let queries = queries.clone();
            Box::pin(async move {
                if request.method() == Method::POST && request.uri().path() == "/dns-query" {
                    queries.fetch_add(1, Ordering::SeqCst);
                    let query = Message::from_vec(request.body().as_bytes().unwrap_or_default()).unwrap();
                    let mut response = Message::response(query.metadata.id, OpCode::Query);
                    for question in &query.queries {
                        response.add_query(question.clone());
                        response.add_answer(Record::from_rdata(
                            question.name.clone(),
                            60,
                            RData::A(A(Ipv4Addr::LOCALHOST)),
                        ));
                    }
                    response.metadata.recursion_available = true;
                    let body = Bytes::from(response.to_vec().unwrap());
                    return Ok::<_, Infallible>(
                        http::Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "application/dns-message")
                            .body(body)
                            .unwrap(),
                    );
                }

                Ok::<_, Infallible>(
                    http::Response::builder()
                        .status(StatusCode::OK)
                        .body(Bytes::from_static(b"ok"))
                        .unwrap(),
                )
            })
        })
    };

    let server = common::https_server(handler, &[b"h2"]).await;
    (server, queries)
}

#[tokio::test]
async fn resolves_names_through_doh() {
    let (server, queries) = h2_doh_server().await;
    let port = server.addr.port();

    let mut name_server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "example.com");
    name_server.port = port;

    let mut builder = common::client_with_ca();
    #[cfg(feature = "http3")]
    {
        builder = builder.http3(http::Http3::Disabled);
    }
    let client = builder
        .dns_config(ResolverConfig::new(vec![name_server]))
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{port}/")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "ok");
    assert!(queries.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn falls_back_from_doh_http3_to_http2() {
    let (server, queries) = h2_doh_server().await;
    let port = server.addr.port();

    let mut name_server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "example.com");
    name_server.port = port;
    name_server.protocol = NameServerProtocol::Https(DohNameServer {
        server_name: "example.com".to_owned(),
        path: "/dns-query".to_owned(),
        protocol: DohProtocol::Http3WithHttp2Fallback,
    });

    let mut builder = common::client_with_ca().dns_timeout(Duration::from_secs(1));
    #[cfg(feature = "http3")]
    {
        builder = builder.http3(http::Http3::Disabled);
    }
    let client = builder.doh(name_server).build().unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{port}/")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "ok");
    assert!(queries.load(Ordering::SeqCst) >= 1);
}

#[cfg(feature = "http3")]
#[tokio::test]
async fn resolves_names_through_doh_over_http3() {
    let queries = Arc::new(AtomicUsize::new(0));
    let handler: common::http3::H3Handler = {
        let queries = queries.clone();
        Arc::new(move |request, mut stream: H3RequestStream| {
            let queries = queries.clone();
            Box::pin(async move {
                if request.method() == Method::POST && request.uri().path() == "/dns-query" {
                    queries.fetch_add(1, Ordering::SeqCst);
                    let mut body = Vec::new();
                    while let Ok(Some(chunk)) = stream.recv_data().await {
                        body.extend_from_slice(&chunk);
                    }
                    let query = Message::from_vec(&body).unwrap();
                    let mut response = Message::response(query.metadata.id, OpCode::Query);
                    for question in &query.queries {
                        response.add_query(question.clone());
                        response.add_answer(Record::from_rdata(
                            question.name.clone(),
                            60,
                            RData::A(A(Ipv4Addr::LOCALHOST)),
                        ));
                    }
                    response.metadata.recursion_available = true;
                    let _ = stream
                        .send_response(
                            http::Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/dns-message")
                                .body(())
                                .unwrap(),
                        )
                        .await;
                    let _ = stream.send_data(Bytes::from(response.to_vec().unwrap())).await;
                    let _ = stream.finish().await;
                    return;
                }

                let _ = stream
                    .send_response(http::Response::builder().status(StatusCode::OK).body(()).unwrap())
                    .await;
                let _ = stream.send_data(Bytes::from_static(b"ok")).await;
                let _ = stream.finish().await;
            })
        })
    };

    let server = h3_server(handler).await;
    let port = server.addr.port();

    let mut name_server = NameServer::https(IpAddr::V4(Ipv4Addr::LOCALHOST), "example.com");
    name_server.port = port;
    name_server.protocol = http::NameServerProtocol::Https(http::DohNameServer {
        server_name: "example.com".to_owned(),
        path: "/dns-query".to_owned(),
        protocol: http::DohProtocol::Http3,
    });

    let client = common::client_with_ca()
        .http3(http::Http3::Required)
        .doh(name_server)
        .build()
        .unwrap();

    let response = client
        .send(request(Method::GET, format!("https://example.com:{port}/")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "ok");
    assert!(queries.load(Ordering::SeqCst) >= 1);
}
