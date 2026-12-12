//! Plain DNS over UDP.

use std::net::SocketAddr;

use tokio::net::UdpSocket;

use crate::Error;

/// DNS over UDP is limited by the EDNS payload advertised in queries (1232).
/// A somewhat larger receive buffer tolerates servers that ignore EDNS without
/// allocating 64 KiB for every lookup. A datagram that fills the buffer is
/// treated as truncated so the caller can retry over TCP.
const MAX_DATAGRAM: usize = 4096;

pub(crate) async fn exchange(server: SocketAddr, query: &[u8]) -> Result<Vec<u8>, Error> {
    let bind = if server.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let socket = UdpSocket::bind(bind).await?;
    socket.connect(server).await?;
    socket.send(query).await?;

    let mut buffer = [0u8; MAX_DATAGRAM];
    loop {
        let len = socket.recv(&mut buffer).await?;
        if len == 0 {
            // A zero-length datagram is not a shutdown. Ignore it and keep
            // waiting for a real response until the caller's timeout fires.
            continue;
        }
        if len == buffer.len() {
            // The datagram may have been truncated by the receive buffer.
            // Retrying over TCP is safe even when it happened to fit exactly.
            return Err(Error::Truncated);
        }
        return Ok(buffer[..len].to_vec());
    }
}
