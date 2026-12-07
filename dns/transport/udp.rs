//! Plain DNS over UDP.

use std::net::SocketAddr;

use tokio::net::UdpSocket;

use crate::Error;

/// DNS over UDP is limited by the EDNS payload advertised in queries (1232).
/// A somewhat larger receive buffer tolerates servers that ignore EDNS without
/// allocating 64 KiB for every lookup.
const MAX_DATAGRAM: usize = 4096;

pub(crate) async fn exchange(server: SocketAddr, query: &[u8]) -> Result<Vec<u8>, Error> {
    let bind = if server.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let socket = UdpSocket::bind(bind).await?;
    socket.connect(server).await?;
    socket.send(query).await?;

    let mut buffer = [0u8; MAX_DATAGRAM];
    let len = socket.recv(&mut buffer).await?;
    Ok(buffer[..len].to_vec())
}
