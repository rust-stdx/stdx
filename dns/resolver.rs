//! The stub resolver.

use std::{
    borrow::Cow,
    collections::HashMap,
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use singleflight::Group;
use small_collections::SmallVec;
use tokio::time::timeout;

#[cfg(not(target_arch = "wasm32"))]
use crate::transport::{TcpPool, tcp_exchange, udp_exchange};
use crate::{
    Error,
    cache::{Cache, CacheKey},
    config::{IpStrategy, NameServer, NameServerProtocol, ResolverConfig, ResolverOptions},
    hosts::Hosts,
    https::HttpsRecord,
    message::{
        Lookup, MAX_ADDRESSES, addresses_for_into, adjust_ttls, build_query, follow_chain, https_records, negative_ttl,
        validate_response,
    },
    system::system_config,
    transport::{DohEndpoint, DohTransport},
    wire::{Message, Name, Query, RecordType, ResponseCode},
};

const MAX_MESSAGE: usize = 65_535;
const MAX_CNAME_DEPTH: usize = 8;
const MAX_HTTPS_ALIASES: usize = 4;
const MAX_HTTPS_RECORDS: usize = 16;
const MAX_CANDIDATES: usize = 8;
const MAX_SEARCH_DOMAINS: usize = 6;
const MAX_NAME_SERVERS: usize = 8;
const MAX_HOST_LEN: usize = 1024;
const MAX_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_TOTAL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CACHE_CAPACITY: u64 = 1_000_000;
const MAX_CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_CACHE_ENTRY_BYTES: usize = 1024 * 1024;
const MAX_INFLIGHT: usize = 65_536;
const IP_FAMILY_GRACE: Duration = Duration::from_millis(50);
const SERVER_BACKOFF: Duration = Duration::from_secs(5);
#[cfg(all(feature = "system-config", not(target_arch = "wasm32")))]
const SYSTEM_CONFIG_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(all(feature = "system-config", not(target_arch = "wasm32")))]
const MAX_RESOLV_CONF_BYTES: u64 = 64 * 1024;
#[cfg(all(feature = "system-config", not(target_arch = "wasm32")))]
const MAX_HOSTS_BYTES: u64 = 8 * 1024 * 1024;

/// The immutable part of a resolver's configuration.
struct ResolverSettings {
    config: ResolverConfig,
    options: ResolverOptions,
    /// Configuration generation, used in cache and in-flight keys.
    epoch: u64,
}

/// A small asynchronous DNS stub resolver.
///
/// The resolver supports plain DNS over UDP with TCP fallback, plain DNS over
/// TCP, and DNS-over-HTTPS through a user-supplied [`DohTransport`]. It reads
/// `/etc/hosts` and, when the `system-config` feature is enabled, the system
/// `/etc/resolv.conf` and refreshes both when their modification times change.
///
/// Responses are cached by default using a cache bounded by both entry count
/// and an estimated per-entry size. Concurrent lookups for the same question
/// are deduplicated.
///
/// The in-flight deduplication map is proportional to the number of *distinct*
/// questions being resolved at once. Applications that resolve unbounded,
/// attacker-controlled host names concurrently should apply their own
/// concurrency limit.
///
/// On platforms without a usable system configuration, construction falls back
/// to Cloudflare's public resolvers. Use [`Resolver::new`] or
/// [`Resolver::with_options`] with an explicit configuration to avoid that.
pub struct Resolver {
    settings: RwLock<Arc<ResolverSettings>>,
    hosts: RwLock<Arc<Hosts>>,
    #[cfg(feature = "system-config")]
    #[cfg_attr(any(target_arch = "wasm32", not(feature = "system-config")), allow(dead_code))]
    system: Option<SystemConfig>,
    #[cfg(all(feature = "system-config", unix))]
    hosts_system: Option<HostsSystem>,
    cache: Option<Cache>,
    doh: Option<Arc<dyn DohTransport>>,
    #[cfg(not(target_arch = "wasm32"))]
    tcp: TcpPool,
    health: Mutex<HashMap<SocketAddr, Instant>>,
    inflight: Group<CacheKey, Result<Lookup, Arc<Error>>>,
    exchange_limit: tokio::sync::Semaphore,
}

impl Resolver {
    /// Creates a resolver with default options.
    ///
    /// Invalid values are normalized to safe bounds; see
    /// [`Resolver::try_with_options`] for a strict variant.
    pub fn new(config: ResolverConfig) -> Self {
        Resolver::with_options(config, ResolverOptions::default())
    }

    /// Creates a resolver with explicit options.
    ///
    /// The configuration is normalized in place: at most eight name servers,
    /// six search domains, `attempts` in `1..=10`, `ndots` at most 15,
    /// `max_inflight` in `1..=65536`, and bounded timeouts and cache sizes.
    /// Use [`Resolver::try_with_options`] to reject values outside those
    /// limits instead.
    pub fn with_options(config: ResolverConfig, options: ResolverOptions) -> Self {
        let (config, options) = normalize_config(config, options);
        Resolver::assemble(config, options, None, None)
    }

    /// Creates a resolver with explicit options, rejecting invalid values.
    ///
    /// Returns [`Error::Config`] when a limit would have to be silently
    /// normalized.
    pub fn try_with_options(config: ResolverConfig, options: ResolverOptions) -> Result<Self, Error> {
        validate_config(&config, &options)?;
        Ok(Resolver::with_options(config, options))
    }

    /// Creates a resolver from the operating system configuration.
    ///
    /// If the system configuration cannot be read, Cloudflare's public
    /// resolvers are used so that construction never fails.
    pub fn from_system() -> Self {
        Resolver::from_system_with_timeout(None)
    }

    /// Creates a resolver from the operating system configuration and applies
    /// an optional query timeout.
    ///
    /// When the `system-config` feature is enabled, Unix resolvers re-read
    /// `/etc/resolv.conf` and `/etc/hosts` when their modification times
    /// change, at most once every five seconds.
    pub fn from_system_with_timeout(timeout: Option<Duration>) -> Self {
        let (config, mut options) = system_config();
        if let Some(timeout) = timeout {
            options.timeout = timeout;
        }
        let (config, options) = normalize_config(config, options);

        #[cfg(feature = "system-config")]
        let system = Some(SystemConfig::new(timeout));
        #[cfg(not(feature = "system-config"))]
        let system = None;

        Resolver::assemble(config, options, system, timeout)
    }

    fn assemble(
        config: ResolverConfig,
        options: ResolverOptions,
        system: Option<SystemConfig>,
        timeout_override: Option<Duration>,
    ) -> Self {
        let _ = &system;
        let _ = timeout_override;
        let max_inflight = options.max_inflight;
        let cache = options.cache.enabled.then(|| Cache::new(options.cache.clone()));
        let hosts = Arc::new(Hosts::from_system());

        #[cfg(all(feature = "system-config", unix))]
        let hosts_system = Some(HostsSystem::new());

        Resolver {
            settings: RwLock::new(Arc::new(ResolverSettings {
                config,
                options,
                epoch: 0,
            })),
            hosts: RwLock::new(hosts),
            #[cfg(feature = "system-config")]
            system: system.map(|mut system| {
                system.timeout_override = timeout_override;
                system
            }),
            #[cfg(all(feature = "system-config", unix))]
            hosts_system,
            cache,
            doh: None,
            #[cfg(not(target_arch = "wasm32"))]
            tcp: TcpPool::new(),
            health: Mutex::new(HashMap::new()),
            inflight: Group::new(),
            exchange_limit: tokio::sync::Semaphore::new(max_inflight),
        }
    }

    /// Installs the transport used for DNS-over-HTTPS name servers.
    pub fn with_doh_transport(mut self, transport: Arc<dyn DohTransport>) -> Self {
        self.doh = Some(transport);
        self
    }

    /// Clears all cached responses and releases their memory.
    pub fn clear_cache(&self) {
        if let Some(cache) = &self.cache {
            cache.clear();
        }
    }

    /// Resolves `host` to one or more IP addresses.
    ///
    /// IP literals are returned unchanged. `/etc/hosts` is consulted before
    /// DNS. A and AAAA queries are issued according to
    /// [`ResolverOptions::ip_strategy`]; the returned list never contains a
    /// family excluded by that strategy.
    ///
    /// At most 32 addresses are returned. When both families are requested and
    /// one family answers quickly, the other is given a short grace period
    /// rather than the full per-server timeout. The overall lookup is bounded
    /// by [`ResolverOptions::total_timeout`] when set.
    pub async fn lookup_ip(&self, host: &str) -> Result<Vec<IpAddr>, Error> {
        self.refresh_system_config().await;

        if let Ok(address) = host.parse::<IpAddr>() {
            return Ok(vec![address]);
        }

        self.refresh_hosts().await;
        let settings = self.snapshot_settings();
        let future = self.lookup_ip_inner(host, settings.clone());
        with_deadline(settings.options.total_timeout, future).await
    }

    /// Resolves HTTPS service binding records for `host`.
    ///
    /// Negative responses produce an empty list. `AliasMode` records are
    /// followed up to four hops; exceeding that bound returns
    /// [`Error::AliasLoop`]. At most 16 service records are returned, ordered
    /// by priority.
    pub async fn lookup_https(&self, host: &str) -> Result<Vec<HttpsRecord>, Error> {
        self.refresh_system_config().await;
        let settings = self.snapshot_settings();
        let future = self.lookup_https_inner(host, settings.clone());
        with_deadline(settings.options.total_timeout, future).await
    }

    /// Performs one logical lookup, following CNAME chains.
    ///
    /// The returned message has its TTLs reduced by the time spent in the cache
    /// and, for DoH, by the HTTP `Age` header. It does not consult `/etc/hosts`
    /// or the localhost special case; use [`Resolver::lookup_ip`] for that.
    ///
    /// This clones the cached message. Use [`Resolver::query_arc`] to avoid the
    /// clone when the TTLs do not need adjusting.
    pub async fn query(&self, name: &str, record_type: RecordType) -> Result<Message, Error> {
        let message = self.query_arc(name, record_type).await?;
        Ok((*message).clone())
    }

    /// Like [`Resolver::query`], but returns the cached message directly when
    /// its TTLs are still accurate.
    ///
    /// When the response has aged (including a non-zero DoH `Age`), the
    /// returned `Arc` points to an adjusted copy.
    pub async fn query_arc(&self, name: &str, record_type: RecordType) -> Result<Arc<Message>, Error> {
        self.refresh_system_config().await;
        let settings = self.snapshot_settings();
        let future = self.query_lookup(name, record_type, &settings);
        let lookup = with_deadline(settings.options.total_timeout, future).await?;
        let elapsed = Instant::now().saturating_duration_since(lookup.received);
        if elapsed < Duration::from_secs(1) {
            Ok(lookup.message)
        } else {
            let mut message = (*lookup.message).clone();
            adjust_ttls(&mut message, elapsed);
            Ok(Arc::new(message))
        }
    }

    async fn lookup_ip_inner(&self, host: &str, settings: Arc<ResolverSettings>) -> Result<Vec<IpAddr>, Error> {
        validate_host(host)?;

        let hosts = self.snapshot_hosts();
        // `/etc/hosts` normally contains A-labels (punycode). Convert a
        // non-ASCII input so a hosts entry can satisfy it without waiting for
        // DNS. ASCII names take the allocation-free path.
        let hosts_name = if host.is_ascii() {
            Cow::Borrowed(host)
        } else {
            Name::from_utf8(host)
                .map(|name| Cow::Owned(name.to_utf8()))
                .unwrap_or(Cow::Borrowed(host))
        };
        let mut addresses: SmallVec<IpAddr, 8> = SmallVec::new();
        if hosts.lookup_into(&hosts_name, &mut addresses) {
            filter_strategy(&mut addresses, settings.options.ip_strategy);
            addresses.truncate(MAX_ADDRESSES);
            if !addresses.is_empty() {
                return Ok(addresses.as_slice().to_vec());
            }
        }
        if is_localhost(host) {
            return Ok(local_addresses(settings.options.ip_strategy));
        }

        let candidates = candidates(host, &settings.config, &settings.options)?;
        let mut last_error = None;
        for name in candidates {
            match self
                .lookup_ip_name(&name, settings.options.ip_strategy, &settings)
                .await
            {
                Ok(addresses) if !addresses.is_empty() => return Ok(addresses),
                Ok(_) => {}
                Err(Error::NoRecords {
                    ..
                }) => {}
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| Error::NoRecords {
            name: error_name(host),
        }))
    }

    async fn lookup_https_inner(&self, host: &str, settings: Arc<ResolverSettings>) -> Result<Vec<HttpsRecord>, Error> {
        validate_host(host)?;
        if host.parse::<IpAddr>().is_ok() || is_localhost(host) {
            return Ok(Vec::new());
        }

        let candidates = candidates(host, &settings.config, &settings.options)?;
        let mut last_error = None;
        for candidate in candidates {
            let mut name = candidate;
            let mut finished = false;
            for _ in 0..MAX_HTTPS_ALIASES {
                let message = match self.query_follow(&name, RecordType::HTTPS, &settings).await {
                    Ok(message) => message,
                    Err(Error::NoRecords {
                        ..
                    }) => {
                        finished = true;
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error);
                        finished = true;
                        break;
                    }
                };
                let (alias, mut records) = https_records(&message.message, &message.final_name);
                if let Some(alias) = alias {
                    if alias.to_utf8() == "." {
                        finished = true;
                        break;
                    }
                    if alias == name {
                        last_error = Some(Error::AliasLoop);
                        finished = true;
                        break;
                    }
                    name = alias;
                    continue;
                }
                if !records.is_empty() {
                    records.sort_by_key(|record| record.priority);
                    records.truncate(MAX_HTTPS_RECORDS);
                    return Ok(records);
                }
                finished = true;
                break;
            }
            if !finished && last_error.is_none() {
                last_error = Some(Error::AliasLoop);
            }
        }

        match last_error {
            Some(error) => Err(error),
            None => Ok(Vec::new()),
        }
    }

    async fn lookup_ip_name(
        &self,
        name: &Name,
        strategy: IpStrategy,
        settings: &ResolverSettings,
    ) -> Result<Vec<IpAddr>, Error> {
        let mut addresses = Vec::with_capacity(2);
        let mut last_error = None;

        match strategy {
            IpStrategy::Ipv4AndIpv6 => {
                let mut ipv4 = Box::pin(self.query_follow(name, RecordType::A, settings));
                let mut ipv6 = Box::pin(self.query_follow(name, RecordType::AAAA, settings));
                let first_is_ipv4 = tokio::select! {
                    result = &mut ipv4 => {
                        collect_result(result, RecordType::A, &mut addresses, &mut last_error);
                        true
                    }
                    result = &mut ipv6 => {
                        collect_result(result, RecordType::AAAA, &mut addresses, &mut last_error);
                        false
                    }
                };

                let (other, other_type) = if first_is_ipv4 {
                    (&mut ipv6, RecordType::AAAA)
                } else {
                    (&mut ipv4, RecordType::A)
                };

                if addresses.is_empty() {
                    collect_result(other.await, other_type, &mut addresses, &mut last_error);
                } else if let Ok(result) = timeout(IP_FAMILY_GRACE, other.as_mut()).await {
                    // Include the second family when it is already cheap to do
                    // so, but do not wait for its full timeout.
                    collect_result(result, other_type, &mut addresses, &mut last_error);
                }
            }
            IpStrategy::Ipv4Only => {
                collect_result(
                    self.query_follow(name, RecordType::A, settings).await,
                    RecordType::A,
                    &mut addresses,
                    &mut last_error,
                );
            }
            IpStrategy::Ipv6Only => {
                collect_result(
                    self.query_follow(name, RecordType::AAAA, settings).await,
                    RecordType::AAAA,
                    &mut addresses,
                    &mut last_error,
                );
            }
        }

        if addresses.is_empty() {
            if let Some(error) = last_error {
                return Err(error);
            }
            return Err(Error::NoRecords {
                name: name.to_utf8(),
            });
        }
        addresses.truncate(MAX_ADDRESSES);
        Ok(addresses)
    }

    async fn query_lookup(
        &self,
        name: &str,
        record_type: RecordType,
        settings: &ResolverSettings,
    ) -> Result<Lookup, Error> {
        let candidates = candidates(name, &settings.config, &settings.options)?;
        let mut last_error = None;
        for name in candidates {
            match self.query_follow(&name, record_type, settings).await {
                Ok(lookup) => return Ok(lookup),
                Err(Error::NoRecords {
                    ..
                }) => {}
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| Error::NoRecords {
            name: error_name(name),
        }))
    }

    async fn query_follow(
        &self,
        name: &Name,
        record_type: RecordType,
        settings: &ResolverSettings,
    ) -> Result<Lookup, Error> {
        let mut name = name.clone();
        for _ in 0..MAX_CNAME_DEPTH {
            let lookup = self.query_once(&name, record_type, settings).await?;
            if lookup.negative {
                return Err(Error::NoRecords {
                    name: lookup.final_name.to_utf8(),
                });
            }
            if lookup.found {
                return Ok(lookup);
            }
            let Some(target) = lookup.next.clone() else {
                return Ok(lookup);
            };
            if target == name {
                return Err(Error::AliasLoop);
            }
            name = target;
        }
        Err(Error::AliasLoop)
    }

    async fn query_once(
        &self,
        name: &Name,
        record_type: RecordType,
        settings: &ResolverSettings,
    ) -> Result<Lookup, Error> {
        let key = CacheKey {
            epoch: settings.epoch,
            query: Query::query(name.clone(), record_type),
        };
        if let Some(cache) = &self.cache
            && let Some(lookup) = cache.get(&key)
        {
            return Ok(lookup);
        }

        let call_key = key.clone();
        let result = self
            .inflight
            .call_async(key, || async {
                self.query_once_uncached(name, record_type, call_key, settings).await
            })
            .await
            .val;

        match result {
            Ok(lookup) => Ok(lookup),
            Err(error) => match Arc::try_unwrap(error) {
                Ok(error) => Err(error),
                Err(error) => Err(Error::Shared(error)),
            },
        }
    }

    async fn query_once_uncached(
        &self,
        name: &Name,
        record_type: RecordType,
        key: CacheKey,
        settings: &ResolverSettings,
    ) -> Result<Lookup, Arc<Error>> {
        if settings.config.name_servers.is_empty() {
            return Err(Arc::new(Error::NoNameServers));
        }

        let mut last_error = None;
        for _ in 0..settings.options.attempts {
            let servers = self.eligible_servers(&settings.config.name_servers);
            for server in servers {
                match self.exchange(server, name, record_type, &settings.options).await {
                    Ok((message, age)) => {
                        self.mark_healthy(server.socket_addr());
                        let negative = match message.metadata.response_code {
                            ResponseCode::NoError => message.answers.is_empty(),
                            ResponseCode::NXDomain => true,
                            code => {
                                last_error = Some(Error::Response {
                                    code: code.to_string(),
                                });
                                continue;
                            }
                        };

                        let chain = follow_chain(&message, name, record_type);
                        let ttl = if negative {
                            negative_ttl(&message, name).unwrap_or(Duration::ZERO)
                        } else {
                            chain.ttl.unwrap_or(Duration::ZERO)
                        };
                        let age = age.unwrap_or_default();
                        let ttl = ttl.saturating_sub(age);
                        let now = Instant::now();
                        let received = now.checked_sub(age).unwrap_or(now);
                        let message = Arc::new(message);
                        if let Some(cache) = &self.cache {
                            cache.insert(
                                key.clone(),
                                message.clone(),
                                ttl,
                                negative,
                                received,
                                chain.final_name.clone(),
                                chain.found,
                                chain.next.clone(),
                            );
                        }
                        return Ok(Lookup {
                            message,
                            negative,
                            received,
                            final_name: chain.final_name,
                            found: chain.found,
                            next: chain.next,
                        });
                    }
                    Err(error) => {
                        if error.is_transport() {
                            self.mark_unhealthy(server.socket_addr());
                        }
                        last_error = Some(error);
                    }
                }
            }
        }

        Err(Arc::new(last_error.unwrap_or(Error::NoNameServers)))
    }

    async fn exchange(
        &self,
        server: &NameServer,
        name: &Name,
        record_type: RecordType,
        options: &ResolverOptions,
    ) -> Result<(Message, Option<Duration>), Error> {
        let _permit = self
            .exchange_limit
            .acquire()
            .await
            .map_err(|_| Error::Io(std::io::Error::other("resolver is shutting down")))?;
        let address = server.socket_addr();
        match &server.protocol {
            NameServerProtocol::Udp => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let (id, query) = build_query(name, record_type, options, false)?;
                    let response = timeout(options.timeout, udp_exchange(address, &query)).await;
                    match response {
                        Ok(Ok(response)) => {
                            let message = validate_response(&response, id, name, record_type, MAX_MESSAGE)?;
                            if !message.metadata.truncation {
                                return Ok((message, None));
                            }
                        }
                        Ok(Err(Error::Truncated)) => {}
                        Ok(Err(error)) => return Err(error),
                        Err(_) => return Err(Error::Timeout),
                    }

                    let (id, query) = build_query(name, record_type, options, false)?;
                    let (response, stream) = timeout(options.timeout, tcp_exchange(&self.tcp, address, &query))
                        .await
                        .map_err(|_| Error::Timeout)??;
                    let message = validate_response(&response, id, name, record_type, MAX_MESSAGE)?;
                    if message.metadata.truncation {
                        return Err(Error::Truncated);
                    }
                    if let Some(stream) = stream {
                        self.tcp.put(address, stream, response);
                    }
                    return Ok((message, None));
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = (address, options, name, record_type);
                    Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        "plain DNS is not supported on this target",
                    )))
                }
            }
            NameServerProtocol::Tcp => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let (id, query) = build_query(name, record_type, options, false)?;
                    let (response, stream) = timeout(options.timeout, tcp_exchange(&self.tcp, address, &query))
                        .await
                        .map_err(|_| Error::Timeout)??;
                    let message = validate_response(&response, id, name, record_type, MAX_MESSAGE)?;
                    if message.metadata.truncation {
                        return Err(Error::Truncated);
                    }
                    if let Some(stream) = stream {
                        self.tcp.put(address, stream, response);
                    }
                    return Ok((message, None));
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = (address, options, name, record_type);
                    Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        "plain DNS is not supported on this target",
                    )))
                }
            }
            NameServerProtocol::Https(doh) => {
                let Some(transport) = &self.doh else {
                    return Err(Error::Doh("no DNS-over-HTTPS transport is installed".to_owned()));
                };
                let (id, query) = build_query(name, record_type, options, true)?;
                let endpoint = DohEndpoint {
                    address,
                    server_name: &doh.server_name,
                    path: &doh.path,
                    protocol: doh.protocol,
                };
                endpoint.validate()?;
                let response = timeout(options.timeout, transport.exchange(&endpoint, &query))
                    .await
                    .map_err(|_| Error::Timeout)??;
                let message = validate_response(&response.body, id, name, record_type, MAX_MESSAGE)?;
                if message.metadata.truncation {
                    return Err(Error::Truncated);
                }
                Ok((message, response.age))
            }
        }
    }

    fn snapshot_settings(&self) -> Arc<ResolverSettings> {
        self.settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn snapshot_hosts(&self) -> Arc<Hosts> {
        self.hosts
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn eligible_servers<'a>(&self, servers: &'a [NameServer]) -> SmallVec<&'a NameServer, MAX_NAME_SERVERS> {
        let now = Instant::now();
        let mut eligible: SmallVec<&'a NameServer, MAX_NAME_SERVERS> =
            servers.iter().filter(|server| self.available(server, now)).collect();
        if eligible.is_empty() {
            eligible.extend(servers.iter());
        }
        eligible
    }

    fn available(&self, server: &NameServer, now: Instant) -> bool {
        let health = self.health.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        health.get(&server.socket_addr()).is_none_or(|until| *until <= now)
    }

    fn mark_healthy(&self, address: SocketAddr) {
        self.health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&address);
    }

    fn mark_unhealthy(&self, address: SocketAddr) {
        self.health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(address, Instant::now() + SERVER_BACKOFF);
    }

    #[cfg(all(feature = "system-config", not(target_arch = "wasm32")))]
    async fn refresh_system_config(&self) {
        let Some(system) = &self.system else {
            return;
        };

        let now = Instant::now();
        {
            let mut state = system.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if now.saturating_duration_since(state.last_checked) < SYSTEM_CONFIG_INTERVAL {
                return;
            }
            state.last_checked = now;
        }

        let modified = tokio::fs::metadata(&system.path)
            .await
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        {
            let state = system.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if modified == state.last_modified {
                return;
            }
        }

        let too_large = tokio::fs::metadata(&system.path)
            .await
            .ok()
            .is_some_and(|metadata| metadata.len() > MAX_RESOLV_CONF_BYTES);
        if too_large {
            return;
        }
        let Ok(data) = tokio::fs::read(&system.path).await else {
            // Do not record the new mtime: a transient read failure must be
            // retried on the next interval.
            return;
        };
        if data.len() > MAX_RESOLV_CONF_BYTES as usize {
            return;
        }

        {
            let mut state = system.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.last_modified = modified;
        }

        let (mut config, mut options) = crate::system::parse_resolv_conf(&data);
        if config.name_servers.is_empty() {
            let mut fallback = ResolverConfig::cloudflare();
            fallback.search = config.search;
            config = fallback;
        }
        if let Some(timeout) = system.timeout_override {
            options.timeout = timeout;
        }
        let current = self
            .settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        // `max_inflight` is not part of resolv.conf; preserve the configured
        // value across a refresh.
        options.max_inflight = current.options.max_inflight;
        let (config, options) = normalize_config(config, options);
        let epoch = current.epoch.wrapping_add(1);
        *self.settings.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(ResolverSettings {
            config,
            options,
            epoch,
        });
        self.health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        #[cfg(not(target_arch = "wasm32"))]
        self.tcp.clear();
        self.clear_cache();
    }

    #[cfg(not(all(feature = "system-config", not(target_arch = "wasm32"))))]
    async fn refresh_system_config(&self) {}

    #[cfg(all(feature = "system-config", unix, not(target_arch = "wasm32")))]
    async fn refresh_hosts(&self) {
        let Some(system) = &self.hosts_system else {
            return;
        };

        let now = Instant::now();
        {
            let mut state = system.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if now.saturating_duration_since(state.last_checked) < SYSTEM_CONFIG_INTERVAL {
                return;
            }
            state.last_checked = now;
        }

        let modified = tokio::fs::metadata(&system.path)
            .await
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        {
            let state = system.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if modified == state.last_modified {
                return;
            }
        }

        let too_large = tokio::fs::metadata(&system.path)
            .await
            .ok()
            .is_some_and(|metadata| metadata.len() > MAX_HOSTS_BYTES);
        if too_large {
            return;
        }
        let Ok(data) = tokio::fs::read(&system.path).await else {
            return;
        };
        if data.len() > MAX_HOSTS_BYTES as usize {
            return;
        }
        {
            let mut state = system.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.last_modified = modified;
        }
        let hosts = Hosts::parse(&data);
        *self.hosts.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(hosts);
    }

    #[cfg(not(all(feature = "system-config", unix, not(target_arch = "wasm32"))))]
    async fn refresh_hosts(&self) {}
}

#[allow(dead_code)]
struct SystemConfig {
    path: PathBuf,
    state: Mutex<SystemState>,
    timeout_override: Option<Duration>,
}

#[allow(dead_code)]
impl SystemConfig {
    fn new(_timeout_override: Option<Duration>) -> Self {
        let path = PathBuf::from("/etc/resolv.conf");
        let modified = std::fs::metadata(&path).and_then(|metadata| metadata.modified()).ok();
        SystemConfig {
            path,
            state: Mutex::new(SystemState {
                last_checked: Instant::now(),
                last_modified: modified,
            }),
            timeout_override: None,
        }
    }
}

#[cfg(all(feature = "system-config", unix))]
struct HostsSystem {
    path: PathBuf,
    state: Mutex<SystemState>,
}

#[cfg(all(feature = "system-config", unix))]
impl HostsSystem {
    fn new() -> Self {
        let path = PathBuf::from("/etc/hosts");
        let modified = std::fs::metadata(&path).and_then(|metadata| metadata.modified()).ok();
        HostsSystem {
            path,
            state: Mutex::new(SystemState {
                last_checked: Instant::now(),
                last_modified: modified,
            }),
        }
    }
}

#[cfg_attr(any(target_arch = "wasm32", not(feature = "system-config")), allow(dead_code))]
struct SystemState {
    last_checked: Instant,
    last_modified: Option<std::time::SystemTime>,
}

fn parse_name(name: &str) -> Result<Name, Error> {
    let mut name = Name::from_utf8(name).map_err(|error| Error::InvalidName {
        name: error_name(name),
        reason: error.to_string(),
    })?;
    name.set_fqdn(true);
    Ok(name)
}

fn candidates(host: &str, config: &ResolverConfig, options: &ResolverOptions) -> Result<Vec<Name>, Error> {
    if host.is_empty() {
        return Err(Error::InvalidName {
            name: String::new(),
            reason: "name is empty".to_owned(),
        });
    }
    if host.len() > MAX_HOST_LEN {
        return Err(Error::InvalidName {
            name: error_name(host),
            reason: format!("name exceeds {MAX_HOST_LEN} bytes"),
        });
    }

    let rooted_input = host.ends_with('.');
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return Err(Error::InvalidName {
            name: String::new(),
            reason: "name is empty".to_owned(),
        });
    }

    let original = parse_name(host)?;
    if rooted_input {
        return Ok(vec![original]);
    }

    let mut candidates = Vec::with_capacity((1 + config.search.len()).min(MAX_CANDIDATES));
    let has_ndots = host.matches('.').count() >= options.ndots;
    if has_ndots || config.search.is_empty() {
        candidates.push(original.clone());
    }
    for search in config.search.iter().take(MAX_SEARCH_DOMAINS) {
        let Ok(domain) = parse_name(search) else {
            continue;
        };
        if let Ok(candidate) = original.clone().append_domain(&domain) {
            candidates.push(candidate);
        }
        if candidates.len() >= MAX_CANDIDATES {
            break;
        }
    }
    if !has_ndots && !config.search.is_empty() && candidates.len() < MAX_CANDIDATES {
        candidates.push(original);
    }
    candidates.truncate(MAX_CANDIDATES);
    Ok(candidates)
}

fn validate_config(config: &ResolverConfig, options: &ResolverOptions) -> Result<(), Error> {
    if config.name_servers.len() > MAX_NAME_SERVERS {
        return Err(Error::Config(format!("at most {MAX_NAME_SERVERS} name servers are supported")));
    }
    if config.search.len() > MAX_SEARCH_DOMAINS {
        return Err(Error::Config(format!(
            "at most {MAX_SEARCH_DOMAINS} search domains are supported"
        )));
    }
    if !(1..=10).contains(&options.attempts) {
        return Err(Error::Config("attempts must be between 1 and 10".to_owned()));
    }
    if options.ndots > 15 {
        return Err(Error::Config("ndots must be between 0 and 15".to_owned()));
    }
    if options.max_inflight == 0 || options.max_inflight > MAX_INFLIGHT {
        return Err(Error::Config(format!("max_inflight must be between 1 and {MAX_INFLIGHT}")));
    }
    if options.timeout.is_zero() || options.timeout > MAX_TIMEOUT {
        return Err(Error::Config(format!(
            "timeout must be between 1 ms and {} seconds",
            MAX_TIMEOUT.as_secs()
        )));
    }
    if let Some(total) = options.total_timeout
        && (total.is_zero() || total > MAX_TOTAL_TIMEOUT)
    {
        return Err(Error::Config(format!(
            "total_timeout must be between 1 ms and {} seconds",
            MAX_TOTAL_TIMEOUT.as_secs()
        )));
    }
    let cache = &options.cache;
    if cache.positive_min_ttl > cache.positive_max_ttl || cache.negative_min_ttl > cache.negative_max_ttl {
        return Err(Error::Config("minimum TTL is greater than maximum TTL".to_owned()));
    }
    if cache.positive_max_ttl > MAX_CACHE_TTL || cache.negative_max_ttl > MAX_CACHE_TTL {
        return Err(Error::Config(format!(
            "cache TTLs must not exceed {} seconds",
            MAX_CACHE_TTL.as_secs()
        )));
    }
    Ok(())
}

fn normalize_config(mut config: ResolverConfig, mut options: ResolverOptions) -> (ResolverConfig, ResolverOptions) {
    config.name_servers.truncate(MAX_NAME_SERVERS);
    config.search.truncate(MAX_SEARCH_DOMAINS);
    config.search.iter_mut().for_each(|domain| {
        *domain = domain.trim_end_matches('.').to_ascii_lowercase();
    });
    config.search.retain(|domain| !domain.is_empty());

    options.attempts = options.attempts.clamp(1, 10);
    options.ndots = options.ndots.min(15);
    options.max_inflight = options.max_inflight.clamp(1, MAX_INFLIGHT);
    if options.timeout.is_zero() {
        options.timeout = Duration::from_millis(1);
    } else if options.timeout > MAX_TIMEOUT {
        options.timeout = MAX_TIMEOUT;
    }
    options.total_timeout = options.total_timeout.map(|total| {
        if total.is_zero() {
            Duration::from_millis(1)
        } else {
            total.min(MAX_TOTAL_TIMEOUT)
        }
    });

    let cache = &mut options.cache;
    cache.capacity = cache.capacity.min(MAX_CACHE_CAPACITY);
    cache.max_entry_bytes = cache.max_entry_bytes.min(MAX_CACHE_ENTRY_BYTES);
    cache.positive_max_ttl = cache.positive_max_ttl.min(MAX_CACHE_TTL);
    cache.negative_max_ttl = cache.negative_max_ttl.min(MAX_CACHE_TTL);
    cache.positive_min_ttl = cache.positive_min_ttl.min(cache.positive_max_ttl);
    cache.negative_min_ttl = cache.negative_min_ttl.min(cache.negative_max_ttl);

    (config, options)
}

fn validate_host(host: &str) -> Result<(), Error> {
    if host.is_empty() {
        return Err(Error::InvalidName {
            name: String::new(),
            reason: "name is empty".to_owned(),
        });
    }
    if host.len() > MAX_HOST_LEN {
        return Err(Error::InvalidName {
            name: error_name(host),
            reason: format!("name exceeds {MAX_HOST_LEN} bytes"),
        });
    }
    if host
        .bytes()
        .any(|byte| byte.is_ascii_control() || matches!(byte, b' ' | b'\t'))
    {
        return Err(Error::InvalidName {
            name: error_name(host),
            reason: "name contains a control or whitespace character".to_owned(),
        });
    }
    Ok(())
}

fn error_name(name: &str) -> String {
    const LIMIT: usize = 256;
    if name.chars().count() <= LIMIT {
        name.to_owned()
    } else {
        let mut short: String = name.chars().take(LIMIT).collect();
        short.push('…');
        short
    }
}

async fn with_deadline<F, T>(total: Option<Duration>, future: F) -> Result<T, Error>
where
    F: Future<Output = Result<T, Error>>,
{
    match total {
        Some(total) => timeout(total, future).await.map_err(|_| Error::Timeout)?,
        None => future.await,
    }
}

fn collect_result(
    result: Result<Lookup, Error>,
    record_type: RecordType,
    addresses: &mut Vec<IpAddr>,
    last_error: &mut Option<Error>,
) {
    match result {
        Ok(lookup) => {
            addresses_for_into(&lookup.message, &lookup.final_name, record_type, addresses);
        }
        Err(Error::NoRecords {
            ..
        }) => {}
        Err(error) => *last_error = Some(error),
    }
}

fn filter_strategy(addresses: &mut SmallVec<IpAddr, 8>, strategy: IpStrategy) {
    match strategy {
        IpStrategy::Ipv4AndIpv6 => {}
        IpStrategy::Ipv4Only => {
            addresses.retain(IpAddr::is_ipv4);
        }
        IpStrategy::Ipv6Only => {
            addresses.retain(IpAddr::is_ipv6);
        }
    }
}

fn is_localhost(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host
            .rsplit_once('.')
            .is_some_and(|(_, last)| last.eq_ignore_ascii_case("localhost"))
}

fn local_addresses(strategy: IpStrategy) -> Vec<IpAddr> {
    let mut addresses = Vec::with_capacity(2);
    if strategy != IpStrategy::Ipv6Only {
        addresses.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    if strategy != IpStrategy::Ipv4Only {
        addresses.push(IpAddr::V6(Ipv6Addr::LOCALHOST));
    }
    addresses
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;
    use crate::config::CacheConfig;

    #[test]
    fn candidate_order_uses_ndots() {
        let resolver = Resolver::new(ResolverConfig {
            search: vec!["example.test".to_owned()],
            name_servers: vec![NameServer::udp(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53)))],
        });

        let settings = resolver.snapshot_settings();
        let names = candidates("www", &settings.config, &settings.options).unwrap();
        assert_eq!(names[0].to_utf8(), "www.example.test.");
        assert_eq!(names[1].to_utf8(), "www.");

        let names = candidates("www.example.com", &settings.config, &settings.options).unwrap();
        assert_eq!(names[0].to_utf8(), "www.example.com.");
    }

    #[test]
    fn rooted_names_are_not_searched() {
        let resolver = Resolver::new(ResolverConfig {
            search: vec!["example.test".to_owned()],
            name_servers: Vec::new(),
        });
        let settings = resolver.snapshot_settings();
        let names = candidates("www.example.com.", &settings.config, &settings.options).unwrap();
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].to_utf8(), "www.example.com.");
    }

    #[test]
    fn search_and_candidates_are_capped() {
        let config = ResolverConfig {
            search: (0..20).map(|i| format!("s{i}.test")).collect(),
            name_servers: Vec::new(),
        };
        let options = ResolverOptions::default();
        let (config, options) = normalize_config(config, options);
        assert_eq!(config.search.len(), MAX_SEARCH_DOMAINS);
        let names = candidates("host", &config, &options).unwrap();
        assert!(names.len() <= MAX_CANDIDATES);
    }

    #[test]
    fn huge_hosts_are_rejected() {
        let resolver = Resolver::new(ResolverConfig::default());
        let host = "a".repeat(MAX_HOST_LEN + 1);
        let settings = resolver.snapshot_settings();
        assert!(matches!(
            candidates(&host, &settings.config, &settings.options),
            Err(Error::InvalidName { .. })
        ));
    }

    #[test]
    fn is_localhost_is_allocation_free_and_case_insensitive() {
        assert!(is_localhost("localhost"));
        assert!(is_localhost("LocalHost."));
        assert!(is_localhost("foo.localhost"));
        assert!(!is_localhost("foo.localhost.example"));
    }

    #[test]
    fn invalid_options_are_reported_by_try_with_options() {
        let options = ResolverOptions {
            attempts: 0,
            ..ResolverOptions::default()
        };
        assert!(matches!(
            Resolver::try_with_options(ResolverConfig::default(), options),
            Err(Error::Config(_))
        ));
    }

    #[test]
    fn max_inflight_is_validated_and_normalized() {
        let options = ResolverOptions {
            max_inflight: 0,
            ..ResolverOptions::default()
        };
        assert!(matches!(
            Resolver::try_with_options(ResolverConfig::default(), options),
            Err(Error::Config(_))
        ));
        let options = ResolverOptions {
            max_inflight: usize::MAX,
            ..ResolverOptions::default()
        };
        let (_config, options) = normalize_config(ResolverConfig::default(), options);
        assert_eq!(options.max_inflight, MAX_INFLIGHT);
    }

    #[test]
    fn extreme_options_are_normalized() {
        let options = ResolverOptions {
            attempts: usize::MAX,
            timeout: Duration::MAX,
            cache: CacheConfig {
                positive_min_ttl: Duration::MAX,
                positive_max_ttl: Duration::MAX,
                ..CacheConfig::default()
            },
            ..ResolverOptions::default()
        };
        let (_config, options) = normalize_config(ResolverConfig::default(), options);
        assert_eq!(options.attempts, 10);
        assert_eq!(options.timeout, MAX_TIMEOUT);
        assert_eq!(options.cache.positive_max_ttl, MAX_CACHE_TTL);
    }

    #[test]
    fn failed_servers_are_temporarily_skipped() {
        let config = ResolverConfig::new(vec![
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53))),
            NameServer::udp(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 54))),
        ]);
        let resolver = Resolver::new(config);
        let settings = resolver.snapshot_settings();
        let first = &settings.config.name_servers[0];
        resolver.mark_unhealthy(first.socket_addr());
        assert!(!resolver.available(first, Instant::now()));
        assert_eq!(resolver.eligible_servers(&settings.config.name_servers).len(), 1);

        resolver.mark_healthy(first.socket_addr());
        assert!(resolver.available(first, Instant::now()));
        assert_eq!(resolver.eligible_servers(&settings.config.name_servers).len(), 2);
    }

    #[test]
    fn error_names_are_truncated() {
        let name = "a".repeat(1_000_000);
        let error = error_name(&name);
        assert!(error.chars().count() <= 257);
    }
}
