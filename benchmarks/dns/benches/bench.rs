use std::{hint::black_box, net::IpAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use criterion::{Criterion, criterion_group, criterion_main};
use dns::{
    BoxFuture, CacheConfig, DohEndpoint, DohResponse, DohTransport, Error, IpStrategy, NameServer, Resolver,
    ResolverConfig, ResolverOptions,
};
use hickory_proto::{
    op::{Message, OpCode, Query},
    rr::{Name, RData, Record, RecordType, rdata::A},
};

fn name(value: &str) -> Name {
    let mut name = Name::from_utf8(value).unwrap();
    name.set_fqdn(true);
    name
}

fn response_bytes(record_type: RecordType, records: usize) -> Vec<u8> {
    let owner = name("bench.test.");
    let mut message = Message::response(0, OpCode::Query);
    message.metadata.recursion_available = true;
    message.add_query(Query::query(owner.clone(), record_type));
    for i in 0..records {
        message.add_answer(Record::from_rdata(
            owner.clone(),
            300,
            RData::A(A(std::net::Ipv4Addr::from(u32::from_be_bytes([
                10,
                0,
                (i >> 8) as u8,
                i as u8,
            ])))),
        ));
    }
    message.to_vec().unwrap()
}

struct BenchDoh {
    a: Bytes,
    aaaa: Bytes,
}

impl DohTransport for BenchDoh {
    fn exchange<'a>(
        &'a self,
        _endpoint: &'a DohEndpoint<'a>,
        query: &'a [u8],
    ) -> BoxFuture<'a, Result<DohResponse, Error>> {
        let body = match Message::from_vec(query)
            .ok()
            .and_then(|query| query.queries.first().map(|q| q.query_type))
        {
            Some(RecordType::AAAA) => self.aaaa.clone(),
            _ => self.a.clone(),
        };
        Box::pin(async move {
            Ok(DohResponse {
                body,
                age: None,
            })
        })
    }
}

fn options(cache: bool) -> ResolverOptions {
    ResolverOptions {
        timeout: Duration::from_secs(1),
        attempts: 1,
        ip_strategy: IpStrategy::Ipv4Only,
        cache: CacheConfig {
            enabled: cache,
            ..CacheConfig::default()
        },
        ..ResolverOptions::default()
    }
}

fn resolver(cache: bool) -> Resolver {
    let server = NameServer::https(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), "dns.example.test");
    Resolver::with_options(ResolverConfig::new(vec![server]), options(cache)).with_doh_transport(Arc::new(BenchDoh {
        a: Bytes::from(response_bytes(RecordType::A, 1)),
        aaaa: Bytes::from(response_bytes(RecordType::AAAA, 0)),
    }))
}

fn bench_parse(c: &mut Criterion) {
    let small = response_bytes(RecordType::A, 1);
    let large = response_bytes(RecordType::A, 1_000);
    c.bench_function("parse small response", |b| {
        b.iter(|| black_box(Message::from_vec(black_box(&small)).unwrap()))
    });
    c.bench_function("parse 1000-record response", |b| {
        b.iter(|| black_box(Message::from_vec(black_box(&large)).unwrap()))
    });
}

fn bench_lookup(c: &mut Criterion) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let hot = resolver(true);
    runtime.block_on(async {
        hot.lookup_ip("bench.test").await.unwrap();
    });

    c.bench_function("lookup_ip cache hit", |b| {
        b.iter(|| {
            runtime.block_on(async {
                black_box(hot.lookup_ip("bench.test").await.unwrap());
            })
        })
    });

    let cold = resolver(false);
    c.bench_function("lookup_ip cold (fake DoH)", |b| {
        b.iter(|| {
            runtime.block_on(async {
                black_box(cold.lookup_ip("bench.test").await.unwrap());
            })
        })
    });
}

criterion_group!(benches, bench_parse, bench_lookup);
criterion_main!(benches);
