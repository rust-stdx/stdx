//! A per-host connection pool for HTTP/1.1 and HTTP/2.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, Once, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

#[cfg(feature = "websocket")]
use crate::connector::Alpn;
use crate::{
    connector::{Connector, PoolKey, PoolTarget, RawConn},
    error::{Error, TimeoutPhase},
    timeout::{Deadlines, at},
};

/// Connection-pool limits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PoolSettings {
    pub max_connections_per_host: usize,
    pub max_idle_per_host: usize,
    pub max_idle_connections: usize,
    pub pool_idle_timeout: Option<Duration>,
}

#[derive(Clone)]
pub(crate) struct Pool {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    connector: Arc<Connector>,
    settings: PoolSettings,
    hosts: Mutex<HashMap<String, HashMap<(bool, u16), Arc<HostPool>>>>,
    host_count: AtomicUsize,
    idle_total: AtomicUsize,
    reaper_started: Once,
    _closed: AtomicBool,
}

struct HostPool {
    idle_h1: Mutex<VecDeque<IdleH1>>,
    #[cfg(feature = "http2")]
    h2: Mutex<Option<Arc<H2Conn>>>,
    sem: Arc<Semaphore>,
    max_permits: usize,
    protocol: AtomicU8,
    connect_gate: tokio::sync::Mutex<()>,
    notify: Notify,
}

/// Upper bound on the number of host pools retained between reaper ticks.
/// A client that deliberately talks to an unbounded set of hosts would
/// otherwise grow this map faster than the reaper can shrink it.
const MAX_HOSTS: usize = 4096;

const PROTOCOL_UNKNOWN: u8 = 0;
const PROTOCOL_HTTP1: u8 = 1;
#[cfg(feature = "http2")]
const PROTOCOL_HTTP2: u8 = 2;

struct IdleH1 {
    sender: crate::http1::SendRequest,
    created: Instant,
    idle_since: Instant,
    permit: OwnedSemaphorePermit,
}

#[cfg(feature = "http2")]
struct H2Conn {
    sender: crate::http2::SendRequest,
    stream_changed: Arc<Notify>,
    in_flight: AtomicUsize,
    notify: Notify,
    last_used: Mutex<Instant>,
    _permit: OwnedSemaphorePermit,
}

/// A checked-out connection.
pub(crate) enum ConnLease {
    Http1(H1Lease),
    #[cfg(feature = "http2")]
    Http2(H2Lease),
}

pub(crate) struct H1Lease {
    sender: Option<crate::http1::SendRequest>,
    permit: Option<OwnedSemaphorePermit>,
    host: Arc<HostPool>,
    pool: Pool,
    created: Instant,
    reusable: bool,
}

#[cfg(feature = "http2")]
pub(crate) struct H2Lease {
    conn: Arc<H2Conn>,
    host: Arc<HostPool>,
    released: bool,
}

impl H1Lease {
    pub(crate) fn take_sender(&mut self) -> crate::http1::SendRequest {
        self.sender.take().expect("HTTP/1.1 lease already consumed")
    }

    pub(crate) fn put_sender(&mut self, sender: crate::http1::SendRequest) {
        self.sender = Some(sender);
    }

    pub(crate) fn mark_unreusable(&mut self) {
        self.reusable = false;
    }

    pub(crate) fn return_to_pool(mut self) {
        if !self.reusable {
            return;
        }
        let Some(sender) = self.sender.take() else {
            return;
        };
        if sender.is_closed() || !sender.is_ready() {
            self.sender = Some(sender);
            return;
        }
        let Some(permit) = self.permit.take() else {
            self.sender = Some(sender);
            return;
        };
        let now = Instant::now();
        self.pool.push_idle(
            &self.host,
            IdleH1 {
                sender,
                created: self.created,
                idle_since: now,
                permit,
            },
        );
    }
}

impl Drop for H1Lease {
    fn drop(&mut self) {
        if self.sender.is_some() || self.permit.is_some() {
            self.sender.take();
            self.permit.take();
            self.host.notify.notify_one();
        }
    }
}

#[cfg(feature = "http2")]
impl H2Lease {
    pub(crate) fn sender(&self) -> crate::http2::SendRequest {
        self.conn.sender.clone()
    }
}

#[cfg(feature = "http2")]
impl Drop for H2Lease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.conn.in_flight.fetch_sub(1, Ordering::Release);
        *self
            .conn
            .last_used
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
        self.conn.notify.notify_waiters();
        self.host.notify.notify_waiters();
    }
}

impl Pool {
    pub(crate) fn new(connector: Arc<Connector>, settings: PoolSettings) -> Self {
        Pool {
            inner: Arc::new(PoolInner {
                connector,
                settings,
                hosts: Mutex::new(HashMap::new()),
                host_count: AtomicUsize::new(0),
                idle_total: AtomicUsize::new(0),
                reaper_started: Once::new(),
                _closed: AtomicBool::new(false),
            }),
        }
    }

    pub(crate) async fn acquire(&self, target: &PoolTarget<'_>, deadlines: &Deadlines) -> Result<ConnLease, Error> {
        self.ensure_reaper();
        let host = self.host(target);
        let acquire_deadline = deadlines.phase(deadlines.acquire);

        loop {
            #[cfg(feature = "http2")]
            {
                let h2 = host.h2.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
                if let Some(conn) = h2 {
                    if conn.sender.is_closed() {
                        let mut slot = host.h2.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        if slot.as_ref().is_some_and(|current| Arc::ptr_eq(current, &conn)) {
                            *slot = None;
                        }
                        drop(slot);
                        host.notify.notify_waiters();
                        continue;
                    }

                    if let Some(lease) = try_h2(&host, &conn) {
                        return Ok(ConnLease::Http2(lease));
                    }

                    let notified = conn.notify.notified();
                    let changed = conn.stream_changed.notified();
                    if let Some(lease) = try_h2(&host, &conn) {
                        return Ok(ConnLease::Http2(lease));
                    }
                    wait_for_h2_slot(notified, changed, acquire_deadline).await?;
                    continue;
                }
            }

            if let Some(idle) = self.pop_idle(&host) {
                if idle.sender.is_closed() || !idle.sender.is_ready() {
                    continue;
                }
                return Ok(ConnLease::Http1(H1Lease {
                    sender: Some(idle.sender),
                    permit: Some(idle.permit),
                    host: host.clone(),
                    pool: self.clone(),
                    created: idle.created,
                    reusable: true,
                }));
            }

            let notified = host.notify.notified();
            #[cfg(feature = "http2")]
            if let Some(conn) = host.h2.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
                && let Some(lease) = try_h2(&host, &conn)
            {
                return Ok(ConnLease::Http2(lease));
            }
            if let Some(idle) = self.pop_idle(&host) {
                if idle.sender.is_closed() || !idle.sender.is_ready() {
                    continue;
                }
                return Ok(ConnLease::Http1(H1Lease {
                    sender: Some(idle.sender),
                    permit: Some(idle.permit),
                    host: host.clone(),
                    pool: self.clone(),
                    created: idle.created,
                    reusable: true,
                }));
            }

            let permit_future = host.sem.clone().acquire_owned();
            let mut notified = Box::pin(notified);
            let permit = tokio::select! {
                _ = &mut notified => continue,
                result = at(acquire_deadline, TimeoutPhase::Acquire, permit_future) => {
                    match result? {
                        Ok(permit) => permit,
                        Err(_) => return Err(Error::Connect("connection pool closed".to_string())),
                    }
                }
            };

            #[cfg(feature = "http2")]
            if let Some(conn) = host.h2.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
                && let Some(lease) = try_h2(&host, &conn)
            {
                drop(permit);
                return Ok(ConnLease::Http2(lease));
            }
            if let Some(idle) = self.pop_idle(&host) {
                drop(permit);
                if idle.sender.is_closed() || !idle.sender.is_ready() {
                    continue;
                }
                return Ok(ConnLease::Http1(H1Lease {
                    sender: Some(idle.sender),
                    permit: Some(idle.permit),
                    host: host.clone(),
                    pool: self.clone(),
                    created: idle.created,
                    reusable: true,
                }));
            }

            // Serialize protocol detection and HTTP/2 connection creation. Once
            // a host is known to be HTTP/1.1, new connections can be opened in
            // parallel.
            let protocol = host.protocol.load(Ordering::Acquire);
            let mut gate = if protocol == PROTOCOL_HTTP1 {
                None
            } else {
                Some(at(acquire_deadline, TimeoutPhase::Acquire, host.connect_gate.lock()).await?)
            };

            if gate.is_some() {
                // Another task may have created a connection while we waited
                // for the gate. Drop our permit and let the top of the loop
                // reuse the new connection (or wait for an HTTP/2 stream slot).
                #[cfg(feature = "http2")]
                let has_h2 = host
                    .h2
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_some();
                #[cfg(not(feature = "http2"))]
                let has_h2 = false;
                let has_idle = !host
                    .idle_h1
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_empty();
                if has_h2 || has_idle {
                    drop(permit);
                    drop(gate);
                    continue;
                }
                if host.protocol.load(Ordering::Acquire) == PROTOCOL_HTTP1 {
                    gate = None;
                }
            }

            let raw = match self.inner.connector.connect(&target.to_key(), deadlines.total).await {
                Ok(raw) => raw,
                Err(error) => {
                    drop(gate);
                    drop(permit);
                    return Err(error);
                }
            };

            match raw {
                RawConn::Http1 {
                    sender,
                } => {
                    host.protocol.store(PROTOCOL_HTTP1, Ordering::Release);
                    drop(gate);
                    return Ok(ConnLease::Http1(H1Lease {
                        sender: Some(sender),
                        permit: Some(permit),
                        host: host.clone(),
                        pool: self.clone(),
                        created: Instant::now(),
                        reusable: true,
                    }));
                }
                #[cfg(feature = "http2")]
                RawConn::Http2 {
                    sender,
                } => {
                    host.protocol.store(PROTOCOL_HTTP2, Ordering::Release);
                    let now = Instant::now();
                    let conn = Arc::new(H2Conn {
                        stream_changed: sender.stream_changed(),
                        sender,
                        in_flight: AtomicUsize::new(1),
                        notify: Notify::new(),
                        last_used: Mutex::new(now),
                        _permit: permit,
                    });

                    let mut slot = host.h2.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if slot.is_none() {
                        *slot = Some(conn.clone());
                        drop(slot);
                        drop(gate);
                        return Ok(ConnLease::Http2(H2Lease {
                            conn,
                            host: host.clone(),
                            released: false,
                        }));
                    }
                    drop(slot);
                    drop(conn);
                    drop(gate);
                    continue;
                }
            }
        }
    }

    /// Acquires the per-host connection permit without opening a connection.
    ///
    /// HTTP/3 connections hold this permit for the lifetime of the QUIC
    /// connection, so they count against the same per-host limit as TCP
    /// connections.
    #[cfg(all(feature = "http3", not(target_arch = "wasm32")))]
    pub(crate) async fn acquire_host_permit(
        &self,
        target: &PoolTarget<'_>,
        deadlines: &Deadlines,
    ) -> Result<OwnedSemaphorePermit, Error> {
        self.ensure_reaper();
        let host = self.host(target);
        let deadline = deadlines.phase(deadlines.acquire);
        at(deadline, TimeoutPhase::Acquire, host.sem.clone().acquire_owned())
            .await?
            .map_err(|_| Error::Connect("connection pool closed".to_string()))
    }

    /// Opens a dedicated connection and returns it together with the per-host
    /// permit that keeps the connection counted until the permit is dropped.
    #[cfg(feature = "websocket")]
    pub(crate) async fn connect_dedicated(
        &self,
        key: &PoolKey,
        deadlines: &Deadlines,
        alpn: Alpn,
    ) -> Result<(RawConn, OwnedSemaphorePermit), Error> {
        self.ensure_reaper();
        let host = self.host(&PoolTarget::from_key(key));
        let acquire_deadline = deadlines.phase(deadlines.acquire);
        let permit = at(acquire_deadline, TimeoutPhase::Acquire, host.sem.clone().acquire_owned())
            .await?
            .map_err(|_| Error::Connect("connection pool closed".to_string()))?;

        match self.inner.connector.connect_with(key, deadlines.total, alpn).await {
            Ok(raw) => Ok((raw, permit)),
            Err(error) => {
                drop(permit);
                Err(error)
            }
        }
    }

    /// Opens a raw connection without starting an HTTP protocol driver.
    ///
    /// This is used by the raw HTTP/1.1 testing API. Callers must not reuse the
    /// returned stream for pooled requests.
    pub(crate) async fn connect_raw(
        &self,
        key: &PoolKey,
        total: Option<tokio::time::Instant>,
    ) -> Result<crate::connector::Io, Error> {
        let (io, _) = self
            .inner
            .connector
            .connect_raw(key, total, crate::connector::Alpn::Http1)
            .await?;
        Ok(io)
    }

    fn host(&self, target: &PoolTarget<'_>) -> Arc<HostPool> {
        let mut hosts = self.inner.hosts.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(host) = hosts
            .get(target.host.as_ref())
            .and_then(|by_port| by_port.get(&(target.tls, target.port)))
            .cloned()
        {
            return host;
        }
        if self.inner.host_count.load(Ordering::Acquire) >= MAX_HOSTS {
            evict_unused_hosts(&mut hosts, &self.inner.idle_total, &self.inner.host_count);
            self.inner.host_count.store(Self::host_count(&hosts), Ordering::Release);
        }
        let max_permits = if self.inner.settings.max_connections_per_host == 0 {
            Semaphore::MAX_PERMITS
        } else {
            self.inner.settings.max_connections_per_host
        };
        let by_port = hosts.entry(target.host.as_ref().to_owned()).or_default();
        if !by_port.contains_key(&(target.tls, target.port)) {
            self.inner.host_count.fetch_add(1, Ordering::AcqRel);
        }
        by_port
            .entry((target.tls, target.port))
            .or_insert_with(|| {
                Arc::new(HostPool {
                    idle_h1: Mutex::new(VecDeque::new()),
                    #[cfg(feature = "http2")]
                    h2: Mutex::new(None),
                    sem: Arc::new(Semaphore::new(max_permits)),
                    max_permits,
                    protocol: AtomicU8::new(PROTOCOL_UNKNOWN),
                    connect_gate: tokio::sync::Mutex::new(()),
                    notify: Notify::new(),
                })
            })
            .clone()
    }

    fn host_count(hosts: &HashMap<String, HashMap<(bool, u16), Arc<HostPool>>>) -> usize {
        hosts.values().map(HashMap::len).sum()
    }

    fn pop_idle(&self, host: &HostPool) -> Option<IdleH1> {
        let mut idle = host.idle_h1.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let conn = idle.pop_back()?;
        drop(idle);
        self.inner.idle_total.fetch_sub(1, Ordering::AcqRel);
        Some(conn)
    }

    fn push_idle(&self, host: &HostPool, conn: IdleH1) {
        if self.inner.settings.max_idle_per_host == 0 || !self.reserve_idle() {
            return;
        }
        let mut idle = host.idle_h1.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if idle.len() >= self.inner.settings.max_idle_per_host {
            drop(idle);
            self.inner.idle_total.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        idle.push_back(conn);
        drop(idle);
        host.notify.notify_one();
    }

    fn reserve_idle(&self) -> bool {
        let max = self.inner.settings.max_idle_connections;
        loop {
            let current = self.inner.idle_total.load(Ordering::Acquire);
            if max != 0 && current >= max {
                return false;
            }
            if self
                .inner
                .idle_total
                .compare_exchange(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    fn ensure_reaper(&self) {
        self.inner.reaper_started.call_once(|| {
            let inner = Arc::downgrade(&self.inner);
            tokio::spawn(reap_loop(inner));
        });
    }
}

#[cfg(feature = "http2")]
fn try_h2(host: &Arc<HostPool>, conn: &Arc<H2Conn>) -> Option<H2Lease> {
    let max = conn.sender.max_streams();
    if max == 0 {
        return None;
    }
    if conn
        .in_flight
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            if current < max { Some(current + 1) } else { None }
        })
        .is_err()
    {
        return None;
    }
    *conn.last_used.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    Some(H2Lease {
        conn: conn.clone(),
        host: host.clone(),
        released: false,
    })
}

#[cfg(feature = "http2")]
async fn wait_for_h2_slot(
    notified: tokio::sync::futures::Notified<'_>,
    changed: tokio::sync::futures::Notified<'_>,
    deadline: Option<tokio::time::Instant>,
) -> Result<(), Error> {
    // Wake periodically so a closed connection cannot leave waiters asleep.
    let wait = async {
        tokio::select! {
            _ = notified => {}
            _ = changed => {}
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    };
    at(deadline, TimeoutPhase::Acquire, wait).await?;
    Ok(())
}

async fn reap_loop(inner: Weak<PoolInner>) {
    loop {
        let Some(strong) = inner.upgrade() else {
            return;
        };
        let interval = strong
            .settings
            .pool_idle_timeout
            .map(|timeout| timeout.clamp(Duration::from_millis(50), Duration::from_secs(30)))
            .unwrap_or(Duration::from_secs(30));
        drop(strong);
        tokio::time::sleep(interval).await;

        let Some(inner) = inner.upgrade() else {
            return;
        };
        let now = Instant::now();
        let timeout = inner.settings.pool_idle_timeout;

        let mut hosts = inner.hosts.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed_hosts = 0usize;
        hosts.retain(|_, by_port| {
            by_port.retain(|_, host| {
                {
                    let mut idle = host.idle_h1.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(timeout) = timeout {
                        let before = idle.len();
                        idle.retain(|conn| now.duration_since(conn.idle_since) <= timeout);
                        let removed = before - idle.len();
                        for _ in 0..removed {
                            inner.idle_total.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                }

                #[cfg(feature = "http2")]
                {
                    let mut slot = host.h2.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(conn) = slot.as_ref() {
                        let expired = timeout.is_some_and(|timeout| {
                            conn.in_flight.load(Ordering::Acquire) == 0
                                && now.duration_since(
                                    *conn.last_used.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
                                ) > timeout
                        });
                        if conn.sender.is_closed() || expired {
                            *slot = None;
                        }
                    }
                }

                let empty_h1 = host
                    .idle_h1
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_empty();
                #[cfg(feature = "http2")]
                let empty_h2 = host
                    .h2
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .is_none();
                #[cfg(not(feature = "http2"))]
                let empty_h2 = true;
                let no_permits = host.sem.available_permits() == host.max_permits;
                let no_waiters = Arc::strong_count(host) == 1;
                let keep = !(empty_h1 && empty_h2 && no_permits && no_waiters);
                if !keep {
                    removed_hosts += 1;
                }
                keep
            });
            !by_port.is_empty()
        });
        if removed_hosts > 0 {
            inner.host_count.fetch_sub(removed_hosts, Ordering::AcqRel);
        }
    }
}

/// Drops host pools that no caller is currently using and keeps the global
/// idle-connection counter consistent with the dropped `IdleH1` entries.
fn evict_unused_hosts(
    hosts: &mut HashMap<String, HashMap<(bool, u16), Arc<HostPool>>>,
    idle_total: &AtomicUsize,
    host_count: &AtomicUsize,
) {
    let mut removed_idle = 0usize;
    let mut removed_hosts = 0usize;
    hosts.retain(|_, by_port| {
        by_port.retain(|_, host| {
            let keep = Arc::strong_count(host) > 1;
            if !keep {
                removed_hosts += 1;
                removed_idle += host
                    .idle_h1
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len();
            }
            keep
        });
        !by_port.is_empty()
    });
    if removed_idle > 0 {
        idle_total.fetch_sub(removed_idle, Ordering::AcqRel);
    }
    if removed_hosts > 0 {
        host_count.fetch_sub(removed_hosts, Ordering::AcqRel);
    }
}

#[allow(dead_code)]
fn _assert_send_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Pool>();
    assert_send_sync::<H1Lease>();
    #[cfg(feature = "http2")]
    assert_send_sync::<H2Lease>();
    assert_send_sync::<ConnLease>();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn evicting_hosts_updates_idle_total() {
        let (client, _server) = tokio::io::duplex(64);
        let sender = crate::http1::handshake(client);
        let sem = Arc::new(Semaphore::new(1));
        let permit = sem.clone().acquire_owned().await.unwrap();
        let now = Instant::now();
        let host = Arc::new(HostPool {
            idle_h1: Mutex::new(VecDeque::from([IdleH1 {
                sender,
                created: now,
                idle_since: now,
                permit,
            }])),
            #[cfg(feature = "http2")]
            h2: Mutex::new(None),
            sem,
            max_permits: 1,
            protocol: AtomicU8::new(PROTOCOL_HTTP1),
            connect_gate: tokio::sync::Mutex::new(()),
            notify: Notify::new(),
        });
        let mut hosts: HashMap<String, HashMap<(bool, u16), Arc<HostPool>>> = HashMap::new();
        hosts.insert("example.com".to_owned(), HashMap::from([((false, 80), host)]));
        let idle_total = AtomicUsize::new(1);
        let host_count = AtomicUsize::new(1);

        evict_unused_hosts(&mut hosts, &idle_total, &host_count);

        assert!(hosts.is_empty());
        assert_eq!(idle_total.load(Ordering::Acquire), 0);
        assert_eq!(host_count.load(Ordering::Acquire), 0);
    }
}
