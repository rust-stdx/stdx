//! Stateful protocol tests for limits that only appear across datagrams.

mod support;

use bytes::Bytes;
use quic::protocol::{
    ConnectionError, TransportErrorCode, config::EndpointConfig, endpoint::Endpoint, frame, time::Instant,
    varint::VarInt,
};
use support::{cid, client_connection, drain, initial_datagram, next_datagram, server_config, server_connection};

fn addr(port: u16) -> std::net::SocketAddr {
    format!("127.0.0.1:{port}").parse().unwrap()
}

#[test]
fn proto_endpoint_enforces_max_incoming() {
    let server_addr = addr(4433);
    let first_addr = addr(10001);
    let second_addr = addr(10002);

    let config = EndpointConfig {
        max_incoming: 1,
        ..EndpointConfig::default()
    };
    let mut endpoint = Endpoint::server(config, server_config(), Box::new(quic::SystemRandom::new()));

    let mut first_client = client_connection(server_addr);
    let first_initial = next_datagram(&mut first_client, Instant::ZERO).expect("first Initial");
    endpoint
        .handle_datagram(Instant::ZERO, first_addr, first_initial.clone())
        .unwrap();
    let first = endpoint.accept().expect("first connection");
    assert_eq!(endpoint.connection_count(), 1);

    let mut second_client = client_connection(server_addr);
    let second_initial = next_datagram(&mut second_client, Instant::ZERO).expect("second Initial");
    endpoint
        .handle_datagram(Instant::ZERO, second_addr, second_initial.clone())
        .unwrap();
    assert!(
        endpoint.accept().is_none(),
        "a second pre-handshake connection exceeded max_incoming"
    );

    // Existing connections are not blocked by the admission limit.
    endpoint
        .handle_datagram(Instant::ZERO, first_addr, first_initial)
        .unwrap();

    // Removing the unconfirmed connection releases its slot.
    endpoint.remove_connection(first);
    endpoint
        .handle_datagram(Instant::ZERO, second_addr, second_initial)
        .unwrap();
    assert!(endpoint.accept().is_some(), "the freed slot was not reused");
}

#[test]
fn frame_in_the_wrong_packet_number_space_closes_the_connection() {
    let remote = addr(4433);
    let local = cid(1);
    let peer = cid(2);
    let mut connection = server_connection(remote, local.clone(), peer.clone());

    // STREAM is only permitted in the application data space.
    let mut payload = Vec::new();
    frame::encode_stream(&mut payload, 0, 0, b"not allowed here", false);
    let datagram = initial_datagram(&local, &peer, &payload);
    connection.on_datagram(Instant::ZERO, remote, datagram);

    let reason = connection.close_reason().expect("connection was not closed");
    assert!(
        matches!(
            reason,
            ConnectionError::ConnectionClosed {
                code,
                ..
            } if code == TransportErrorCode::PROTOCOL_VIOLATION.into_inner()
        ),
        "unexpected close reason: {reason:?}"
    );
}

#[test]
fn anti_amplification_caps_connection_responses() {
    let remote = addr(4433);
    let local = cid(3);
    let peer = cid(4);
    let mut connection = server_connection(remote, local.clone(), peer.clone());

    let mut payload = Vec::new();
    VarInt::from_u64_saturating(0x01).encode(&mut payload); // PING
    let first = initial_datagram(&local, &peer, &payload);
    let first_received = first.len();
    connection.on_datagram(Instant::ZERO, remote, first);

    let first_sent: usize = drain(&mut connection, Instant::ZERO).iter().map(Bytes::len).sum();
    assert!(first_sent > 0, "the server sent no response");
    assert!(
        first_sent <= first_received * 3,
        "sent {first_sent} bytes for {first_received} received"
    );

    let second = initial_datagram(&local, &peer, &payload);
    let second_received = second.len();
    connection.on_datagram(Instant::from_micros(1_000), remote, second);
    let second_sent: usize = drain(&mut connection, Instant::from_micros(1_000))
        .iter()
        .map(Bytes::len)
        .sum();
    assert!(
        first_sent + second_sent <= (first_received + second_received) * 3,
        "anti-amplification credit was exceeded"
    );
}
