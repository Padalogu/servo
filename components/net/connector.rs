/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::collections::VecDeque;
use std::collections::hash_map::HashMap;
use std::convert::TryFrom;
use std::error::Error;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::{fmt, io};

use futures::task::{Context, Poll};
use futures::{Future, TryFutureExt};
use http::uri::{Authority, Uri as Destination};
use http_body_util::combinators::BoxBody;
use hyper::body::Bytes;
use hyper::rt::Executor;
use hyper_rustls::{HttpsConnector as HyperRustlsHttpsConnector, MaybeHttpsStream};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use hyper_util::client::legacy::connect::proxy::Tunnel;
use hyper_util::client::legacy::connect::{
    Connected, Connection, HttpConnector as HyperHttpConnector,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use log::warn;
use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHashSet};
use rustls::client::danger::ServerCertVerifier;
use rustls::client::{ClientConnection, EchStatus};
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::{CipherSuite, ClientConfig, NamedGroup, ProtocolVersion};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use servo_config::pref;
use tokio::net::TcpStream;
use tower::Service;

use crate::async_runtime::spawn_task;
use crate::hosts::replace_host;

pub const BUF_SIZE: usize = 32768;

/// ALPN identifier for HTTP/2 (RFC 7540 §3.1).
pub const ALPN_H2: &str = "h2";

const DNS_CACHE_TTL: Duration = Duration::from_secs(60);
const DNS_CACHE_MAX_ENTRIES: usize = 512;

/// Speculative preconnect guardrails:
/// - `<= 4` handshakes started per second
/// - `<= 6` concurrent TCP/TLS handshakes in flight
/// - `30 s` idle TTL for unused preconnected sockets
/// - `<= 16` warm preconnected origins cached at once
const PRECONNECT_MAX_PER_SEC: usize = 4;
const PRECONNECT_RATE_WINDOW: Duration = Duration::from_secs(1);
const PRECONNECT_MAX_CONCURRENT: usize = 6;
const PRECONNECT_IDLE_TTL: Duration = Duration::from_secs(30);
const PRECONNECT_MAX_ORIGINS: usize = 16;
const PRECONNECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Marker embedded in `io::Error` messages when CNAME uncloaking blocks a host,
/// allowing `http_loader` to classify the failure as `NetworkError::BlockedByFilter`.
pub(crate) const CNAME_BLOCKED_ERROR_MARKER: &str = "blocked-by-netfilter-cname";

/// Callback invoked when a DNS lookup resolves to a canonical host (CNAME) distinct from
/// the requested host. Returning `true` cancels the connection before TCP/TLS handshake.
pub type CnameBlockFilter = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

#[derive(Clone)]
enum DnsCacheEntry {
    Resolved(Vec<SocketAddr>),
    CnameBlocked,
}

static DNS_CACHE: LazyLock<Mutex<FxHashMap<String, (DnsCacheEntry, Instant)>>> =
    LazyLock::new(|| Mutex::new(FxHashMap::default()));

static ACTIVE_TLS_OVERRIDE_HOSTS: LazyLock<Mutex<FxHashSet<String>>> =
    LazyLock::new(|| Mutex::new(FxHashSet::default()));

fn canonical_server_name(server_name: &ServerName<'_>) -> String {
    match server_name {
        ServerName::DnsName(dns) => dns
            .as_ref()
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase(),
        ServerName::IpAddress(ip) => IpAddr::from(*ip).to_string(),
        _ => format!("{server_name:?}").to_ascii_lowercase(),
    }
}

fn canonical_host_str(host: &str) -> Option<String> {
    let trimmed = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    let server_name = ServerName::try_from(trimmed).ok()?;
    Some(canonical_server_name(&server_name))
}

/// Returns `true` if `host` currently has an active TLS certificate verification override
/// (e.g. granted via `chrome:allowcert`).
pub fn has_tls_certificate_override(host: &str) -> bool {
    let Some(canonical) = canonical_host_str(host) else {
        return false;
    };
    ACTIVE_TLS_OVERRIDE_HOSTS.lock().contains(&canonical)
}

/// Clears the global index of hosts with active TLS certificate verification overrides.
pub fn clear_tls_certificate_overrides() {
    ACTIVE_TLS_OVERRIDE_HOSTS.lock().clear();
}

static CNAME_BLOCK_FILTER_ENABLED: AtomicBool = AtomicBool::new(false);
static CNAME_BLOCK_FILTER: RwLock<Option<CnameBlockFilter>> = RwLock::new(None);
static CNAME_TEST_OVERRIDES: LazyLock<RwLock<FxHashMap<String, String>>> = LazyLock::new(|| {
    let mut map = FxHashMap::default();
    if let Ok(raw) = std::env::var("ROVELO_CNAME_TEST_MAP") {
        for pair in raw.split(',') {
            if let Some((orig, canon)) = pair.split_once('=') {
                let orig = orig.trim().trim_end_matches('.').to_ascii_lowercase();
                let canon = canon.trim().trim_end_matches('.').to_ascii_lowercase();
                if !orig.is_empty() && !canon.is_empty() {
                    map.insert(orig, canon);
                }
            }
        }
    }
    RwLock::new(map)
});

/// Registers or clears the CNAME uncloaking filter callback and invalidates the DNS cache.
pub fn set_cname_block_filter(filter: Option<CnameBlockFilter>) {
    let mut guard = CNAME_BLOCK_FILTER
        .write()
        .unwrap_or_else(|e| e.into_inner());
    CNAME_BLOCK_FILTER_ENABLED.store(filter.is_some(), Ordering::Release);
    *guard = filter;
    drop(guard);
    clear_dns_cache();
}

/// Registers deterministic offline `(original_host, canonical_host)` overrides for testing
/// CNAME uncloaking without external DNS, and invalidates the DNS cache.
pub fn set_cname_test_overrides(overrides: Vec<(String, String)>) {
    let mut guard = CNAME_TEST_OVERRIDES
        .write()
        .unwrap_or_else(|e| e.into_inner());
    guard.clear();
    for (orig, canon) in overrides {
        let orig = orig.trim().trim_end_matches('.').to_ascii_lowercase();
        let canon = canon.trim().trim_end_matches('.').to_ascii_lowercase();
        if !orig.is_empty() && !canon.is_empty() {
            guard.insert(orig, canon);
        }
    }
    drop(guard);
    clear_dns_cache();
}

/// Clears all positive and negative (CNAME-blocked) entries from the DNS cache.
pub fn clear_dns_cache() {
    DNS_CACHE.lock().clear();
}

fn cname_blocked_io_error(original_host: &str, canonical_host: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{CNAME_BLOCKED_ERROR_MARKER}: {original_host} -> {canonical_host}"),
    )
}

fn should_block_cname(original_host: &str, canonical_host: &str) -> bool {
    if canonical_host.is_empty() || canonical_host.eq_ignore_ascii_case(original_host) {
        return false;
    }
    if !CNAME_BLOCK_FILTER_ENABLED.load(Ordering::Acquire) {
        return false;
    }
    let filter = CNAME_BLOCK_FILTER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    filter.is_some_and(|f| f(original_host, canonical_host))
}

fn lookup_cname_test_override(host_lower: &str) -> Option<String> {
    CNAME_TEST_OVERRIDES
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(host_lower)
        .cloned()
}

fn insert_dns_cache_entry(host: String, entry: DnsCacheEntry) {
    let inserted_at = Instant::now();
    let mut cache = DNS_CACHE.lock();
    cache.retain(|_, (_, ts)| inserted_at.duration_since(*ts) < DNS_CACHE_TTL);
    if cache.len() >= DNS_CACHE_MAX_ENTRIES && !cache.contains_key(&host) {
        if let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, (_, ts))| *ts)
            .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest_key);
        }
    }
    cache.insert(host, (entry, inserted_at));
}

#[cfg(unix)]
#[expect(unsafe_code)]
fn resolve_with_canonname_blocking(host: &str) -> io::Result<(Vec<SocketAddr>, Option<String>)> {
    use std::ffi::{CStr, CString};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};
    use std::ptr;

    let c_host = CString::new(host)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "host contains interior NUL"))?;
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = libc::AF_UNSPEC;
    hints.ai_socktype = libc::SOCK_STREAM;
    hints.ai_flags = libc::AI_CANONNAME;

    let mut res: *mut libc::addrinfo = ptr::null_mut();
    let rc = unsafe { libc::getaddrinfo(c_host.as_ptr(), ptr::null(), &hints, &mut res) };
    if rc != 0 {
        let msg = unsafe {
            let err_ptr = libc::gai_strerror(rc);
            if err_ptr.is_null() {
                format!("getaddrinfo failed with code {rc}")
            } else {
                CStr::from_ptr(err_ptr).to_string_lossy().into_owned()
            }
        };
        return Err(io::Error::other(msg));
    }

    struct AddrInfoGuard(*mut libc::addrinfo);
    impl Drop for AddrInfoGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { libc::freeaddrinfo(self.0) };
            }
        }
    }
    let _guard = AddrInfoGuard(res);

    let mut canonical: Option<String> = None;
    let mut addrs: Vec<SocketAddr> = Vec::new();
    let mut cur = res;
    while !cur.is_null() {
        let ai = unsafe { &*cur };
        if canonical.is_none() && !ai.ai_canonname.is_null() {
            let raw = unsafe { CStr::from_ptr(ai.ai_canonname) }.to_string_lossy();
            let trimmed = raw.trim().trim_end_matches('.');
            if !trimmed.is_empty() {
                canonical = Some(trimmed.to_ascii_lowercase());
            }
        }
        if !ai.ai_addr.is_null() {
            match ai.ai_family {
                libc::AF_INET
                    if ai.ai_addrlen as usize >= std::mem::size_of::<libc::sockaddr_in>() =>
                {
                    let sin = unsafe { &*(ai.ai_addr as *const libc::sockaddr_in) };
                    let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                    let port = u16::from_be(sin.sin_port);
                    addrs.push(SocketAddr::V4(SocketAddrV4::new(ip, port)));
                },
                libc::AF_INET6
                    if ai.ai_addrlen as usize >= std::mem::size_of::<libc::sockaddr_in6>() =>
                {
                    let sin6 = unsafe { &*(ai.ai_addr as *const libc::sockaddr_in6) };
                    let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                    let port = u16::from_be(sin6.sin6_port);
                    addrs.push(SocketAddr::V6(SocketAddrV6::new(
                        ip,
                        port,
                        sin6.sin6_flowinfo,
                        sin6.sin6_scope_id,
                    )));
                },
                _ => {},
            }
        }
        cur = ai.ai_next;
    }

    Ok((addrs, canonical))
}

async fn resolve_host_with_cname_check(
    host_key: String,
    name: Name,
    cache_in_global_dns: bool,
) -> io::Result<Vec<SocketAddr>> {
    let trimmed = host_key.trim_start_matches('[').trim_end_matches(']');
    let is_ip_literal = trimmed.parse::<IpAddr>().is_ok();
    let cname_enabled = !is_ip_literal && CNAME_BLOCK_FILTER_ENABLED.load(Ordering::Acquire);

    if cname_enabled {
        let host_lower = trimmed.trim_end_matches('.').to_ascii_lowercase();
        if let Some(override_cname) = lookup_cname_test_override(&host_lower) &&
            should_block_cname(&host_lower, &override_cname)
        {
            if cache_in_global_dns {
                insert_dns_cache_entry(host_key, DnsCacheEntry::CnameBlocked);
            }
            return Err(cname_blocked_io_error(&host_lower, &override_cname));
        }

        #[cfg(unix)]
        {
            let query_host = host_lower.clone();
            let (addrs, canonical) = tokio::task::spawn_blocking(move || {
                resolve_with_canonname_blocking(&query_host)
            })
            .await
            .map_err(|err| io::Error::other(format!("DNS resolver task failed: {err}")))??;

            if let Some(ref cname) = canonical &&
                should_block_cname(&host_lower, cname)
            {
                if cache_in_global_dns {
                    insert_dns_cache_entry(host_key, DnsCacheEntry::CnameBlocked);
                }
                return Err(cname_blocked_io_error(&host_lower, cname));
            }
            if cache_in_global_dns && !addrs.is_empty() {
                insert_dns_cache_entry(host_key, DnsCacheEntry::Resolved(addrs.clone()));
            }
            return Ok(addrs);
        }
    }

    let mut gai = GaiResolver::new();
    let resolved = gai.call(name).await?;
    let addrs: Vec<SocketAddr> = resolved.collect();
    if cache_in_global_dns && !addrs.is_empty() {
        insert_dns_cache_entry(host_key, DnsCacheEntry::Resolved(addrs.clone()));
    }
    Ok(addrs)
}

#[derive(Clone)]
struct CachingDnsResolver {
    /// When `false` (private browsing HTTP state), never read from or populate the global
    /// `DNS_CACHE`, preventing cross-context hostname leakage while still running CNAME checks.
    use_global_cache: bool,
}

impl Default for CachingDnsResolver {
    fn default() -> Self {
        Self {
            use_global_cache: true,
        }
    }
}

impl CachingDnsResolver {
    fn private() -> Self {
        Self {
            use_global_cache: false,
        }
    }
}

impl Service<Name> for CachingDnsResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future =
        Pin<Box<dyn Future<Output = Result<std::vec::IntoIter<SocketAddr>, io::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let host = name.as_str().to_owned();
        let use_global_cache = self.use_global_cache;
        if use_global_cache {
            let now = Instant::now();
            let mut cache = DNS_CACHE.lock();
            if let Some((entry, inserted_at)) = cache.get(&host) {
                if now.duration_since(*inserted_at) < DNS_CACHE_TTL {
                    return match entry {
                        DnsCacheEntry::Resolved(addrs) => {
                            Box::pin(std::future::ready(Ok(addrs.clone().into_iter())))
                        },
                        DnsCacheEntry::CnameBlocked => {
                            Box::pin(std::future::ready(Err(cname_blocked_io_error(
                                &host,
                                "cached-cname",
                            ))))
                        },
                    };
                }
                cache.remove(&host);
            }
        }

        Box::pin(async move {
            let addrs = resolve_host_with_cname_check(host, name, use_global_cache).await?;
            Ok(addrs.into_iter())
        })
    }
}

/// Resolves `host` and `port` through `CachingDnsResolver` (including CNAME uncloaking),
/// returning socket addresses ready for direct `TcpStream::connect` (e.g. WebSocket).
pub(crate) async fn resolve_host_for_connect(
    host: &str,
    port: u16,
) -> io::Result<Vec<SocketAddr>> {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let name = Name::from_str(trimmed)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
    let mut resolver = CachingDnsResolver::default();
    let mut addrs: Vec<SocketAddr> = resolver.call(name).await?.collect();
    for addr in &mut addrs {
        addr.set_port(port);
    }
    Ok(addrs)
}

/// Pre-resolves and caches DNS addresses for `host` when not an IP literal or already fresh.
pub(crate) async fn warmup_dns(host: &str) {
    let host = replace_host(host);
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if trimmed.is_empty() || trimmed.parse::<IpAddr>().is_ok() {
        return;
    }
    let now = Instant::now();
    {
        let cache = DNS_CACHE.lock();
        if let Some((_, inserted_at)) = cache.get(trimmed) &&
            now.duration_since(*inserted_at) < DNS_CACHE_TTL
        {
            return;
        }
    }
    if let Ok(name) = Name::from_str(trimmed) {
        let mut resolver = CachingDnsResolver::default();
        let _ = resolver.call(name).await;
    }
}

#[derive(Clone)]
pub struct ServoHttpConnector {
    inner: HyperHttpConnector<CachingDnsResolver>,
}

impl ServoHttpConnector {
    fn with_resolver(resolver: CachingDnsResolver) -> ServoHttpConnector {
        let mut inner = HyperHttpConnector::new_with_resolver(resolver);
        inner.enforce_http(false);
        inner.set_happy_eyeballs_timeout(Some(Duration::from_millis(250)));
        inner.set_nodelay(true);
        inner.set_keepalive(Some(Duration::from_secs(60)));
        inner.set_connect_timeout(Some(Duration::from_secs(
            pref!(network_connection_timeout).max(1),
        )));
        ServoHttpConnector { inner }
    }

    fn new() -> ServoHttpConnector {
        Self::with_resolver(CachingDnsResolver::default())
    }

    fn new_private() -> ServoHttpConnector {
        Self::with_resolver(CachingDnsResolver::private())
    }
}

impl Service<Destination> for ServoHttpConnector {
    type Response = TokioIo<TcpStream>;
    type Error = ConnectionError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, ConnectionError>> + Send>>;

    fn call(&mut self, dest: Destination) -> Self::Future {
        // Perform host replacement when making the actual TCP connection.
        let mut new_dest = dest.clone();
        let mut parts = dest.into_parts();

        if let Some(auth) = parts.authority {
            let host = auth.host();
            let host = replace_host(host);

            let authority = if let Some(port) = auth.port() {
                format!("{}:{}", host, port.as_str())
            } else {
                (*host).to_string()
            };

            if let Ok(authority) = Authority::from_maybe_shared(authority) {
                parts.authority = Some(authority);
                if let Ok(dest) = Destination::from_parts(parts) {
                    new_dest = dest
                }
            }
        }

        Box::pin(
            self.inner
                .call(new_dest)
                .map_err(|error| ConnectionError::HttpError(BoxError::from(error))),
        )
    }

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Ok(()).into()
    }
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct PreconnectOriginKey {
    is_https: bool,
    host: String,
    port: u16,
}

impl PreconnectOriginKey {
    fn from_uri(uri: &Destination) -> Option<Self> {
        let scheme = uri.scheme_str()?;
        let is_https = if scheme.eq_ignore_ascii_case("https") {
            true
        } else if scheme.eq_ignore_ascii_case("http") {
            false
        } else {
            return None;
        };
        let host = uri.host()?;
        if host.is_empty() {
            return None;
        }
        let port = uri.port_u16().unwrap_or(if is_https { 443 } else { 80 });
        Some(Self {
            is_https,
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    fn from_servo_url(url: &servo_url::ServoUrl) -> Option<Self> {
        let scheme = url.scheme();
        let is_https = if scheme.eq_ignore_ascii_case("https") {
            true
        } else if scheme.eq_ignore_ascii_case("http") {
            false
        } else {
            return None;
        };
        let host = url.host_str()?;
        if host.is_empty() {
            return None;
        }
        let port = url
            .port_or_known_default()
            .unwrap_or(if is_https { 443 } else { 80 });
        Some(Self {
            is_https,
            host: host.to_ascii_lowercase(),
            port,
        })
    }

    fn to_uri(&self) -> Option<Destination> {
        let scheme = if self.is_https { "https" } else { "http" };
        let uri_str = format!("{scheme}://{}:{}/", self.host, self.port);
        uri_str.parse::<Destination>().ok()
    }
}

struct WarmPreconnectStream {
    stream: InstrumentedStream<TokioIo<TcpStream>>,
    created_at: Instant,
}

struct PreconnectPoolInner {
    ready: FxHashMap<PreconnectOriginKey, WarmPreconnectStream>,
    in_flight: FxHashSet<PreconnectOriginKey>,
    recent_attempts: VecDeque<Instant>,
}

impl Default for PreconnectPoolInner {
    fn default() -> Self {
        Self {
            ready: FxHashMap::default(),
            in_flight: FxHashSet::default(),
            recent_attempts: VecDeque::new(),
        }
    }
}

pub(crate) struct PreconnectPool {
    inner: Mutex<PreconnectPoolInner>,
    concurrency: Arc<tokio::sync::Semaphore>,
}

impl PreconnectPool {
    fn new() -> Self {
        Self {
            inner: Mutex::new(PreconnectPoolInner::default()),
            concurrency: Arc::new(tokio::sync::Semaphore::new(PRECONNECT_MAX_CONCURRENT)),
        }
    }

    fn prune_expired_locked(inner: &mut PreconnectPoolInner, now: Instant) {
        inner
            .ready
            .retain(|_, entry| now.duration_since(entry.created_at) < PRECONNECT_IDLE_TTL);
        while let Some(&front) = inner.recent_attempts.front() {
            if now.duration_since(front) >= PRECONNECT_RATE_WINDOW {
                inner.recent_attempts.pop_front();
            } else {
                break;
            }
        }
    }

    fn try_begin_preconnect(
        self: &Arc<Self>,
        key: &PreconnectOriginKey,
    ) -> Option<(tokio::sync::OwnedSemaphorePermit, PreconnectInFlightGuard)> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired_locked(&mut inner, now);
        if inner.ready.contains_key(key) || inner.in_flight.contains(key) {
            return None;
        }
        if inner.recent_attempts.len() >= PRECONNECT_MAX_PER_SEC {
            return None;
        }
        let permit = self.concurrency.clone().try_acquire_owned().ok()?;
        inner.recent_attempts.push_back(now);
        inner.in_flight.insert(key.clone());
        let guard = PreconnectInFlightGuard {
            pool: Arc::clone(self),
            key: key.clone(),
        };
        Some((permit, guard))
    }

    fn insert_warm(
        &self,
        key: PreconnectOriginKey,
        stream: InstrumentedStream<TokioIo<TcpStream>>,
    ) {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired_locked(&mut inner, now);
        if inner.ready.len() >= PRECONNECT_MAX_ORIGINS && !inner.ready.contains_key(&key) {
            if let Some(oldest_key) = inner
                .ready
                .iter()
                .min_by_key(|(_, entry)| entry.created_at)
                .map(|(k, _)| k.clone())
            {
                inner.ready.remove(&oldest_key);
            }
        }
        inner.ready.insert(
            key,
            WarmPreconnectStream {
                stream,
                created_at: now,
            },
        );
    }

    fn take_warm(&self, key: &PreconnectOriginKey) -> Option<InstrumentedStream<TokioIo<TcpStream>>> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        let entry = inner.ready.remove(key)?;
        if now.duration_since(entry.created_at) < PRECONNECT_IDLE_TTL {
            Some(entry.stream)
        } else {
            None
        }
    }
}

struct PreconnectInFlightGuard {
    pool: Arc<PreconnectPool>,
    key: PreconnectOriginKey,
}

impl Drop for PreconnectInFlightGuard {
    fn drop(&mut self) {
        self.pool.inner.lock().in_flight.remove(&self.key);
    }
}

/// Public-context handle for speculative DNS + TCP + TLS 1.3 preconnect.
///
/// Shares the exact same `TlsConfig` (and rustls session ticket cache), `ProxyConnector`,
/// `CachingDnsResolver` (CNAME uncloaking), and `PreconnectPool` as the public `ServoClient`.
/// Never sends cookies or HTTP requests, and is never instantiated for private browsing.
#[derive(Clone)]
pub(crate) struct PreconnectHandle {
    connector: HyperRustlsHttpsConnector<ProxyConnector>,
    pool: Arc<PreconnectPool>,
}

impl PreconnectHandle {
    /// Performs DNS warmup (`preconnect == false`) or full speculative DNS + TCP + TLS 1.3
    /// preconnect (`preconnect == true`) for `url`.
    pub(crate) async fn warmup_origin(&self, url: &servo_url::ServoUrl, preconnect: bool) {
        let Some(key) = PreconnectOriginKey::from_servo_url(url) else {
            return;
        };
        if !preconnect {
            warmup_dns(&key.host).await;
            return;
        }
        let Some(uri) = key.to_uri() else {
            return;
        };
        let Some((_permit, _in_flight_guard)) = self.pool.try_begin_preconnect(&key) else {
            // Even when rate-limited or already preconnecting, ensure DNS is warm if cheap.
            warmup_dns(&key.host).await;
            return;
        };
        let mut connector = self.connector.clone();
        if let Ok(Ok(stream)) =
            tokio::time::timeout(PRECONNECT_CONNECT_TIMEOUT, connector.call(uri)).await
        {
            let instrumented = InstrumentedStream::from_maybe_https_stream(stream);
            self.pool.insert_warm(key, instrumented);
        }
    }
}

#[derive(Clone)]
pub struct InstrumentedConnector<T> {
    inner: HyperRustlsHttpsConnector<T>,
    preconnect_pool: Option<Arc<PreconnectPool>>,
}

impl<T> InstrumentedConnector<T> {
    fn new(inner: HyperRustlsHttpsConnector<T>) -> Self {
        Self {
            inner,
            preconnect_pool: None,
        }
    }

    fn with_preconnect_pool(
        inner: HyperRustlsHttpsConnector<T>,
        pool: Arc<PreconnectPool>,
    ) -> Self {
        Self {
            inner,
            preconnect_pool: Some(pool),
        }
    }
}

impl<T> From<HyperRustlsHttpsConnector<T>> for InstrumentedConnector<T> {
    fn from(inner: HyperRustlsHttpsConnector<T>) -> Self {
        Self::new(inner)
    }
}

pub struct InstrumentedStream<T> {
    inner: MaybeHttpsStream<T>,
    tls_info: RefCell<Option<TlsHandshakeInfo>>,
}

impl<T: Unpin> Unpin for InstrumentedStream<T> {}

impl<T> fmt::Debug for InstrumentedStream<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstrumentedStream")
            .field("tls_info", &self.tls_info)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct TlsHandshakeInfo {
    pub protocol_version: Option<ProtocolVersion>,
    pub cipher_suite: Option<CipherSuite>,
    pub kea_group_name: Option<NamedGroup>,
    pub signature_scheme_name: Option<String>,
    pub alpn_protocol: Option<String>,
    pub certificate_chain_der: Vec<Vec<u8>>,
    pub used_ech: bool,
}

impl TlsHandshakeInfo {
    fn from_connection(conn: &ClientConnection) -> Self {
        let protocol_version = conn.protocol_version();
        let cipher_suite = conn.negotiated_cipher_suite().map(|suite| suite.suite());
        let kea_group_name = conn
            .negotiated_key_exchange_group()
            .map(|group| group.name());
        let certificate_chain_der = conn
            .peer_certificates()
            .map(|certs| certs.iter().map(|cert| cert.as_ref().to_vec()).collect())
            .unwrap_or_default();
        let alpn_protocol = conn
            .alpn_protocol()
            .map(|proto| String::from_utf8_lossy(proto).into_owned());
        let used_ech = matches!(conn.ech_status(), EchStatus::Accepted);

        Self {
            protocol_version,
            cipher_suite,
            kea_group_name,
            signature_scheme_name: None,
            alpn_protocol,
            certificate_chain_der,
            used_ech,
        }
    }
}

impl<T> InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn from_maybe_https_stream(stream: MaybeHttpsStream<T>) -> Self {
        match stream {
            MaybeHttpsStream::Http(inner) => Self {
                inner: MaybeHttpsStream::Http(inner),
                tls_info: RefCell::new(None),
            },
            MaybeHttpsStream::Https(tls_stream) => {
                let (_tcp, tls) = tls_stream.inner().get_ref();
                let tls_info = TlsHandshakeInfo::from_connection(tls);

                Self {
                    inner: MaybeHttpsStream::Https(tls_stream),
                    tls_info: RefCell::new(Some(tls_info)),
                }
            },
        }
    }
}

impl<T> Connection for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn connected(&self) -> Connected {
        let connected = match &self.inner {
            MaybeHttpsStream::Http(stream) => stream.connected(),
            MaybeHttpsStream::Https(stream) => {
                let (tcp, tls) = stream.inner().get_ref();
                if tls.alpn_protocol() == Some(ALPN_H2.as_bytes()) {
                    tcp.inner().connected().negotiated_h2()
                } else {
                    tcp.inner().connected()
                }
            },
        };
        if let Some(info) = self.tls_info.borrow_mut().take() {
            connected.extra(info)
        } else {
            connected
        }
    }
}

impl<T> hyper::rt::Read for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<T> hyper::rt::Write for InstrumentedStream<T>
where
    T: Connection + hyper::rt::Read + hyper::rt::Write + Unpin,
{
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<Result<usize, io::Error>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
}

impl<T> Service<Destination> for InstrumentedConnector<T>
where
    T: Service<Destination, Response = TokioIo<TcpStream>>,
    T::Future: Send + 'static,
    T::Error: Into<BoxError>,
{
    type Response = InstrumentedStream<TokioIo<TcpStream>>;
    type Error = BoxError;
    type Future = std::pin::Pin<
        Box<dyn Future<Output = Result<InstrumentedStream<TokioIo<TcpStream>>, BoxError>> + Send>,
    >;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, dst: Destination) -> Self::Future {
        if let Some(ref pool) = self.preconnect_pool &&
            let Some(key) = PreconnectOriginKey::from_uri(&dst) &&
            let Some(warm_stream) = pool.take_warm(&key)
        {
            return Box::pin(std::future::ready(Ok(warm_stream)));
        }
        let future = self.inner.call(dst);
        Box::pin(async move {
            let stream = future.await.map_err(|error| -> BoxError { error })?;
            Ok(InstrumentedStream::from_maybe_https_stream(stream))
        })
    }
}

pub type Connector = InstrumentedConnector<ServoHttpConnector>;
pub type TlsConfig = ClientConfig;

#[derive(Clone, Debug, Default)]
struct CertificateErrorOverrideManagerInternal {
    /// A mapping of certificates and their hosts, which have seen certificate errors.
    /// This is used to later create an override in this [CertificateErrorOverrideManager].
    certificates_failing_to_verify: HashMap<ServerName<'static>, CertificateDer<'static>>,
    /// Host-bound certificate overrides `(canonical_server_name, certificate)` that should
    /// be accepted despite verification errors ONLY when connecting to that exact server name.
    overrides: Vec<(String, CertificateDer<'static>)>,
}

/// This data structure is used to track certificate verification errors and overrides.
/// It tracks:
///  - A list of [Certificate]s with verification errors mapped by their [ServerName]
///  - A list of host-bound `(canonical_server_name, Certificate)` pairs for which to ignore
///    verification errors.
#[derive(Clone, Debug, Default)]
pub struct CertificateErrorOverrideManager(Arc<Mutex<CertificateErrorOverrideManagerInternal>>);

impl CertificateErrorOverrideManager {
    pub fn new() -> Self {
        Self(Default::default())
    }

    /// Add a certificate override strictly bound to `host` (canonicalized `ServerName`).
    /// Returns `false` if `host` is empty or cannot be parsed as a valid TLS `ServerName`.
    pub fn add_override(&self, host: &str, certificate: &CertificateDer<'static>) -> bool {
        let Some(canonical) = canonical_host_str(host) else {
            warn!("Refusing TLS certificate override for invalid host: {host:?}");
            return false;
        };
        let mut inner = self.0.lock();
        if !inner
            .overrides
            .iter()
            .any(|(existing_host, existing_cert)| {
                existing_host == &canonical && existing_cert == certificate
            })
        {
            inner.overrides.push((canonical.clone(), certificate.clone()));
        }
        ACTIVE_TLS_OVERRIDE_HOSTS.lock().insert(canonical);
        true
    }

    /// Returns `true` if this manager has an active certificate override bound to `host`.
    pub fn has_override_for_host(&self, host: &str) -> bool {
        let Some(canonical) = canonical_host_str(host) else {
            return false;
        };
        self.0
            .lock()
            .overrides
            .iter()
            .any(|(existing_host, _)| existing_host == &canonical)
    }

    /// Given the a string representation of a sever host name, remove information about
    /// a [Certificate] with verification errors. If a certificate with
    /// verification errors was found, return it, otherwise None.
    pub(crate) fn remove_certificate_failing_verification(
        &self,
        host: &str,
    ) -> Option<CertificateDer<'static>> {
        let server_name = match ServerName::try_from(host) {
            Ok(name) => name.to_owned(),
            Err(error) => {
                warn!("Could not convert host string into RustTLS ServerName: {error:?}");
                return None;
            },
        };
        self.0
            .lock()
            .certificates_failing_to_verify
            .remove(&server_name)
    }
}

#[derive(Clone, Debug, Default)]
pub enum CACertificates<'de> {
    #[default]
    Default,
    Override(Vec<CertificateDer<'de>>),
}

/// Create a [TlsConfig] to use for managing a HTTP connection. This currently creates
/// a rustls [ClientConfig].
///
/// FIXME: The `ignore_certificate_errors` argument ignores all certificate errors. This
/// is used when running the WPT tests, because rustls currently rejects the WPT certificiate.
/// See <https://github.com/servo/servo/issues/30080>
#[servo_tracing::instrument(skip_all)]
pub fn create_tls_config(
    ca_certificates: CACertificates<'static>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
) -> TlsConfig {
    let verifier = CertificateVerificationOverrideVerifier::new(
        ca_certificates,
        ignore_certificate_errors,
        override_manager,
    );
    // TODO: After <https://github.com/rustls/rustls-platform-verifier/pull/204> is merged,
    // `dangerous` can be removed.
    rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth()
}

#[derive(Clone)]
pub(crate) struct TokioExecutor {}

impl<F> Executor<F> for TokioExecutor
where
    F: Future<Output = ()> + 'static + std::marker::Send,
{
    fn execute(&self, fut: F) {
        spawn_task(fut);
    }
}

static CRYPTO_PROVIDER_CACHE: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    CryptoProvider::get_default()
        .cloned()
        // The embedder should have initialized the default crypto provider before
        // initializing servo, so this should never fail.
        .unwrap_or_else(|| {
            warn!("Default crypto provider not initialized before first access in connector.");
            Arc::new(aws_lc_rs::default_provider())
        })
});

/// A cache for the default rustls platform verifier.
///
/// Instantiating a new verifier can be expensive, since it can read through all certificates:
/// <https://github.com/rustls/rustls-platform-verifier/blob/996b1c903491641b17b3c9afb65d1352f6fc6b76/rustls-platform-verifier/src/verification/others.rs#L92>
static RUSTLS_PLATFORM_VERIFIER_CACHE: LazyLock<Arc<rustls_platform_verifier::Verifier>> =
    LazyLock::new(|| {
        Arc::new(
            rustls_platform_verifier::Verifier::new(CRYPTO_PROVIDER_CACHE.clone())
                .expect("Could not initialize platform certificate verifier"),
        )
    });

/// Prewarm the TLS stack to speed up the first connection
///
/// Currently, this force-seeds the crypto provider (from aws_lc_rs),
/// which on my system takes around 30-50ms according to samply, spent in
/// `tree_jitter_initialize_once`. If we don't call this function, then
/// the initialization will happen much later, on a tokio runtime thread.
/// The returned handle must be joined when servo exits, since aws-lc will abort
/// if the seed happens after it's destructors ran, which can happen in fast runs.
#[inline]
pub fn prewarm_tls() -> Option<JoinHandle<()>> {
    #[servo_tracing::instrument]
    fn prewarm_tls_impl() {
        let mut sink = [0u8; 32];
        // The first access can be slow, if the provider needs to gather entropy.
        let _ = CRYPTO_PROVIDER_CACHE.secure_random.fill(&mut sink);
        // Note: We don't need to explicitly force initialize RUSTLS_PLATFORM_VERIFIER_CACHE,
        // since the resource manager thread will do that during startup.
    }

    match std::thread::Builder::new()
        .name("Net-TLS-prewarm".into())
        .spawn(prewarm_tls_impl)
    {
        Ok(handle) => Some(handle),
        Err(error) => {
            warn!("Failed to spawn thread to prewarm TLS: {error:?}");
            None
        },
    }
}

#[derive(Debug)]
struct CertificateVerificationOverrideVerifier {
    main_verifier: Arc<dyn ServerCertVerifier>,
    ignore_certificate_errors: bool,
    override_manager: CertificateErrorOverrideManager,
}

impl CertificateVerificationOverrideVerifier {
    fn new(
        ca_certficates: CACertificates<'static>,
        ignore_certificate_errors: bool,
        override_manager: CertificateErrorOverrideManager,
    ) -> Self {
        // From <https://github.com/rustls/rustls-platform-verifier/blob/main/README.md>:
        // > Some manual setup is required, outside of cargo, to use this crate on
        // > Android. In order to use Android's certificate verifier, the crate needs to
        // > call into the JVM. A small Kotlin component must be included in your app's
        // > build to support rustls-platform-verifier.
        //
        // Since we cannot count on embedders to do this setup, just stick with webpki roots
        // on Android.
        let use_webpki_roots = cfg!(target_os = "android") || pref!(network_use_webpki_roots);
        let main_verifier = if !use_webpki_roots {
            let verifier = match ca_certficates {
                CACertificates::Default => RUSTLS_PLATFORM_VERIFIER_CACHE.clone(),
                // Android doesn't support `Verifier::new_with_extra_roots`, but currently Android
                // never uses the platform verifier at all.
                CACertificates::Override(_certificates) => {
                    #[cfg(target_os = "android")]
                    unreachable!("Android should always use the WebPKI verifier.");
                    #[cfg(not(target_os = "android"))]
                    {
                        let verifier = rustls_platform_verifier::Verifier::new_with_extra_roots(
                            _certificates,
                            CRYPTO_PROVIDER_CACHE.clone(),
                        )
                        .expect("Could not initialize platform certificate verifier");
                        Arc::new(verifier)
                    }
                },
            };
            verifier as Arc<dyn ServerCertVerifier>
        } else {
            let mut root_store =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            match ca_certficates {
                CACertificates::Default => {},
                CACertificates::Override(certificates) => {
                    for certificate in certificates {
                        if root_store.add(certificate).is_err() {
                            log::error!("Could not add an override certificate.");
                        }
                    }
                },
            }
            rustls::client::WebPkiServerVerifier::builder(root_store.into())
                .build()
                .expect("Could not initialize platform certificate verifier.")
                as Arc<dyn ServerCertVerifier>
        };

        Self {
            main_verifier,
            ignore_certificate_errors,
            override_manager,
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for CertificateVerificationOverrideVerifier {
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.main_verifier
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.main_verifier
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.main_verifier.supported_verify_schemes()
    }

    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let error = match self.main_verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };

        if self.ignore_certificate_errors {
            warn!("Ignoring certficate error: {error:?}");
            return Ok(rustls::client::danger::ServerCertVerified::assertion());
        }

        // Accept an explicit certificate override ONLY if both the canonical `ServerName`
        // AND the leaf certificate DER match (HIGH-13: prevents cross-host cert reuse).
        let canonical_name = canonical_server_name(server_name);
        for (override_host, cert_with_exception) in &*self.override_manager.0.lock().overrides {
            if *override_host == canonical_name && *end_entity == *cert_with_exception {
                return Ok(rustls::client::danger::ServerCertVerified::assertion());
            }
        }
        self.override_manager
            .0
            .lock()
            .certificates_failing_to_verify
            .insert(server_name.to_owned(), end_entity.clone().into_owned());
        Err(error)
    }
}

pub type BoxedBody = BoxBody<Bytes, hyper::Error>;

#[derive(Debug)]
/// The error type for the MaybeProxyConnector
pub enum ConnectionError {
    HttpError(BoxError),
    // It looks like currently the type is not exported.
    ProxyError(BoxError),
}

impl std::fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for ConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ConnectionError::HttpError(error) => error.source(),
            ConnectionError::ProxyError(error) => error.source(),
        }
    }
}

#[derive(Clone)]
/// A proxy connector. This will automatically open a proxy connection if the uri matches the proxy uri.
/// Also respects 'no_proxy'.
pub struct ProxyConnector {
    /// A client without proxy for `no_proxy` matches.
    client: ServoHttpConnector,
    /// Matcher to see if we should forward to the proxy or not.
    matcher: std::sync::Arc<hyper_util::client::proxy::matcher::Matcher>,
}

impl ProxyConnector {
    fn with_http_connector(client: ServoHttpConnector) -> Self {
        let matcher_builder = hyper_util::client::proxy::matcher::Matcher::builder()
            .http(servo_config::pref!(network_http_proxy_uri))
            .https(servo_config::pref!(network_https_proxy_uri))
            .no(servo_config::pref!(network_http_no_proxy));
        ProxyConnector {
            client,
            matcher: std::sync::Arc::new(matcher_builder.build()),
        }
    }

    fn new() -> Self {
        Self::with_http_connector(ServoHttpConnector::new())
    }

    fn new_private() -> Self {
        Self::with_http_connector(ServoHttpConnector::new_private())
    }
}

// Just forward everything to the inner type except that we modify the errors returned.
impl Service<Destination> for ProxyConnector {
    type Response = TokioIo<TcpStream>;
    type Error = ConnectionError;
    type Future =
        std::pin::Pin<Box<dyn Future<Output = Result<TokioIo<TcpStream>, ConnectionError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.client
            .poll_ready(cx)
            .map_err(|error| ConnectionError::ProxyError(BoxError::from(error)))
    }

    fn call(&mut self, req: Destination) -> Self::Future {
        match self.matcher.intercept(&req) {
            Some(intercept) => {
                let mut tunnel = Tunnel::new(intercept.uri().clone(), self.client.clone());
                let final_tunnel = if let Some(auth) = intercept.basic_auth() {
                    tunnel.with_auth(auth.clone())
                } else {
                    tunnel
                }
                .call(req)
                .map_err(|error| ConnectionError::ProxyError(BoxError::from(error)));
                Box::pin(final_tunnel)
            },
            None => Box::pin(
                self.client
                    .call(req)
                    .map_err(|error| ConnectionError::ProxyError(BoxError::from(error))),
            ),
        }
    }
}

pub type ServoClient = Client<InstrumentedConnector<ProxyConnector>, BoxedBody>;

pub fn create_http_client(tls_config: TlsConfig) -> ServoClient {
    create_http_client_with_connector(tls_config, ProxyConnector::new(), None).0
}

/// Creates a public HTTP client paired with a [`PreconnectHandle`] that warms DNS, TCP, and
/// TLS 1.3 connections into the client's `PreconnectPool` without sending cookies or HTTP bytes.
pub(crate) fn create_http_client_with_preconnect(
    tls_config: TlsConfig,
) -> (ServoClient, PreconnectHandle) {
    let pool = Arc::new(PreconnectPool::new());
    let (client, connector) =
        create_http_client_with_connector(tls_config, ProxyConnector::new(), Some(pool.clone()));
    let handle = PreconnectHandle { connector, pool };
    (client, handle)
}

/// Creates an HTTP client for private browsing that bypasses the global `DNS_CACHE`
/// and disables speculative preconnect pooling so visited private hostnames never leak
/// to or from public browsing contexts.
pub fn create_private_http_client(tls_config: TlsConfig) -> ServoClient {
    create_http_client_with_connector(tls_config, ProxyConnector::new_private(), None).0
}

fn create_http_client_with_connector(
    tls_config: TlsConfig,
    proxy_connector: ProxyConnector,
    preconnect_pool: Option<Arc<PreconnectPool>>,
) -> (ServoClient, HyperRustlsHttpsConnector<ProxyConnector>) {
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls_config)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(proxy_connector);

    let instrumented = match preconnect_pool {
        Some(pool) => InstrumentedConnector::with_preconnect_pool(connector.clone(), pool),
        None => InstrumentedConnector::from(connector.clone()),
    };

    let client = Client::builder(TokioExecutor {})
        .http1_title_case_headers(true)
        // This is necessary to allow hyper to perform various background tasks for HTTP/2.
        .timer(TokioTimer::new())
        // This is necessary for hyper to reap unused idle keep-alive connections.
        .pool_timer(TokioTimer::new())
        .http2_max_header_list_size(256 * 1024)
        // Use explicit initial HTTP/2 flow-control windows rather than hyper's 64 KiB
        // adaptive-window baseline so servers that stream medium assets before processing
        // WINDOW_UPDATE frames (e.g. wptserve) do not hit flow-control stalls.
        .http2_initial_stream_window_size(4 * 1024 * 1024)
        .http2_initial_connection_window_size(8 * 1024 * 1024)
        .http2_keep_alive_interval(Some(Duration::from_secs(30)))
        .http2_keep_alive_timeout(Duration::from_secs(20))
        .http2_keep_alive_while_idle(true)
        .pool_idle_timeout(Duration::from_secs(20))
        // Other browsers control the maximum connections per host, tyipcally set to 6, but hyper
        // does not allow controlling this directly. Until we have code to manually do that, this
        // limit controls the maximum idle connections per host, which we still don't want to grow
        // without bound.
        .pool_max_idle_per_host(6)
        .build(instrumented);

    (client, connector)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_override_is_strictly_bound_to_server_name() {
        clear_tls_certificate_overrides();
        let manager = CertificateErrorOverrideManager::new();
        let cert = CertificateDer::from(vec![0x30, 0x82, 0x01, 0x0a]);
        let other_cert = CertificateDer::from(vec![0x30, 0x82, 0x01, 0x0b]);

        assert!(!manager.add_override("", &cert));
        assert!(manager.add_override("Bad.Example.", &cert));
        assert!(manager.has_override_for_host("bad.example"));
        assert!(!manager.has_override_for_host("bank.example"));
        assert!(has_tls_certificate_override("bad.example"));
        assert!(!has_tls_certificate_override("bank.example"));

        let verifier = CertificateVerificationOverrideVerifier::new(
            CACertificates::Default,
            false,
            manager.clone(),
        );
        let bad_name = ServerName::try_from("bad.example").unwrap();
        let bank_name = ServerName::try_from("bank.example").unwrap();
        let now = UnixTime::now();

        assert!(
            verifier
                .verify_server_cert(&cert, &[], &bad_name, &[], now)
                .is_ok(),
            "matching host + matching cert must be accepted by override"
        );
        assert!(
            verifier
                .verify_server_cert(&cert, &[], &bank_name, &[], now)
                .is_err(),
            "same bad cert MUST be rejected for a different server_name (bank.example)"
        );
        assert!(
            verifier
                .verify_server_cert(&other_cert, &[], &bad_name, &[], now)
                .is_err(),
            "different cert MUST be rejected even for the overridden host"
        );
    }

    #[tokio::test]
    async fn private_dns_resolver_does_not_pollute_global_dns_cache() {
        clear_dns_cache();
        let mut private_resolver = CachingDnsResolver::private();
        let name = Name::from_str("localhost").expect("localhost name");
        let addrs: Vec<SocketAddr> = private_resolver
            .call(name)
            .await
            .expect("private localhost resolve")
            .collect();
        assert!(!addrs.is_empty());
        assert!(
            !DNS_CACHE.lock().contains_key("localhost"),
            "private DNS resolver must not populate global DNS_CACHE"
        );
    }

    #[tokio::test]
    async fn preconnect_establishes_tcp_without_sending_http_or_cookies_and_rate_limits() {
        let _ = aws_lc_rs::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");
        let port = listener.local_addr().expect("local addr").port();

        let accept_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept preconnect");
            let read_res =
                tokio::time::timeout(Duration::from_millis(120), stream.readable()).await;
            // Must time out (0 bytes sent — no HTTP request, no Cookie header).
            assert!(
                read_res.is_err(),
                "speculative preconnect must never send HTTP bytes or cookies"
            );
            stream
        });

        let tls_config = create_tls_config(
            CACertificates::Default,
            false,
            CertificateErrorOverrideManager::new(),
        );
        let (_client, handle) = create_http_client_with_preconnect(tls_config);
        let url = servo_url::ServoUrl::parse(&format!("http://127.0.0.1:{port}/index.html"))
            .expect("valid url");
        handle.warmup_origin(&url, true).await;

        let _server_socket = accept_task.await.expect("accept task completed");
        let key = PreconnectOriginKey::from_servo_url(&url).expect("origin key");
        assert!(
            handle.pool.take_warm(&key).is_some(),
            "warm preconnected stream should be queued in PreconnectPool"
        );
        assert!(
            handle.pool.take_warm(&key).is_none(),
            "popping a warm stream should consume it"
        );

        // Verify rate limiter caps at PRECONNECT_MAX_PER_SEC (4/s).
        let pool = Arc::new(PreconnectPool::new());
        let mut guards = Vec::new();
        for idx in 0..PRECONNECT_MAX_PER_SEC {
            let k = PreconnectOriginKey {
                is_https: true,
                host: format!("rate-{idx}.example"),
                port: 443,
            };
            guards.push(
                pool.try_begin_preconnect(&k)
                    .expect("within 4/s rate limit"),
            );
        }
        let extra = PreconnectOriginKey {
            is_https: true,
            host: "rate-overflow.example".to_owned(),
            port: 443,
        };
        assert!(
            pool.try_begin_preconnect(&extra).is_none(),
            "5th preconnect within 1s must be rate-limited"
        );
        drop(guards);
    }
}
