//! Plain DNS over TCP, with a small idle-connection pool.

use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use small_collections::SmallVec;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

use crate::Error;

const MAX_MESSAGE: usize = 65_535;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IDLE_PER_SERVER: usize = 4;
/// Largest response buffer retained with an idle connection.
///
/// Larger responses are still pooled as connections, but their buffers are
/// dropped so an attacker cannot make idle connections retain hundreds of
/// kilobytes each.
const MAX_IDLE_BUFFER: usize = 8 * 1024;

struct Idle {
    stream: TcpStream,
    since: Instant,
    buffer: Vec<u8>,
}

/// A small pool of idle DNS-over-TCP connections.
pub(crate) struct TcpPool {
    idle: Mutex<HashMap<SocketAddr, Vec<Idle>>>,
}

impl TcpPool {
    pub(crate) fn new() -> Self {
        TcpPool {
            idle: Mutex::new(HashMap::new()),
        }
    }

    fn take(&self, server: SocketAddr) -> Option<(TcpStream, Vec<u8>)> {
        let now = Instant::now();
        let mut stale = Vec::new();
        let taken = {
            let mut idle = self.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut taken = None;
            if let Some(entries) = idle.get_mut(&server) {
                while let Some(entry) = entries.pop() {
                    if now.saturating_duration_since(entry.since) <= IDLE_TIMEOUT {
                        taken = Some((entry.stream, entry.buffer));
                        break;
                    }
                    stale.push(entry);
                }
                if entries.is_empty() {
                    idle.remove(&server);
                }
            }
            taken
        };
        // Dropping streams can deregister them with the reactor; do it outside
        // the pool lock.
        drop(stale);
        taken
    }

    pub(crate) fn put(&self, server: SocketAddr, stream: TcpStream, mut buffer: Vec<u8>) {
        if buffer.capacity() > MAX_IDLE_BUFFER {
            buffer = Vec::new();
        }
        let mut idle = self.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entries = idle.entry(server).or_default();
        if entries.len() < MAX_IDLE_PER_SERVER {
            entries.push(Idle {
                stream,
                since: Instant::now(),
                buffer,
            });
        }
    }

    /// Closes every idle connection. Used when the name-server configuration
    /// changes so connections to removed servers do not accumulate.
    #[cfg_attr(not(feature = "system-config"), allow(dead_code))]
    pub(crate) fn clear(&self) {
        let idle = {
            let mut idle = self.idle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *idle)
        };
        drop(idle);
    }
}

/// Performs one DNS-over-TCP exchange.
///
/// Returns the response bytes and, when the connection is still aligned and
/// usable for another query, the stream. Validation happens in the caller; the
/// stream must only be returned to the pool after validation succeeds.
pub(crate) async fn exchange(
    pool: &TcpPool,
    server: SocketAddr,
    query: &[u8],
) -> Result<(Vec<u8>, Option<TcpStream>), Error> {
    let len = u16::try_from(query.len()).map_err(|_| Error::MessageTooLarge {
        limit: MAX_MESSAGE,
    })?;
    let mut last_error = None;

    // A pooled connection may have been closed by the server while idle. The
    // first attempt may use the pool; the retry always opens a fresh connection
    // so two stale pooled streams cannot fail one lookup.
    for attempt in 0..2 {
        let (mut stream, mut buffer) = match if attempt == 0 { pool.take(server) } else { None } {
            Some(pair) => pair,
            None => (connect(server).await?, Vec::new()),
        };
        match round_trip(&mut stream, &mut buffer, len, query).await {
            Ok(reusable) => {
                return Ok((buffer, reusable.then_some(stream)));
            }
            Err(error) => last_error = Some(error),
        }
    }

    Err(last_error
        .map(Error::Io)
        .unwrap_or_else(|| Error::Io(io::Error::other("DNS-over-TCP exchange failed"))))
}

async fn connect(server: SocketAddr) -> Result<TcpStream, Error> {
    let stream = TcpStream::connect(server).await?;
    stream.set_nodelay(true)?;
    set_quickack(&stream);
    Ok(stream)
}

async fn round_trip(stream: &mut TcpStream, buffer: &mut Vec<u8>, len: u16, query: &[u8]) -> io::Result<bool> {
    set_quickack(stream);
    // Coalesce the length prefix and body into one write to avoid an extra
    // small packet and syscall.
    let mut framed: SmallVec<u8, 512> = SmallVec::with_capacity(2 + query.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(query);
    stream.write_all(&framed).await?;
    stream.flush().await?;

    let len = stream.read_u16().await? as usize;
    if len > MAX_MESSAGE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "DNS-over-TCP response is too large"));
    }
    buffer.resize(len, 0);
    stream.read_exact(&mut buffer[..len]).await?;

    // A server must send exactly one response for one query on a connection we
    // reuse. If more bytes are already available, the stream is desynchronized;
    // if it has closed, return the valid response but do not pool the stream.
    let mut extra = [0u8; 1];
    let reusable = match stream.try_read(&mut extra) {
        Ok(0) => false,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "DNS-over-TCP server sent trailing bytes",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => true,
        Err(_) => false,
    };

    Ok(reusable)
}

/// Ask Linux to ACK response segments immediately. This avoids the classic
/// Nagle + delayed-ACK interaction where a server that writes the length prefix
/// and body separately stalls the client for ~40 ms.
#[cfg(target_os = "linux")]
fn set_quickack(stream: &TcpStream) {
    use std::{mem, os::fd::AsRawFd};

    let value: libc::c_int = 1;
    // SAFETY: `stream` owns a valid socket for the duration of the call and
    // `value` is a correctly sized integer for TCP_QUICKACK. The return value is
    // advisory; failure only means the optimization is unavailable.
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_QUICKACK,
            (&raw const value).cast(),
            mem::size_of_val(&value) as libc::socklen_t,
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn set_quickack(_stream: &TcpStream) {}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn trailing_bytes_are_rejected() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 3];
            stream.read_exact(&mut request).await.unwrap();
            // A zero-length response followed by one extra byte.
            stream.write_all(&[0x00, 0x00, 0xde]).await.unwrap();
            stream.flush().await.unwrap();
        });

        let mut stream = TcpStream::connect(address).await.unwrap();
        let mut buffer = Vec::new();
        let error = round_trip(&mut stream, &mut buffer, 1, &[0]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn closed_after_response_is_not_reusable() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 3];
            stream.read_exact(&mut request).await.unwrap();
            stream.write_all(&[0x00, 0x00]).await.unwrap();
            stream.flush().await.unwrap();
            drop(stream);
        });

        let mut stream = TcpStream::connect(address).await.unwrap();
        let mut buffer = Vec::new();
        let reusable = round_trip(&mut stream, &mut buffer, 1, &[0]).await.unwrap();
        assert!(buffer.is_empty());
        assert!(!reusable);
        server.await.unwrap();
    }
}
