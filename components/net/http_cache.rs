/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(missing_docs)]

//! A memory cache implementing the logic specified in <http://tools.ietf.org/html/rfc7234>
//! and <http://tools.ietf.org/html/rfc7232>.

use std::collections::HashMap;
use std::ops::{Bound, Deref, DerefMut};
use std::sync::Arc as StdArc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use headers::{
    CacheControl, ContentRange, ContentType, Expires, HeaderMapExt, LastModified, Pragma, Range,
    Vary,
};
use http::{HeaderMap, Method, StatusCode, header};
use hyper_serde::Serde;
use log::{debug, error, info};
use malloc_size_of::{MallocSizeOf, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::http_status::HttpStatus;
use net_traits::request::{
    CacheMode, CredentialsMode, NetworkPartitionKey, Request, ResponseTainting,
};
use net_traits::response::{Response, ResponseBody};
use net_traits::{CacheEntryDescriptor, Metadata, ResourceFetchTiming};
use parking_lot::{Mutex as ParkingLotMutex, RwLock as ParkingLotRwLock};
use quick_cache::sync::{Cache, PlaceholderGuard};
use quick_cache::{DefaultHashBuilder, Lifecycle, UnitWeighter};
use serde::{Deserialize, Serialize};
use servo_arc::Arc;
use servo_config::pref;
use servo_url::ServoUrl;
use tokio::sync::mpsc::{UnboundedSender as TokioSender, unbounded_channel as unbounded};
use tokio::sync::{OwnedRwLockWriteGuard, RwLock as TokioRwLock};

use crate::disk_cache::DiskCache;
use crate::fetch::cors_cache::network_partition_key_for_request;
use crate::fetch::methods::{Data, DoneChannel};

/// A duration in seconds.
///
/// This is the same as std::time::Duration except that we do not care about nanosecond precision.
#[derive(
    Copy,
    Clone,
    Default,
    Debug,
    Deserialize,
    MallocSizeOf,
    Serialize,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
)]
struct ApproxDuration(u64);

impl ApproxDuration {
    const fn zero() -> Self {
        Self(0)
    }

    fn is_zero(&self) -> bool {
        self.0 == 0
    }

    fn saturating_sub(&self, rhs: ApproxDuration) -> Self {
        Self(self.0.saturating_sub(rhs.0))
    }

    fn from_secs(seconds: u64) -> Self {
        Self(seconds)
    }
}

impl From<Duration> for ApproxDuration {
    fn from(value: Duration) -> Self {
        Self(value.as_secs())
    }
}

impl std::ops::Add for ApproxDuration {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Self(self.0 + rhs.0)
    }
}

impl std::ops::Sub for ApproxDuration {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self::Output {
        Self(self.0 - rhs.0)
    }
}

impl std::ops::Div<u64> for ApproxDuration {
    type Output = Self;

    fn div(self, rhs: u64) -> Self::Output {
        Self(self.0 / rhs)
    }
}

/// The key used to differentiate requests in the cache.
#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
pub struct CacheKey {
    url: ServoUrl,
}

impl AsRef<str> for CacheKey {
    fn as_ref(&self) -> &str {
        self.url.as_str()
    }
}

impl CacheKey {
    /// Create a cache-key from a request.
    pub fn new(request: &Request) -> CacheKey {
        CacheKey {
            url: request.current_url(),
        }
    }

    /// Create a cache-key from a resolved URL.
    pub fn from_url(url: ServoUrl) -> CacheKey {
        CacheKey { url }
    }
}

/// Compute whether `request` carries credentials according to Fetch §4.5 Step 8.3.
fn request_includes_credentials(request: &Request) -> bool {
    match request.credentials_mode {
        CredentialsMode::Include => true,
        CredentialsMode::CredentialsSameOrigin
            if request.response_tainting == ResponseTainting::Basic =>
        {
            true
        },
        _ => false,
    }
}

/// Base URL string with query and fragment stripped, used for No-Vary-Search candidate lookup.
fn base_url_without_query(url: &ServoUrl) -> String {
    let mut base = url.as_url().clone();
    base.set_query(None);
    base.set_fragment(None);
    base.into()
}

/// Which query parameters are ignored by a `No-Vary-Search` header.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum NoVaryParams {
    #[default]
    None,
    All,
    List(Vec<String>),
}

/// Parsed `No-Vary-Search` response header
/// (<https://httpwg.org/http-extensions/draft-ietf-httpbis-no-vary-search.html>).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct NoVarySearch {
    key_order: bool,
    params: NoVaryParams,
    except: Vec<String>,
}

enum SfMemberValue {
    Bool(bool),
    StringList(Vec<String>),
    Other,
}

fn percent_decode_sf_key(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn parse_sf_string(bytes: &[u8], pos: &mut usize) -> Option<String> {
    if bytes.get(*pos) != Some(&b'"') {
        return None;
    }
    *pos += 1;
    let mut out = String::new();
    while *pos < bytes.len() {
        let b = bytes[*pos];
        *pos += 1;
        match b {
            b'"' => return percent_decode_sf_key(&out),
            b'\\' => {
                let escaped = *bytes.get(*pos)?;
                if !matches!(escaped, b'\\' | b'"') {
                    return None;
                }
                out.push(escaped as char);
                *pos += 1;
            },
            0x20..=0x7E => out.push(b as char),
            _ => return None,
        }
    }
    None
}

fn skip_ows(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t') {
        *pos += 1;
    }
}

fn parse_sf_inner_string_list(bytes: &[u8], pos: &mut usize) -> Option<Vec<String>> {
    if bytes.get(*pos) != Some(&b'(') {
        return None;
    }
    *pos += 1;
    let mut items = Vec::new();
    loop {
        while *pos < bytes.len() && bytes[*pos] == b' ' {
            *pos += 1;
        }
        if bytes.get(*pos) == Some(&b')') {
            *pos += 1;
            return Some(items);
        }
        let s = parse_sf_string(bytes, pos)?;
        items.push(s);
        // Optional item parameters (if none, must be followed by SP or ')').
        if *pos < bytes.len() && !matches!(bytes[*pos], b' ' | b')') {
            return None;
        }
    }
}

fn parse_sf_bool(bytes: &[u8], pos: &mut usize) -> Option<bool> {
    if bytes.get(*pos) != Some(&b'?') {
        return None;
    }
    *pos += 1;
    let val = match bytes.get(*pos) {
        Some(&b'1') => true,
        Some(&b'0') => false,
        _ => return None,
    };
    *pos += 1;
    Some(val)
}

fn skip_unknown_sf_value(bytes: &[u8], pos: &mut usize) -> Option<()> {
    if *pos >= bytes.len() {
        return None;
    }
    if bytes[*pos] == b'"' {
        let _ = parse_sf_string(bytes, pos)?;
        return Some(());
    }
    if bytes[*pos] == b'(' {
        *pos += 1;
        let mut in_quotes = false;
        while *pos < bytes.len() {
            let b = bytes[*pos];
            *pos += 1;
            if in_quotes {
                if b == b'\\' {
                    *pos += 1;
                } else if b == b'"' {
                    in_quotes = false;
                }
            } else if b == b'"' {
                in_quotes = true;
            } else if b == b')' {
                return Some(());
            }
        }
        return None;
    }
    while *pos < bytes.len() && !matches!(bytes[*pos], b',' | b' ' | b'\t' | b';') {
        *pos += 1;
    }
    Some(())
}

impl NoVarySearch {
    fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let mut combined = String::new();
        for value in headers.get_all("no-vary-search") {
            let s = value.to_str().ok()?.trim();
            if s.is_empty() {
                continue;
            }
            if !combined.is_empty() {
                combined.push_str(", ");
            }
            combined.push_str(s);
        }
        if combined.is_empty() {
            return None;
        }
        Self::parse(&combined)
    }

    fn parse(input: &str) -> Option<Self> {
        let bytes = input.as_bytes();
        let mut pos = 0;
        let mut key_order = false;
        let mut params = NoVaryParams::None;
        let mut except: Option<Vec<String>> = None;

        skip_ows(bytes, &mut pos);
        if pos == bytes.len() {
            return None;
        }

        loop {
            let key_start = pos;
            if pos >= bytes.len() || !(bytes[pos].is_ascii_lowercase() || bytes[pos] == b'*') {
                return None;
            }
            pos += 1;
            while pos < bytes.len() &&
                (bytes[pos].is_ascii_lowercase() ||
                    bytes[pos].is_ascii_digit() ||
                    matches!(bytes[pos], b'_' | b'-' | b'.' | b'*'))
            {
                pos += 1;
            }
            let key = std::str::from_utf8(&bytes[key_start..pos]).ok()?;

            let member_value = if pos < bytes.len() && bytes[pos] == b'=' {
                pos += 1;
                match bytes.get(pos) {
                    Some(&b'?') => SfMemberValue::Bool(parse_sf_bool(bytes, &mut pos)?),
                    Some(&b'(') => {
                        SfMemberValue::StringList(parse_sf_inner_string_list(bytes, &mut pos)?)
                    },
                    _ => {
                        if matches!(key, "key-order" | "params" | "except") {
                            return None;
                        }
                        skip_unknown_sf_value(bytes, &mut pos)?;
                        SfMemberValue::Other
                    },
                }
            } else {
                SfMemberValue::Bool(true)
            };

            match (key, member_value) {
                ("key-order", SfMemberValue::Bool(b)) => key_order = b,
                ("key-order", _) => return None,
                ("params", SfMemberValue::Bool(b)) => {
                    params = if b {
                        NoVaryParams::All
                    } else {
                        NoVaryParams::None
                    };
                },
                ("params", SfMemberValue::StringList(list)) => {
                    params = NoVaryParams::List(list);
                },
                ("params", _) => return None,
                ("except", SfMemberValue::StringList(list)) => except = Some(list),
                ("except", _) => return None,
                _ => {},
            }

            skip_ows(bytes, &mut pos);
            if pos == bytes.len() {
                break;
            }
            if bytes[pos] != b',' {
                return None;
            }
            pos += 1;
            skip_ows(bytes, &mut pos);
            if pos == bytes.len() {
                return None;
            }
        }

        let except = match except {
            Some(list) => {
                if params != NoVaryParams::All {
                    return None;
                }
                list
            },
            None => Vec::new(),
        };

        let nvs = Self {
            key_order,
            params,
            except,
        };
        if nvs == Self::default() {
            return None;
        }
        Some(nvs)
    }

    fn urls_match(&self, stored_url: &ServoUrl, request_url: &ServoUrl) -> bool {
        if base_url_without_query(stored_url) != base_url_without_query(request_url) {
            return false;
        }
        let mut stored_pairs = self.filtered_query_pairs(stored_url);
        let mut request_pairs = self.filtered_query_pairs(request_url);
        if self.key_order {
            stored_pairs.sort_by(|a, b| a.0.cmp(&b.0));
            request_pairs.sort_by(|a, b| a.0.cmp(&b.0));
        }
        stored_pairs == request_pairs
    }

    fn filtered_query_pairs(&self, url: &ServoUrl) -> Vec<(String, String)> {
        url.as_url()
            .query_pairs()
            .filter(|(key, _)| match &self.params {
                NoVaryParams::None => true,
                NoVaryParams::All => self.except.iter().any(|kept| kept == key.as_ref()),
                NoVaryParams::List(ignored) => !ignored.iter().any(|ign| ign == key.as_ref()),
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }
}

/// A complete cached resource.
#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CachedResource {
    request_headers: Serde<HeaderMap>,
    #[serde(default)]
    include_credentials: bool,
    #[serde(default)]
    network_partition_key: NetworkPartitionKey,
    #[conditional_malloc_size_of]
    body: Arc<ParkingLotMutex<ResponseBody>>,
    #[conditional_malloc_size_of]
    aborted: Arc<AtomicBool>,
    #[conditional_malloc_size_of]
    #[serde(skip)]
    awaiting_body: Arc<ParkingLotMutex<Vec<TokioSender<Data>>>>,
    metadata: CachedMetadata,
    location_url: Option<Result<ServoUrl, String>>,
    status: HttpStatus,
    url_list: Vec<ServoUrl>,
    expires: ApproxDuration,
    stale_while_revalidate: ApproxDuration,
    #[conditional_malloc_size_of]
    #[serde(skip)]
    revalidating: StdArc<AtomicBool>,
    #[conditional_malloc_size_of]
    #[serde(skip)]
    persisted_to_disk: StdArc<AtomicBool>,
    last_validated: SystemTime,
}

impl CachedResource {
    pub(crate) fn is_done(&self) -> bool {
        self.body.lock().is_done()
    }

    pub(crate) fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    pub(crate) fn is_persisted_to_disk(&self) -> bool {
        self.persisted_to_disk.load(Ordering::Acquire)
    }

    pub(crate) fn mark_persisted_to_disk(&self) {
        self.persisted_to_disk.store(true, Ordering::Release);
    }

    pub(crate) fn clear_persisted_to_disk(&self) {
        self.persisted_to_disk.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(url: ServoUrl, body: Vec<u8>) -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CACHE_CONTROL,
            http::HeaderValue::from_static("max-age=3600"),
        );
        Self {
            request_headers: Serde(HeaderMap::new()),
            include_credentials: true,
            network_partition_key: None,
            body: Arc::new(ParkingLotMutex::new(ResponseBody::Done(body))),
            aborted: Arc::new(AtomicBool::new(false)),
            awaiting_body: Arc::new(ParkingLotMutex::new(vec![])),
            metadata: CachedMetadata {
                headers: Arc::new(ParkingLotRwLock::new(Serde(headers))),
                final_url: url.clone(),
                content_type: None,
                charset: None,
                status: StatusCode::OK.into(),
            },
            location_url: None,
            status: StatusCode::OK.into(),
            url_list: vec![url],
            expires: ApproxDuration::from_secs(3600),
            stale_while_revalidate: ApproxDuration::zero(),
            revalidating: StdArc::new(AtomicBool::new(false)),
            persisted_to_disk: StdArc::new(AtomicBool::new(false)),
            last_validated: SystemTime::now(),
        }
    }

    /// Whether this [`CachedResource`] can be used to answer the given `Request`. This
    /// is true if:
    ///
    /// 1. The resource is not for an aborted load.
    /// 2. The fields named in the `Vary` header match those of the `Request`.
    /// 3. It is not a partial (206) response or the request has a `Range` header. When the request
    ///    has a `Range` header the caller is expected to decide which part of the resource to use.
    fn can_be_used_to_answer(&self, request: &Request) -> bool {
        if self.aborted.load(Ordering::Acquire) {
            return false;
        }
        if self.include_credentials != request_includes_credentials(request) {
            return false;
        }
        if self.network_partition_key != network_partition_key_for_request(request) {
            return false;
        }
        if !self.vary_header_matches(&request.headers) {
            return false;
        }
        if request.headers.typed_get::<Range>().is_some() {
            return true;
        }

        // From <https://httpwg.org/specs/rfc9111.html#incomplete.responses>
        // > A cache MAY complete a stored incomplete response by making a subsequent range
        // > request (Section 14.2 of [HTTP]) and combining the successful response with the
        // > stored response, as defined in Section 3.4. A cache MUST NOT use an incomplete
        // > response to answer requests unless the response has been made complete, or the
        // > request is partial and specifies a range wholly within the incomplete response.
        // > A cache MUST NOT send a partial response to a client without explicitly marking
        // > it using the 206 (Partial Content) status code.
        //
        // TODO: Combining partial content to fulfill a non-Range request
        // See <https://httpwg.org/specs/rfc9111.html#combining.responses>.
        self.status
            .try_code()
            .is_some_and(|code| code != StatusCode::PARTIAL_CONTENT)
    }

    /// Whether the given request headers match the cached resource's request headers
    /// on every field named in the `Vary` header according to the rules specified in
    /// <https://httpwg.org/specs/rfc9111.html#caching.negotiated.responses>.
    ///
    /// > When a cache receives a request that can be satisfied by a stored response and
    /// > that stored response contains a Vary header field (Section 12.5.5 of [HTTP]), the
    /// > cache MUST NOT use that stored response without revalidation unless all the
    /// > presented request header fields nominated by that Vary field value match those
    /// > fields in the original request (i.e., the request that caused the cached response
    /// > to be stored).
    fn vary_header_matches(&self, request_headers: &HeaderMap) -> bool {
        let cached_headers = self.metadata.headers.read();
        let Some(vary_value) = cached_headers.typed_get::<Vary>() else {
            return true;
        };

        if vary_value.is_any() {
            return false;
        }

        for vary_header_field in vary_value.iter_strs() {
            if request_headers.get(vary_header_field) != self.request_headers.get(vary_header_field)
            {
                return false;
            }
        }

        true
    }
}

/// Metadata about a loaded resource, such as is obtained from HTTP headers.
#[derive(Clone, Debug, Deserialize, Serialize, MallocSizeOf)]
struct CachedMetadata {
    /// Headers
    #[conditional_malloc_size_of]
    pub headers: Arc<ParkingLotRwLock<Serde<HeaderMap>>>,
    /// Final URL after redirects.
    pub final_url: ServoUrl,
    /// MIME type / subtype.
    pub content_type: Option<Serde<ContentType>>,
    /// Character set.
    pub charset: Option<String>,
    /// HTTP Status
    pub status: HttpStatus,
}

/// Whether a cached response is fresh or requires validation before or after use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValidationStatus {
    /// The response is fresh and can be used without any revalidation.
    Valid,
    /// The response is stale.
    Stale {
        /// Whether the stale response can be served immediately, leaving the
        /// caller responsible for revalidating it in the background.
        revalidate_in_background: bool,
    },
}

/// Wrapper around a cached response, including information on re-validation needs
pub(crate) struct CachedResponse {
    /// The response constructed from the cached resource
    pub response: Response,
    /// Whether the stored response is fresh or stale
    pub validation_status: ValidationStatus,
    /// Single-flight guard for the background revalidation.
    pub revalidation_guard: StdArc<AtomicBool>,
}

pub(crate) type CacheEntry = std::sync::Arc<TokioRwLock<Vec<CachedResource>>>;
type QuickCache =
    Cache<CacheKey, CacheEntry, UnitWeighter, DefaultHashBuilder, MemoryCacheLifecycle>;
type QuickCachePlaceholderGuard<'a> = PlaceholderGuard<
    'a,
    CacheKey,
    CacheEntry,
    UnitWeighter,
    DefaultHashBuilder,
    MemoryCacheLifecycle,
>;

/// Is this state assigned to the private or public side.
#[derive(Debug, MallocSizeOf, PartialEq)]
pub enum HttpCacheAssignment {
    /// Public Cache State, possibly stored to disk.
    Public,
    /// Private Cache State, not stored to disk.
    Private,
}

/// A simple memory cache.
/// Elements will be evicted based on the cache heuristic. We weight elements
/// by the number of entries per given url. We evict currently a whole url.
/// The cache makes extensive use of `Arc::unwrap_or_clone or` and `Arc::into_inner`
/// to modify the cached entries. This is ok because `CachedResource` are cheap to clone
pub struct HttpCache {
    /// cached responses.
    entries: QuickCache,
    disk_cache: Option<std::sync::Arc<DiskCache>>,
    no_vary_search_index: StdArc<ParkingLotRwLock<HashMap<String, Vec<ServoUrl>>>>,
}

impl std::fmt::Debug for HttpCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.entries.iter()).finish()
    }
}

impl MallocSizeOf for HttpCache {
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        self.entries
            .iter()
            .map(|(_key, entry)| entry.blocking_read().size_of(ops))
            .sum::<usize>() +
            self.disk_cache
                .as_ref()
                .map(|data| data.size_of(ops))
                .unwrap_or(0) +
            self.no_vary_search_index.read().size_of(ops)
    }
}

impl HttpCache {
    /// Create a new HttpCache with [`HttpCacheAssignment`]
    pub fn new(assignment: HttpCacheAssignment) -> Self {
        let size = pref!(network_http_cache_size)
            .try_into()
            .expect("http_cache_size needs to fit into u64");
        let (disk_cache, lifecycle) = DiskCache::new(assignment);
        let memory_cache = Cache::with(
            size,
            size as u64,
            UnitWeighter,
            DefaultHashBuilder::default(),
            lifecycle,
        );

        Self {
            entries: memory_cache,
            disk_cache,
            no_vary_search_index: StdArc::new(ParkingLotRwLock::new(HashMap::new())),
        }
    }

    /// Create a new [`HttpCache`] with [`HttpCacheAssignment`] storing its persistent disk cache
    /// inside `<config_dir>/http_cache.sqlite` when `config_dir` is `Some`.
    pub fn new_with_config_dir(
        assignment: HttpCacheAssignment,
        config_dir: Option<&std::path::Path>,
    ) -> Self {
        let size = pref!(network_http_cache_size)
            .try_into()
            .expect("http_cache_size needs to fit into u64");
        let (disk_cache, lifecycle) = DiskCache::new_with_config_dir(assignment, config_dir);
        let memory_cache = Cache::with(
            size,
            size as u64,
            UnitWeighter,
            DefaultHashBuilder::default(),
            lifecycle,
        );

        Self {
            entries: memory_cache,
            disk_cache,
            no_vary_search_index: StdArc::new(ParkingLotRwLock::new(HashMap::new())),
        }
    }

    #[expect(clippy::len_without_is_empty)]
    /// The number of entries in the memory cache. This does not say anything about the disk cache.
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Clone)]
/// The lifecycle hooks of the HttpCache.
/// Responsible for moving data to the disk.
pub struct MemoryCacheLifecycle {
    pub(crate) disk_cache: Option<StdArc<DiskCache>>,
}

impl MemoryCacheLifecycle {
    pub(crate) fn empty() -> MemoryCacheLifecycle {
        MemoryCacheLifecycle { disk_cache: None }
    }
}

impl Lifecycle<CacheKey, CacheEntry> for MemoryCacheLifecycle {
    type RequestState = ();

    // Cached Resources that are not complete could get evicted which means they cannot fill their body.
    // We allow unfinished resources to stay in the cache.
    fn is_pinned(&self, key: &CacheKey, val: &CacheEntry) -> bool {
        let pinned = val
            .try_read()
            .map(|cached_resources| cached_resources.iter().any(|resource| !resource.is_done()))
            .unwrap_or(true);
        info!("Key {key:?} is pinned",);
        pinned
    }

    fn on_evict(&self, _state: &mut Self::RequestState, key: CacheKey, value: CacheEntry) {
        info!("Evicting {key:?} from memory cache");
        if value
            .try_read()
            .is_ok_and(|g| !g.is_empty() && g.iter().all(|r| r.is_persisted_to_disk()))
        {
            return;
        }
        if let Some(disk_cache_data) = &self.disk_cache &&
            let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let disk_cache_data = disk_cache_data.clone();
            handle.spawn(async move { disk_cache_data.store(key, value).await });
        }
    }
}

/// Determine if a response is cacheable by default <https://tools.ietf.org/html/rfc7231#section-6.1>
fn is_cacheable_by_default(status_code: StatusCode) -> bool {
    matches!(
        status_code.as_u16(),
        200 | 203 | 204 | 206 | 300 | 301 | 404 | 405 | 410 | 414 | 501
    )
}

/// Determine if a given response is cacheable.
/// Based on <https://tools.ietf.org/html/rfc7234#section-3>
fn response_is_cacheable(metadata: &Metadata) -> bool {
    // This kind of response does not have a body. It just freshens existing cached resources.
    if metadata.status == StatusCode::NOT_MODIFIED {
        return false;
    }

    // Resources with `Vary: '*'` can never be returned as cache results, so
    // do not store them in the cache.
    let headers = metadata.headers.as_ref().unwrap();
    if headers
        .typed_get::<Vary>()
        .is_some_and(|vary| vary.is_any())
    {
        return false;
    }

    // TODO: if we determine that this cache should be considered shared:
    // 1. check for absence of private response directive <https://tools.ietf.org/html/rfc7234#section-5.2.2.6>
    // 2. check for absence of the Authorization header field.
    let mut is_cacheable = false;
    if headers.contains_key(header::EXPIRES) ||
        headers.contains_key(header::LAST_MODIFIED) ||
        headers.contains_key(header::ETAG)
    {
        is_cacheable = true;
    }
    let cache_control = headers.typed_get::<CacheControl>();
    if let Some(ref directive) = cache_control &&
        directive.no_store()
    {
        return false;
    }
    if let Some(pragma) = headers.typed_get::<Pragma>() &&
        pragma.is_no_cache() &&
        !cache_control.as_ref().is_some_and(CacheControl::immutable)
    {
        return false;
    }
    if let Some(ref directive) = cache_control &&
        (directive.public() ||
            directive.s_max_age().is_some() ||
            directive.max_age().is_some() ||
            directive.no_cache() ||
            directive.immutable())
    {
        return true;
    }

    is_cacheable
}

/// Calculating Age
/// <https://tools.ietf.org/html/rfc7234#section-4.2.3>
fn calculate_response_age(response: &Response) -> ApproxDuration {
    // TODO: follow the spec more closely (Date headers, request/response lag, ...)
    response
        .headers
        .get(header::AGE)
        .and_then(|age_header| age_header.to_str().ok())
        .and_then(|age_string| age_string.parse::<u64>().ok())
        .map(ApproxDuration::from_secs)
        .unwrap_or_default()
}

/// Determine the expiry date from relevant headers,
/// or uses a heuristic if none are present.
fn get_response_expiry(response: &Response) -> ApproxDuration {
    // Calculating Freshness Lifetime <https://tools.ietf.org/html/rfc7234#section-4.2.1>
    let age = calculate_response_age(response);
    let now = SystemTime::now();
    if let Some(directives) = response.headers.typed_get::<CacheControl>() {
        if directives.no_cache() {
            // Requires validation on first use.
            return ApproxDuration::zero();
        }
        if let Some(max_age) = directives.max_age().or(directives.s_max_age()) {
            let max_age: ApproxDuration = max_age.into();
            return max_age.saturating_sub(age);
        }
    }
    match response.headers.typed_get::<Expires>() {
        Some(expiry) => {
            // `duration_since` fails if `now` is later than `expiry_time` in which case,
            // this whole thing return `Duration::ZERO`.
            let expiry_time: SystemTime = expiry.into();
            return expiry_time
                .duration_since(now)
                .map(|duration| duration.into())
                .unwrap_or(ApproxDuration::zero());
        },
        // Malformed Expires header, shouldn't be used to construct a valid response.
        None if response.headers.contains_key(header::EXPIRES) => return ApproxDuration::zero(),
        _ => {},
    }
    // Calculating Heuristic Freshness
    // <https://tools.ietf.org/html/rfc7234#section-4.2.2>
    if let Some(ref code) = response.status.try_code() {
        // <https://tools.ietf.org/html/rfc7234#section-5.5.4>
        // Since presently we do not generate a Warning header field with a 113 warn-code,
        // 24 hours minus response age is the max for heuristic calculation.
        let max_heuristic = ApproxDuration::from_secs(24 * 60 * 60).saturating_sub(age);
        let heuristic_freshness = if let Some(last_modified) =
            // If the response has a Last-Modified header field,
            // caches are encouraged to use a heuristic expiration value
            // that is no more than some fraction of the interval since that time.
            response.headers.typed_get::<LastModified>()
        {
            // `time_since_last_modified` will be `Duration::ZERO` if `last_modified` is
            // after `now`.
            let last_modified: SystemTime = last_modified.into();
            let time_since_last_modified: ApproxDuration =
                now.duration_since(last_modified).unwrap_or_default().into();

            // A typical setting of this fraction might be 10%.
            let raw_heuristic_calc = time_since_last_modified / 10;
            if raw_heuristic_calc < max_heuristic {
                raw_heuristic_calc
            } else {
                max_heuristic
            }
        } else {
            // Compatible with other browsers.
            ApproxDuration::zero()
        };
        if is_cacheable_by_default(*code) {
            // Status codes that are cacheable by default can use heuristics to determine freshness.
            return heuristic_freshness;
        }
        // Other status codes can only use heuristic freshness if the public cache directive is present.
        if let Some(ref directives) = response.headers.typed_get::<CacheControl>() &&
            directives.public()
        {
            return heuristic_freshness;
        }
    }
    // Requires validation upon first use as default.
    ApproxDuration::zero()
}

/// The `headers` crate's `CacheControl` does not understand `stale-while-revalidate` directive,
/// so we need to parse the raw `Cache-Control` header values.
/// <https://datatracker.ietf.org/doc/html/rfc5861#section-3>
fn get_stale_while_revalidate(headers: &HeaderMap) -> ApproxDuration {
    for value in headers.get_all(header::CACHE_CONTROL) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for directive in value.split(',') {
            let directive = directive.trim();
            let Some((name, argument)) = directive.split_once('=') else {
                continue;
            };
            if !name.trim().eq_ignore_ascii_case("stale-while-revalidate") {
                continue;
            }
            // The argument is a number of seconds, optionally quoted.
            let argument = argument.trim().trim_matches('"');
            if let Ok(seconds) = argument.parse::<u64>() {
                return ApproxDuration::from_secs(seconds);
            }
        }
    }
    ApproxDuration::zero()
}

/// Determine whether the request itself demands revalidation.
/// <https://www.rfc-editor.org/rfc/rfc9111.html#section-5.2.1>
fn request_demands_revalidation(request: &Request) -> bool {
    if matches!(
        request.cache_mode,
        CacheMode::NoCache | CacheMode::Reload | CacheMode::NoStore
    ) {
        return true;
    }
    if let Some(directive) = request.headers.typed_get::<CacheControl>() {
        // The request's `no-store` directive is deliberately *not* treated as
        // demanding revalidation: https://www.rfc-editor.org/rfc/rfc9111.html#section-5.2.1.5
        // > "does not apply to the already stored response".
        if directive.no_cache() {
            return true;
        }

        if directive.max_age() == Some(Duration::ZERO) {
            return true;
        }
    }
    false
}

/// Request Cache-Control Directives
/// <https://tools.ietf.org/html/rfc7234#section-5.2.1>
fn get_expiry_adjustment_from_request_headers(
    request: &Request,
    expires: ApproxDuration,
) -> ApproxDuration {
    let Some(directive) = request.headers.typed_get::<CacheControl>() else {
        return expires;
    };

    if let Some(max_age) = directive.max_stale() {
        let max_age: ApproxDuration = max_age.into();
        return expires + max_age;
    };

    let max_age: Option<ApproxDuration> = directive.max_age().map(|max_age| max_age.into());
    match max_age {
        Some(max_age) if expires > max_age => return ApproxDuration::zero(),
        Some(max_age) => return expires - max_age,
        None => {},
    };

    if let Some(min_fresh) = directive.min_fresh() {
        let min_fresh: ApproxDuration = min_fresh.into();
        if expires < min_fresh {
            return ApproxDuration::zero();
        };
        return expires - min_fresh;
    }

    if directive.no_cache() || directive.no_store() {
        return ApproxDuration::zero();
    }

    expires
}

/// Returns `true` when the stored response carries RFC 8246 `Cache-Control: immutable`
/// without `no-cache` or `no-store`.
fn response_is_immutable(cached_headers: &HeaderMap) -> bool {
    cached_headers
        .typed_get::<CacheControl>()
        .is_some_and(|cc| cc.immutable() && !cc.no_cache() && !cc.no_store())
}

/// Create a CachedResponse from a request and a CachedResource.
fn create_cached_response(
    request: &Request,
    cached_resource: &CachedResource,
    cached_headers: &HeaderMap,
    done_chan: &mut DoneChannel,
) -> Option<CachedResponse> {
    debug!("creating a cached response for {:?}", request.url());
    {
        let mut awaiting_body = cached_resource.awaiting_body.lock();
        let body = cached_resource.body.lock();
        if cached_resource.aborted.load(Ordering::Acquire) {
            return None;
        }
        if let ResponseBody::Receiving(_) = *body {
            debug!("existing body is in progress");
            let (done_sender, done_receiver) = unbounded();
            *done_chan = Some((done_sender.clone(), done_receiver));
            awaiting_body.push(done_sender);
        }
    }
    let resource_timing = ResourceFetchTiming::new(request.timing_type());
    let mut response = Response::new(cached_resource.metadata.final_url.clone(), resource_timing);
    response.headers = cached_headers.clone();
    response.body = cached_resource.body.clone();
    response
        .location_url
        .clone_from(&cached_resource.location_url);
    response.status.clone_from(&cached_resource.status);
    response.url_list.clone_from(&cached_resource.url_list);
    response.referrer = request.referrer.to_url().cloned();
    response.referrer_policy = request.referrer_policy;
    response.aborted = cached_resource.aborted.clone();

    let expires = cached_resource.expires;
    let adjusted_expires = get_expiry_adjustment_from_request_headers(request, expires);
    let Ok(time_since_validated) = SystemTime::now().duration_since(cached_resource.last_validated)
    else {
        return None;
    };

    let time_since_validated: ApproxDuration = time_since_validated.into();
    // RFC 8246 `Cache-Control: immutable`: fresh immutable responses skip conditional
    // revalidation during normal/soft reloads (`CacheMode::Default` with `max-age=0` or
    // `reload_navigation == true`) without weakening explicit `CacheMode::Reload` /
    // `CacheMode::NoStore` / non-reload `CacheMode::NoCache` semantics.
    let is_immutable_fresh = response_is_immutable(cached_headers) &&
        !expires.is_zero() &&
        time_since_validated < expires &&
        !matches!(request.cache_mode, CacheMode::Reload | CacheMode::NoStore) &&
        (request.cache_mode == CacheMode::Default || request.reload_navigation) &&
        !request
            .headers
            .typed_get::<CacheControl>()
            .is_some_and(|cc| cc.no_cache() || cc.no_store());

    // TODO: take must-revalidate into account <https://tools.ietf.org/html/rfc7234#section-5.2.2.1>
    // TODO: if this cache is to be considered shared, take proxy-revalidate into account
    // <https://tools.ietf.org/html/rfc7234#section-5.2.2.7>
    let has_expired = if is_immutable_fresh {
        false
    } else {
        adjusted_expires <= time_since_validated
    };

    // - fresh: return immediately, no validation.
    // - stale:
    //    - within the stale-while-revalidate window: return immediately + revalidate in the background
    //    - beyond the stale-while-revalidate window: synchronous validation is required.
    let stale_for = time_since_validated.saturating_sub(adjusted_expires);
    let within_stale_while_revalidate_window = stale_for <= cached_resource.stale_while_revalidate;
    let validation_status = if !has_expired {
        ValidationStatus::Valid
    } else {
        ValidationStatus::Stale {
            revalidate_in_background: within_stale_while_revalidate_window &&
                !cached_resource.stale_while_revalidate.is_zero() &&
                !request_demands_revalidation(request),
        }
    };

    let cached_response = CachedResponse {
        response,
        validation_status,
        revalidation_guard: cached_resource.revalidating.clone(),
    };
    Some(cached_response)
}

/// Create a new resource, based on the bytes requested, and an existing resource,
/// with a status-code of 206.
fn create_resource_with_bytes_from_resource(
    bytes: &[u8],
    resource: &CachedResource,
) -> CachedResource {
    CachedResource {
        request_headers: resource.request_headers.clone(),
        include_credentials: resource.include_credentials,
        network_partition_key: resource.network_partition_key.clone(),
        body: Arc::new(ParkingLotMutex::new(ResponseBody::Done(bytes.to_owned()))),
        aborted: Arc::new(AtomicBool::new(false)),
        awaiting_body: Arc::new(ParkingLotMutex::new(vec![])),
        metadata: resource.metadata.clone(),
        location_url: resource.location_url.clone(),
        status: StatusCode::PARTIAL_CONTENT.into(),
        url_list: resource.url_list.clone(),
        expires: resource.expires,
        stale_while_revalidate: resource.stale_while_revalidate,
        revalidating: resource.revalidating.clone(),
        persisted_to_disk: StdArc::new(AtomicBool::new(false)),
        last_validated: resource.last_validated,
    }
}

/// Support for range requests <https://tools.ietf.org/html/rfc7233>.
fn handle_range_request(
    request: &Request,
    candidates: &[&CachedResource],
    range_spec: &Range,
    done_chan: &mut DoneChannel,
) -> Option<CachedResponse> {
    let mut complete_cached_resources = candidates
        .iter()
        .filter(|resource| resource.status == StatusCode::OK);
    let partial_cached_resources = candidates
        .iter()
        .filter(|resource| resource.status == StatusCode::PARTIAL_CONTENT);
    if let Some(complete_resource) = complete_cached_resources.next() {
        // TODO: take the full range spec into account.
        // If we have a complete resource, take the request range from the body.
        // When there isn't a complete resource available, we loop over cached partials,
        // and see if any individual partial response can fulfill the current request for a bytes range.
        // TODO: combine partials that in combination could satisfy the requested range?
        // see <https://tools.ietf.org/html/rfc7233#section-4.3>.
        // TODO: add support for complete and partial resources,
        // whose body is in the ResponseBody::Receiving state.
        let body_len = match *complete_resource.body.lock() {
            ResponseBody::Done(ref body) => body.len(),
            _ => 0,
        };
        let bound = range_spec
            .satisfiable_ranges(body_len.try_into().unwrap())
            .next()
            .unwrap();
        match bound {
            (Bound::Included(beginning), Bound::Included(end)) => {
                if let ResponseBody::Done(ref body) = *complete_resource.body.lock() {
                    if end == u64::MAX {
                        // Prevent overflow on the addition below.
                        return None;
                    }
                    let b = beginning as usize;
                    let e = end as usize + 1;
                    let requested = body.get(b..e);
                    if let Some(bytes) = requested {
                        let new_resource =
                            create_resource_with_bytes_from_resource(bytes, complete_resource);
                        let cached_headers = new_resource.metadata.headers.read();
                        let cached_response = create_cached_response(
                            request,
                            &new_resource,
                            &cached_headers,
                            done_chan,
                        );
                        if let Some(cached_response) = cached_response {
                            return Some(cached_response);
                        }
                    }
                }
            },
            (Bound::Included(beginning), Bound::Unbounded) => {
                if let ResponseBody::Done(ref body) = *complete_resource.body.lock() {
                    let b = beginning as usize;
                    let requested = body.get(b..);
                    if let Some(bytes) = requested {
                        let new_resource =
                            create_resource_with_bytes_from_resource(bytes, complete_resource);
                        let cached_headers = new_resource.metadata.headers.read();
                        let cached_response = create_cached_response(
                            request,
                            &new_resource,
                            &cached_headers,
                            done_chan,
                        );
                        if let Some(cached_response) = cached_response {
                            return Some(cached_response);
                        }
                    }
                }
            },
            _ => return None,
        }
    } else {
        for partial_resource in partial_cached_resources {
            let headers = partial_resource.metadata.headers.read();
            let content_range = headers.typed_get::<ContentRange>();

            let Some(body_len) = content_range.as_ref().and_then(|range| range.bytes_len()) else {
                continue;
            };
            match range_spec.satisfiable_ranges(body_len - 1).next().unwrap() {
                (Bound::Included(beginning), Bound::Included(end)) => {
                    let (res_beginning, res_end) = match content_range {
                        Some(range) => {
                            if let Some(bytes_range) = range.bytes_range() {
                                bytes_range
                            } else {
                                continue;
                            }
                        },
                        _ => continue,
                    };
                    if res_beginning <= beginning && res_end >= end {
                        let resource_body = &*partial_resource.body.lock();
                        let requested = match resource_body {
                            ResponseBody::Done(body) => {
                                let b = beginning as usize - res_beginning as usize;
                                let e = end as usize - res_beginning as usize + 1;
                                body.get(b..e)
                            },
                            _ => continue,
                        };
                        if let Some(bytes) = requested {
                            let new_resource =
                                create_resource_with_bytes_from_resource(bytes, partial_resource);
                            let cached_response =
                                create_cached_response(request, &new_resource, &headers, done_chan);
                            if let Some(cached_response) = cached_response {
                                return Some(cached_response);
                            }
                        }
                    }
                },

                (Bound::Included(beginning), Bound::Unbounded) => {
                    let (res_beginning, res_end, total) = if let Some(range) = content_range {
                        match (range.bytes_range(), range.bytes_len()) {
                            (Some(bytes_range), Some(total)) => {
                                (bytes_range.0, bytes_range.1, total)
                            },
                            _ => continue,
                        }
                    } else {
                        continue;
                    };
                    if total == 0 {
                        // Prevent overflow in the below operations from occuring.
                        continue;
                    };
                    if res_beginning <= beginning && res_end == total - 1 {
                        let resource_body = &*partial_resource.body.lock();
                        let requested = match resource_body {
                            ResponseBody::Done(body) => {
                                let from_byte = beginning as usize - res_beginning as usize;
                                body.get(from_byte..)
                            },
                            _ => continue,
                        };
                        if let Some(bytes) = requested {
                            if bytes.len() as u64 + beginning < total - 1 {
                                // Requested range goes beyond the available range.
                                continue;
                            }
                            let new_resource =
                                create_resource_with_bytes_from_resource(bytes, partial_resource);
                            let cached_response =
                                create_cached_response(request, &new_resource, &headers, done_chan);
                            if let Some(cached_response) = cached_response {
                                return Some(cached_response);
                            }
                        }
                    }
                },

                _ => continue,
            }
        }
    }

    None
}

/// Constructing Responses from Caches.
/// <https://tools.ietf.org/html/rfc7234#section-4>
pub(crate) fn construct_response(
    request: &Request,
    done_chan: &mut DoneChannel,
    cache_result: &[CachedResource],
) -> Option<CachedResponse> {
    if pref!(network_http_cache_disabled) {
        return None;
    }

    // TODO: generate warning headers as appropriate <https://tools.ietf.org/html/rfc7234#section-5.5>
    debug!("trying to construct cache response for {:?}", request.url());
    if request.method != Method::GET {
        // Only Get requests are cached, avoid a url based match for others.
        debug!("non-GET method, not caching");
        return None;
    }

    let mut candidates: Vec<_> = cache_result
        .iter()
        .filter(|resource| resource.can_be_used_to_answer(request))
        .collect();

    // Support for range requests
    if let Some(range_spec) = request.headers.typed_get::<Range>() {
        return handle_range_request(request, candidates.as_slice(), &range_spec, done_chan);
    }

    while let Some(cached_resource) = candidates.pop() {
        // Returning a response that can be constructed
        // TODO: select the most appropriate one, using a known mechanism from a selecting header field,
        // or using the Date header to return the most recent one.
        let cached_headers = cached_resource.metadata.headers.read();
        let cached_response =
            create_cached_response(request, cached_resource, &cached_headers, done_chan);
        if let Some(cached_response) = cached_response {
            return Some(cached_response);
        }
    }
    debug!("couldn't find an appropriate response, not caching");
    // The cache wasn't able to construct anything.
    None
}

/// Freshening Stored Responses upon Validation.
/// <https://httpwg.org/specs/rfc9111.html#freshening.responses>
pub fn refresh(
    request: &Request,
    response: Response,
    done_chan: &mut DoneChannel,
    cached_resources: &mut [CachedResource],
) -> Option<Response> {
    assert_eq!(response.status, StatusCode::NOT_MODIFIED);

    // Refresh the last cached resource that can be used to answer the request.
    // TODO: This should follow the rules specified in
    // <https://httpwg.org/specs/rfc9111.html#freshening.responses> more closely.
    let cached_resource_index = cached_resources
        .iter()
        .rposition(|resource| resource.can_be_used_to_answer(request))?;

    let mut constructed_response = if let Some(range_spec) = request.headers.typed_get::<Range>() {
        let cached_resources: Vec<_> = cached_resources
            .iter()
            .filter(|resource| resource.can_be_used_to_answer(request))
            .collect();
        handle_range_request(request, &cached_resources, &range_spec, done_chan)
            .map(|cached_response| cached_response.response)
    } else {
        // done_chan will have been set to Some(..) by http_network_fetch.
        // If the body is not receiving data, set the done_chan back to None.
        // Otherwise, create a new dedicated channel to update the consumer.
        // The response constructed here will replace the 304 one from the network.
        let cached_resource = &mut cached_resources[cached_resource_index];
        {
            let mut awaiting_body = cached_resource.awaiting_body.lock();
            let body = cached_resource.body.lock();
            if cached_resource.aborted.load(Ordering::Acquire) {
                return None;
            }
            match &*body {
                ResponseBody::Receiving(..) => {
                    let (done_sender, done_receiver) = unbounded();
                    *done_chan = Some((done_sender.clone(), done_receiver));
                    awaiting_body.push(done_sender);
                },
                ResponseBody::Empty | ResponseBody::Done(..) => *done_chan = None,
            }
        }
        // Received a response with 304 status code, in response to a request that matches a cached resource.
        // 1. update the headers of the cached resource.
        // 2. return a response, constructed from the cached resource.
        let resource_timing = ResourceFetchTiming::new(request.timing_type());
        let mut constructed_response =
            Response::new(cached_resource.metadata.final_url.clone(), resource_timing);

        constructed_response.body = cached_resource.body.clone();

        constructed_response
            .status
            .clone_from(&cached_resource.status);
        constructed_response.referrer = request.referrer.to_url().cloned();
        constructed_response.referrer_policy = request.referrer_policy;
        constructed_response
            .status
            .clone_from(&cached_resource.status);
        constructed_response
            .url_list
            .clone_from(&cached_resource.url_list);
        Some(constructed_response)
    };

    // Update cached Resource with response and constructed response.
    if let Some(constructed_response) = constructed_response.as_mut() {
        let cached_resource = &mut cached_resources[cached_resource_index];

        // Bracket is to minimize lock duration.
        {
            let mut stored_headers = cached_resource.metadata.headers.write();
            stored_headers.extend(response.headers);
            constructed_response.headers = stored_headers.clone().into_inner();
        }
        cached_resource.expires = get_response_expiry(constructed_response);
        cached_resource.stale_while_revalidate =
            get_stale_while_revalidate(&constructed_response.headers);
        cached_resource.last_validated = SystemTime::now();
        cached_resource.clear_persisted_to_disk();
    }

    constructed_response
}

pub(crate) fn invalidate_cached_resources(cached_resources: &mut [CachedResource]) {
    for cached_resource in cached_resources.iter_mut() {
        cached_resource.expires = ApproxDuration::zero();
        cached_resource.clear_persisted_to_disk();
    }
}

fn resolve_location_url(
    request: &Request,
    response: &Response,
    header_name: header::HeaderName,
) -> Option<ServoUrl> {
    response
        .headers
        .get(header_name)
        .and_then(|value| value.to_str().ok())
        .and_then(|location| request.current_url().join(location).ok())
}

impl HttpCache {
    /// Wake-up consumers of cached resources
    /// whose response body was still receiving data when the resource was constructed,
    /// and whose response has now either been completed or cancelled.
    pub(crate) async fn update_awaiting_consumers(&self, request: &Request, response: &Response) {
        let entry_key = CacheKey::new(request);

        let cached_resources = match self.entries.get(&entry_key) {
            None => return,
            Some(resources) => resources,
        };

        let actual_response = response.actual_response();

        // Ensure we only wake-up consumers of relevant resources,
        // ie we don't want to wake-up 200 awaiting consumers with a 206.
        let lock = cached_resources.read().await;
        let relevant_cached_resources = lock.iter().filter(|resource| {
            if actual_response.is_network_error() {
                return resource.aborted.load(Ordering::Acquire) ||
                    *resource.body.lock() == ResponseBody::Empty;
            }
            resource.status == actual_response.status
        });

        for cached_resource in relevant_cached_resources {
            let mut awaiting_consumers = cached_resource.awaiting_body.lock();
            if awaiting_consumers.is_empty() {
                continue;
            }
            let to_send = if cached_resource.aborted.load(Ordering::Acquire) {
                // In the case of an aborted fetch,
                // wake-up all awaiting consumers.
                // Each will then start a new network request.
                // TODO: Wake-up only one consumer, and make it the producer on which others wait.
                Data::Cancelled
            } else {
                match *cached_resource.body.lock() {
                    ResponseBody::Done(_) | ResponseBody::Empty => Data::Done,
                    ResponseBody::Receiving(_) => {
                        continue;
                    },
                }
            };
            for done_sender in awaiting_consumers.drain(..) {
                let _ = done_sender.send(to_send.clone());
            }
        }
    }

    /// Returns descriptors for cache entries currently stored in this cache.
    pub(crate) fn cache_entry_descriptors(&self) -> Vec<CacheEntryDescriptor> {
        self.entries
            .iter()
            .map(|(key, _)| CacheEntryDescriptor::new(key.url.to_string()))
            .collect()
    }

    /// Clear the contents of this cache.
    pub(crate) fn clear(&self) {
        self.entries.clear();
        self.no_vary_search_index.write().clear();
        if let Some(disk_cache) = &self.disk_cache {
            disk_cache.clear();
        }
    }

    /// Return whether any `No-Vary-Search` entry is indexed for `request`'s base URL.
    pub(crate) fn has_no_vary_search_candidates(&self, request: &Request) -> bool {
        if pref!(network_http_cache_disabled) || request.method != Method::GET {
            return false;
        }
        let base = base_url_without_query(&request.current_url());
        self.no_vary_search_index.read().contains_key(&base)
    }

    /// Find an existing [`CacheKey`] whose cached resource matches `request` via `No-Vary-Search`.
    pub(crate) async fn find_no_vary_search_key(&self, request: &Request) -> Option<CacheKey> {
        if pref!(network_http_cache_disabled) || request.method != Method::GET {
            return None;
        }
        let request_url = request.current_url();
        let base = base_url_without_query(&request_url);
        let candidates = self.no_vary_search_index.read().get(&base)?.clone();

        for candidate_url in candidates.into_iter().rev() {
            if candidate_url == request_url {
                continue;
            }
            let candidate_key = CacheKey::from_url(candidate_url.clone());
            let Some(entry) = self.entries.get(&candidate_key) else {
                continue;
            };
            let cached_resources = entry.read().await;
            let matched = cached_resources.iter().any(|resource| {
                resource.can_be_used_to_answer(request) &&
                    NoVarySearch::from_headers(&resource.metadata.headers.read())
                        .is_some_and(|nvs| nvs.urls_match(&candidate_url, &request_url))
            });
            if matched {
                return Some(candidate_key);
            }
        }
        None
    }

    /// Insert a response for `request` into the cache (used by tests that need direct access).
    pub async fn store(&self, request: &Request, response: &Response) {
        let guard = self.get_or_guard(CacheKey::new(request)).await;
        guard.insert(request, response);
    }

    /// Try to construct a cached response for `request`.
    pub async fn construct_response(
        &self,
        request: &Request,
        done_chan: &mut DoneChannel,
    ) -> Option<Response> {
        if let Some(entry) = self.entries.get(&CacheKey::new(request)) {
            let cached_resources = entry.read().await;
            if let Some(cached) = construct_response(request, done_chan, cached_resources.as_slice())
            {
                return Some(cached.response);
            }
        }
        let nvs_key = self.find_no_vary_search_key(request).await?;
        let entry = self.entries.get(&nvs_key)?;
        let cached_resources = entry.read().await;
        construct_response(request, done_chan, cached_resources.as_slice())
            .map(|cached| cached.response)
    }

    /// Like [`construct_response`](Self::construct_response), but additionally
    /// reports the [`ValidationStatus`] of the constructed response.
    #[cfg(feature = "test-util")]
    pub async fn construct_response_freshness(
        &self,
        request: &Request,
        done_chan: &mut DoneChannel,
    ) -> Option<ValidationStatus> {
        if let Some(entry) = self.entries.get(&CacheKey::new(request)) {
            let cached_resources = entry.read().await;
            if let Some(cached) = construct_response(request, done_chan, cached_resources.as_slice())
            {
                return Some(cached.validation_status);
            }
        }
        let nvs_key = self.find_no_vary_search_key(request).await?;
        let entry = self.entries.get(&nvs_key)?;
        let cached_resources = entry.read().await;
        construct_response(request, done_chan, cached_resources.as_slice())
            .map(|cached| cached.validation_status)
    }

    /// Invalidate cache entries referenced by Location/Content-Location headers.
    pub(crate) async fn invalidate_related_urls(
        &self,
        request: &Request,
        response: &Response,
        skip_key: &CacheKey,
    ) {
        for header_name in &[header::LOCATION, header::CONTENT_LOCATION] {
            if let Some(location_url) = resolve_location_url(request, response, header_name.clone())
            {
                let location_key = CacheKey::from_url(location_url);
                if &location_key != skip_key {
                    self.invalidate_entry(&location_key).await;
                }
            }
        }
    }

    async fn invalidate_entry(&self, key: &CacheKey) {
        if let Some(entry) = self.entries.get(key) {
            let mut guarded_resources = entry.write().await;
            invalidate_cached_resources(guarded_resources.as_mut_slice());
        }
        if let Some(disk_cache) = &self.disk_cache {
            disk_cache.invalidate(key).await;
        }
    }

    /// If the value exist in the cache, return it. If the value does not exist, return a guard you can use to insert values in the cache.
    /// If the guard is alive, all other accesses to this function will block.
    #[servo_tracing::instrument(skip(self))]
    pub async fn get_or_guard(&self, entry_key: CacheKey) -> CachedResourcesOrGuard<'_> {
        let guard_or_value = self.entries.get_value_or_guard_async(&entry_key).await;
        if let Ok(value) = guard_or_value {
            let guard = value.clone().write_owned().await;
            return CachedResourcesOrGuard::Value(CachedResourceValueGuard {
                guard,
                entry: value,
                key: entry_key,
                disk_cache: self.disk_cache.clone(),
                no_vary_search_index: self.no_vary_search_index.clone(),
            });
        }
        let guard = guard_or_value.unwrap_err();

        if let Some(disk_cache) = &self.disk_cache {
            if let Some(response) = disk_cache.get(entry_key.clone()).await {
                if guard.insert(response.clone()).is_err() {
                    error!(
                        "Cache guard is invalid. This should not happen. Cache will be in inconsistent state."
                    );
                }
                let write_guard = response.clone().write_owned().await;
                CachedResourcesOrGuard::Value(CachedResourceValueGuard {
                    guard: write_guard,
                    entry: response,
                    key: entry_key,
                    disk_cache: self.disk_cache.clone(),
                    no_vary_search_index: self.no_vary_search_index.clone(),
                })
            } else {
                CachedResourcesOrGuard::Guard(CachedResourcePlaceholderGuard {
                    guard,
                    key: entry_key,
                    disk_cache: self.disk_cache.clone(),
                    no_vary_search_index: self.no_vary_search_index.clone(),
                })
            }
        } else {
            CachedResourcesOrGuard::Guard(CachedResourcePlaceholderGuard {
                guard,
                key: entry_key,
                disk_cache: None,
                no_vary_search_index: self.no_vary_search_index.clone(),
            })
        }
    }
}

/// Write guard around an existing cache entry, carrying disk cache write-through context.
pub struct CachedResourceValueGuard {
    guard: OwnedRwLockWriteGuard<Vec<CachedResource>>,
    entry: CacheEntry,
    key: CacheKey,
    disk_cache: Option<StdArc<DiskCache>>,
    no_vary_search_index: StdArc<ParkingLotRwLock<HashMap<String, Vec<ServoUrl>>>>,
}

impl Deref for CachedResourceValueGuard {
    type Target = Vec<CachedResource>;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl DerefMut for CachedResourceValueGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

/// Placeholder guard for inserting a new cache entry, carrying disk cache write-through context.
pub struct CachedResourcePlaceholderGuard<'a> {
    guard: QuickCachePlaceholderGuard<'a>,
    key: CacheKey,
    disk_cache: Option<StdArc<DiskCache>>,
    no_vary_search_index: StdArc<ParkingLotRwLock<HashMap<String, Vec<ServoUrl>>>>,
}

/// Spawn a write-through task to persist completed non-aborted resources to disk.
fn spawn_disk_write_through(
    disk_cache: Option<StdArc<DiskCache>>,
    key: CacheKey,
    entry: CacheEntry,
) {
    let Some(disk_cache) = disk_cache else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        const BACKOFF_MS: [u64; 5] = [20, 80, 250, 1000, 3000];
        let mut backoff_idx = 0;
        loop {
            let (has_done, has_pending) = {
                let guard = entry.read().await;
                let has_done = guard.iter().any(|r| r.is_done() && !r.is_aborted());
                let has_pending = guard.iter().any(|r| !r.is_done() && !r.is_aborted());
                (has_done, has_pending)
            };
            if !has_pending {
                if has_done {
                    disk_cache.store(key, entry).await;
                }
                return;
            }
            let Some(&delay_ms) = BACKOFF_MS.get(backoff_idx) else {
                if has_done {
                    disk_cache.store(key, entry).await;
                }
                return;
            };
            backoff_idx += 1;
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    });
}

/// Returns an writeable entry into the cache or a guard for insertint an entry
/// The guard will block other queries to the cache entry in both cases.
pub enum CachedResourcesOrGuard<'a> {
    /// The value of the resource in the cache.
    Value(CachedResourceValueGuard),
    /// A guard that blocks requests to the cache entry this guard is for.
    Guard(CachedResourcePlaceholderGuard<'a>),
}

fn has_explicit_freshness(response: &Response) -> bool {
    if let Some(directives) = response.headers.typed_get::<CacheControl>() {
        if directives.no_store() {
            return false;
        }
        if directives.max_age().is_some() || directives.s_max_age().is_some() {
            return true;
        }
    }
    response.headers.typed_get::<Expires>().is_some()
}

fn is_cacheable_unsafe_response(request: &Request, response: &Response) -> bool {
    matches!(request.method.as_str(), "POST" | "PATCH") &&
        response
            .status
            .try_code()
            .is_some_and(is_cacheable_by_default) &&
        has_explicit_freshness(response) &&
        resolve_location_url(request, response, header::CONTENT_LOCATION)
            .as_ref()
            .is_some_and(|url| *url == request.current_url())
}

fn record_no_vary_search_index(
    index: &ParkingLotRwLock<HashMap<String, Vec<ServoUrl>>>,
    url: &ServoUrl,
) {
    const MAX_NVS_URLS_PER_BASE: usize = 64;
    let base = base_url_without_query(url);
    let mut map = index.write();
    let urls = map.entry(base).or_default();
    if let Some(pos) = urls.iter().position(|u| u == url) {
        urls.remove(pos);
    }
    urls.push(url.clone());
    if urls.len() > MAX_NVS_URLS_PER_BASE {
        let excess = urls.len() - MAX_NVS_URLS_PER_BASE;
        urls.drain(..excess);
    }
}

impl<'a> CachedResourcesOrGuard<'a> {
    /// Insert into the cache according to http spec
    pub fn insert(self, request: &Request, response: &Response) {
        if pref!(network_http_cache_disabled) {
            return;
        }

        if request.method != Method::GET && !is_cacheable_unsafe_response(request, response) {
            return;
        }
        if request.headers.contains_key(header::AUTHORIZATION) {
            // https://tools.ietf.org/html/rfc7234#section-3.1
            // A shared cache MUST NOT use a cached response
            // to a request with an Authorization header field
            //
            // TODO: unless a cache directive that allows such
            // responses to be stored is present in the response.
            return;
        };
        let Ok(metadata): Result<Metadata, _> = response.metadata().map(Into::into) else {
            return;
        };
        if !response_is_cacheable(&metadata) {
            return;
        }
        let expiry = get_response_expiry(response);
        let stale_while_revalidate = get_stale_while_revalidate(&response.headers);
        let include_credentials = request_includes_credentials(request);
        let network_partition_key = network_partition_key_for_request(request);
        let has_no_vary_search =
            request.method == Method::GET && NoVarySearch::from_headers(&response.headers).is_some();
        let cacheable_metadata = CachedMetadata {
            headers: Arc::new(ParkingLotRwLock::new(Serde(response.headers.clone()))),
            final_url: metadata.final_url,
            content_type: metadata.content_type,
            charset: metadata.charset,
            status: metadata.status,
        };
        let entry_resource = CachedResource {
            request_headers: Serde(request.headers.clone()),
            include_credentials,
            network_partition_key: network_partition_key.clone(),
            body: response.body.clone(),
            aborted: response.aborted.clone(),
            awaiting_body: Arc::new(ParkingLotMutex::new(vec![])),
            metadata: cacheable_metadata,
            location_url: response.location_url.clone(),
            status: response.status.clone(),
            url_list: response.url_list.clone(),
            expires: expiry,
            stale_while_revalidate,
            revalidating: StdArc::new(AtomicBool::new(false)),
            persisted_to_disk: StdArc::new(AtomicBool::new(false)),
            last_validated: SystemTime::now(),
        };

        match self {
            CachedResourcesOrGuard::Value(mut value_guard) => {
                // Ensure that any existing complete response is replaced by the new
                // complete response if the two responses match according to the fields
                // named in the `Vary` header and the cache partition keys.
                if response.status == StatusCode::OK {
                    value_guard.guard.retain(|cached_resource| {
                        cached_resource.status != StatusCode::OK ||
                            !cached_resource.is_done() ||
                            !cached_resource.vary_header_matches(&request.headers) ||
                            cached_resource.include_credentials != include_credentials ||
                            cached_resource.network_partition_key != network_partition_key
                    });
                }

                value_guard.guard.push(entry_resource);
                drop(value_guard.guard);
                if has_no_vary_search {
                    record_no_vary_search_index(
                        &value_guard.no_vary_search_index,
                        &value_guard.key.url,
                    );
                }
                spawn_disk_write_through(
                    value_guard.disk_cache,
                    value_guard.key,
                    value_guard.entry,
                );
            },
            CachedResourcesOrGuard::Guard(placeholder) => {
                let entry = std::sync::Arc::new(TokioRwLock::new(vec![entry_resource]));
                if placeholder.guard.insert(entry.clone()).is_err() {
                    error!("Could not insert into cache");
                } else {
                    if has_no_vary_search {
                        record_no_vary_search_index(
                            &placeholder.no_vary_search_index,
                            &placeholder.key.url,
                        );
                    }
                    spawn_disk_write_through(placeholder.disk_cache, placeholder.key, entry);
                }
            },
        }
    }

    /// Refreshes a stored entry on `304 Not Modified` and spawns asynchronous write-through
    /// to `http_cache.sqlite3` so updated expiry/ETag metadata persists across restarts.
    pub fn refresh_and_persist(
        self,
        request: &Request,
        response: Response,
        done_chan: &mut DoneChannel,
    ) -> Option<Response> {
        match self {
            CachedResourcesOrGuard::Value(mut value_guard) => {
                let refreshed = refresh(request, response, done_chan, &mut value_guard.guard);
                drop(value_guard.guard);
                if refreshed.is_some() {
                    spawn_disk_write_through(
                        value_guard.disk_cache,
                        value_guard.key,
                        value_guard.entry,
                    );
                }
                refreshed
            },
            CachedResourcesOrGuard::Guard(_) => None,
        }
    }

    /// If the guard is a value, return it as a mut reference. If the guard is a guard, return None
    pub fn try_as_mut(&mut self) -> Option<&mut Vec<CachedResource>> {
        match self {
            CachedResourcesOrGuard::Value(value_guard) => Some(&mut *value_guard.guard),
            CachedResourcesOrGuard::Guard(_) => None,
        }
    }
}

#[cfg(test)]
mod immutable_and_refresh_tests {
    use http::HeaderValue;
    use net_traits::ResourceTimingType;
    use net_traits::blob_url_store::UrlWithBlobClaim;
    use net_traits::request::{Referrer, RequestBuilder};

    use super::*;

    fn make_immutable_cached_resource(url: &ServoUrl, max_age_secs: u64) -> CachedResource {
        let mut resource = CachedResource::new_for_test(url.clone(), b"immutable-body".to_vec());
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_str(&format!("public, max-age={max_age_secs}, immutable"))
                .expect("valid cache-control"),
        );
        *resource.metadata.headers.write() = Serde(headers);
        resource.expires = ApproxDuration::from_secs(max_age_secs);
        resource.last_validated = SystemTime::now();
        resource
    }

    #[test]
    fn immutable_fresh_skips_revalidation_on_soft_reload_without_breaking_explicit_no_cache() {
        let url = ServoUrl::parse("https://example.com/static/app.hash.js").expect("url");
        let cached = vec![make_immutable_cached_resource(&url, 31_536_000)];

        // 1. Soft reload with `Cache-Control: max-age=0` on `CacheMode::Default`: must stay Valid.
        let mut soft_reload_req = RequestBuilder::new(
            None,
            UrlWithBlobClaim::from_url_without_having_claimed_blob(url.clone()),
            Referrer::NoReferrer,
        )
        .build();
        soft_reload_req
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
        let res = construct_response(&soft_reload_req, &mut None, &cached).expect("cached");
        assert_eq!(res.validation_status, ValidationStatus::Valid);

        // 2. Reload navigation with `CacheMode::NoCache`: must stay Valid for fresh immutable.
        let mut reload_nav_req = RequestBuilder::new(
            None,
            UrlWithBlobClaim::from_url_without_having_claimed_blob(url.clone()),
            Referrer::NoReferrer,
        )
        .cache_mode(CacheMode::NoCache)
        .build();
        reload_nav_req.reload_navigation = true;
        reload_nav_req
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
        let res = construct_response(&reload_nav_req, &mut None, &cached).expect("cached");
        assert_eq!(res.validation_status, ValidationStatus::Valid);

        // 3. Explicit JS `fetch(..., { cache: "no-cache" })` (non-reload): still demands revalidation.
        let mut explicit_no_cache = RequestBuilder::new(
            None,
            UrlWithBlobClaim::from_url_without_having_claimed_blob(url.clone()),
            Referrer::NoReferrer,
        )
        .cache_mode(CacheMode::NoCache)
        .build();
        explicit_no_cache
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
        let res = construct_response(&explicit_no_cache, &mut None, &cached).expect("cached");
        assert_eq!(
            res.validation_status,
            ValidationStatus::Stale {
                revalidate_in_background: false,
            }
        );

        // 4. Explicit request `Cache-Control: no-cache` header: demands revalidation.
        let mut req_cc_no_cache = RequestBuilder::new(
            None,
            UrlWithBlobClaim::from_url_without_having_claimed_blob(url.clone()),
            Referrer::NoReferrer,
        )
        .build();
        req_cc_no_cache
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        let res = construct_response(&req_cc_no_cache, &mut None, &cached).expect("cached");
        assert_eq!(
            res.validation_status,
            ValidationStatus::Stale {
                revalidate_in_background: false,
            }
        );
    }

    #[tokio::test]
    async fn refresh_and_persist_updates_headers_and_clears_stale_persisted_flag() {
        let url = ServoUrl::parse("https://example.com/app.js").expect("url");
        let req = RequestBuilder::new(
            None,
            UrlWithBlobClaim::from_url_without_having_claimed_blob(url.clone()),
            Referrer::NoReferrer,
        )
        .build();
        let cache = HttpCache::new(HttpCacheAssignment::Private);

        let mut initial = Response::new(url.clone(), ResourceFetchTiming::new(ResourceTimingType::Resource));
        initial
            .headers
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("max-age=0"));
        initial
            .headers
            .insert(header::ETAG, HeaderValue::from_static("\"v1\""));
        *initial.body.lock() = ResponseBody::Done(b"console.log(1);".to_vec());
        cache.store(&req, &initial).await;

        let mut not_modified = Response::new(url, ResourceFetchTiming::new(ResourceTimingType::Resource));
        not_modified.status = StatusCode::NOT_MODIFIED.into();
        not_modified.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("max-age=3600"),
        );
        not_modified
            .headers
            .insert(header::ETAG, HeaderValue::from_static("\"v2\""));

        let guard = cache.get_or_guard(CacheKey::new(&req)).await;
        let refreshed = guard
            .refresh_and_persist(&req, not_modified, &mut None)
            .expect("304 should refresh stored entry");
        assert_eq!(
            refreshed.headers.get(header::ETAG),
            Some(&HeaderValue::from_static("\"v2\""))
        );
    }
}
