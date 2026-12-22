/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::path::PathBuf;
use std::thread;

use log::{debug, warn};
use net_traits::pub_domains::registered_domain_name;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender};
use servo_base::{read_json_from_file, write_json_to_file};
use servo_url::{ImmutableOrigin, ServoUrl};
use storage_traits::cache_storage::{
    CacheQueryParams, CacheStorageThreadHandle, CacheStorageThreadMessage,
    CacheStorageThreadResponse, CachedHttpEntry,
};
use storage_traits::webstorage_thread::OriginDescriptor;

const MAX_CACHE_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHE_ORIGIN_BYTES: usize = 64 * 1024 * 1024;
const CACHE_STORAGE_FILE: &str = "caches_v1.json";

#[derive(Default, Deserialize, Serialize)]
struct PersistedCacheStorage {
    origins: Vec<(ImmutableOrigin, Vec<(String, Vec<CachedHttpEntry>)>)>,
}

fn trim_http_whitespace(bytes: &[u8]) -> &[u8] {
    let is_http_ws = |b: &u8| matches!(*b, b' ' | b'\t' | b'\r' | b'\n');
    let start = bytes.iter().position(|b| !is_http_ws(b)).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !is_http_ws(b))
        .map_or(start, |idx| idx + 1);
    &bytes[start..end]
}

fn trim_http_whitespace_str(value: &str) -> &str {
    value.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n'))
}

fn combined_header_value(headers: &[(String, Vec<u8>)], name: &str) -> Option<Vec<u8>> {
    let mut combined: Option<Vec<u8>> = None;
    for (header_name, header_value) in headers {
        if header_name.eq_ignore_ascii_case(name) {
            let trimmed = trim_http_whitespace(header_value);
            match &mut combined {
                Some(buf) => {
                    buf.extend_from_slice(b", ");
                    buf.extend_from_slice(trimmed);
                },
                None => {
                    combined = Some(trimmed.to_vec());
                },
            }
        }
    }
    combined
}

fn normalize_url_for_cache(raw: &str, ignore_search: bool) -> String {
    if let Ok(mut parsed) = ServoUrl::parse(raw) {
        parsed.set_fragment(None);
        if ignore_search {
            parsed.as_mut_url().set_query(None);
        }
        return parsed.into_string();
    }

    let without_fragment = raw.split('#').next().unwrap_or(raw);
    if ignore_search {
        without_fragment
            .split('?')
            .next()
            .unwrap_or(without_fragment)
            .to_owned()
    } else {
        without_fragment.to_owned()
    }
}

fn entry_size_bytes(entry: &CachedHttpEntry) -> usize {
    let req_headers_bytes: usize = entry
        .request_headers
        .iter()
        .map(|(k, v)| k.len() + v.len())
        .sum();
    let resp_headers_bytes: usize = entry
        .response_headers
        .iter()
        .map(|(k, v)| k.len() + v.len())
        .sum();
    entry.request_url.len() +
        entry.request_method.len() +
        req_headers_bytes +
        entry.response_url.len() +
        entry.response_status_text.len() +
        resp_headers_bytes +
        entry.response_body.len()
}

fn request_matches_cached(
    entry: &CachedHttpEntry,
    request_url: &str,
    request_method: &str,
    request_headers: &[(String, Vec<u8>)],
    query: CacheQueryParams,
) -> bool {
    if !query.ignore_method && !entry.request_method.eq_ignore_ascii_case(request_method) {
        return false;
    }

    if normalize_url_for_cache(&entry.request_url, query.ignore_search) !=
        normalize_url_for_cache(request_url, query.ignore_search)
    {
        return false;
    }

    if query.ignore_vary {
        return true;
    }

    let Some(vary_bytes) = combined_header_value(&entry.response_headers, "vary") else {
        return true;
    };
    let vary_str = String::from_utf8_lossy(&vary_bytes);
    for raw_field in vary_str.split(',') {
        let field = trim_http_whitespace_str(raw_field);
        if field.is_empty() {
            continue;
        }
        if field == "*" {
            return false;
        }
        let incoming_val = combined_header_value(request_headers, field);
        let cached_val = combined_header_value(&entry.request_headers, field);
        if incoming_val != cached_val {
            return false;
        }
    }

    true
}

fn origin_matches_sites(origin: &ImmutableOrigin, sites: &[String]) -> bool {
    if !origin.is_tuple() {
        return false;
    }
    let Ok(url) = ServoUrl::parse(&origin.ascii_serialization()) else {
        return false;
    };
    if let Some(domain) = registered_domain_name(&url) {
        let domain_str = domain.to_string();
        return sites
            .iter()
            .any(|site| site.eq_ignore_ascii_case(&domain_str));
    }
    url.host_str().is_some_and(|host| {
        sites.iter().any(|site| site.eq_ignore_ascii_case(host))
    })
}

trait CacheStorageEngine {
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    fn has_cache(&mut self, origin: ImmutableOrigin, cache_name: &str) -> Result<bool, String>;

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    fn open_cache(&mut self, origin: ImmutableOrigin, cache_name: String) -> Result<u64, String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-keys>
    fn storage_keys(&mut self, origin: ImmutableOrigin) -> Result<Vec<String>, String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-match>
    #[expect(clippy::too_many_arguments)]
    fn storage_match(
        &mut self,
        origin: ImmutableOrigin,
        request_url: &str,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
        cache_name: Option<&str>,
    ) -> Result<Option<CachedHttpEntry>, String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-match>
    #[expect(clippy::too_many_arguments)]
    fn match_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        request_url: &str,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
    ) -> Result<Option<CachedHttpEntry>, String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
    #[expect(clippy::too_many_arguments)]
    fn match_all(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        request_url: Option<&str>,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
    ) -> Result<Vec<CachedHttpEntry>, String>;

    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations-algorithm>
    fn put(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        entries: Vec<CachedHttpEntry>,
    ) -> Result<(), String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
    #[expect(clippy::too_many_arguments)]
    fn delete(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        request_url: &str,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
    ) -> Result<bool, String>;

    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    #[expect(clippy::too_many_arguments)]
    fn keys(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        request_url: Option<&str>,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
    ) -> Result<Vec<CachedHttpEntry>, String>;

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    fn delete_cache(&mut self, origin: ImmutableOrigin, cache_name: &str) -> Result<bool, String>;

    fn clear_data_for_sites(&mut self, sites: &[String]);

    fn clear_all(&mut self);

    fn list_origins(&self) -> Vec<OriginDescriptor>;

    fn origin_usage(&self, origin: &ImmutableOrigin) -> u64;
}

pub struct MemCacheStorageEngine {
    /// Per-origin ordered list of active `(cache_name, cache_id)` preserving insertion order.
    origins: HashMap<ImmutableOrigin, Vec<(String, u64)>>,
    /// Cache entries keyed by `cache_id`, allowing deleted ("doomed") caches to remain accessible
    /// to existing `Cache` objects without staying visible in `origins`.
    caches: HashMap<u64, Vec<CachedHttpEntry>>,
    next_cache_id: u64,
    persist_dir: Option<PathBuf>,
}

impl MemCacheStorageEngine {
    fn new(persist_dir: Option<PathBuf>) -> Self {
        let mut origins = HashMap::new();
        let mut caches = HashMap::new();
        let mut next_cache_id: u64 = 1;
        if let Some(ref dir) = persist_dir {
            let file_path = dir.join(CACHE_STORAGE_FILE);
            if file_path.exists() {
                let mut persisted = PersistedCacheStorage::default();
                read_json_from_file(&mut persisted, dir, CACHE_STORAGE_FILE);
                for (origin, named_caches) in persisted.origins {
                    let mut active = Vec::with_capacity(named_caches.len());
                    for (name, entries) in named_caches {
                        let id = next_cache_id;
                        next_cache_id = id.wrapping_add(1).max(1);
                        caches.insert(id, entries);
                        active.push((name, id));
                    }
                    origins.insert(origin, active);
                }
            }
        }
        Self {
            origins,
            caches,
            next_cache_id,
            persist_dir,
        }
    }

    fn allocate_cache_id(&mut self) -> u64 {
        let mut id = self.next_cache_id;
        while self.caches.contains_key(&id) {
            id = id.wrapping_add(1).max(1);
        }
        self.next_cache_id = id.wrapping_add(1).max(1);
        id
    }

    fn persist(&self) {
        let Some(ref dir) = self.persist_dir else {
            return;
        };
        let snapshot = PersistedCacheStorage {
            origins: self
                .origins
                .iter()
                .map(|(origin, active)| {
                    let named_caches = active
                        .iter()
                        .map(|(name, id)| {
                            (
                                name.clone(),
                                self.caches.get(id).cloned().unwrap_or_default(),
                            )
                        })
                        .collect();
                    (origin.clone(), named_caches)
                })
                .collect(),
        };
        write_json_to_file(&snapshot, dir, CACHE_STORAGE_FILE);
    }

    fn resolve_cache_id(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
    ) -> Option<u64> {
        if let Some(id) = cache_id {
            return self.caches.contains_key(&id).then_some(id);
        }
        self.origins
            .get(origin)?
            .iter()
            .find(|(name, _)| name == cache_name)
            .map(|(_, id)| *id)
    }

    fn is_cache_active(&self, origin: &ImmutableOrigin, cache_id: u64) -> bool {
        self.origins
            .get(origin)
            .is_some_and(|active| active.iter().any(|(_, id)| *id == cache_id))
    }

    fn cache_entries(
        &self,
        origin: &ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
    ) -> Option<&[CachedHttpEntry]> {
        let id = self.resolve_cache_id(origin, cache_name, cache_id)?;
        self.caches.get(&id).map(Vec::as_slice)
    }
}

impl CacheStorageEngine for MemCacheStorageEngine {
    fn has_cache(&mut self, origin: ImmutableOrigin, cache_name: &str) -> Result<bool, String> {
        Ok(self.resolve_cache_id(&origin, cache_name, None).is_some())
    }

    fn open_cache(&mut self, origin: ImmutableOrigin, cache_name: String) -> Result<u64, String> {
        if let Some((_, existing_id)) = self
            .origins
            .get(&origin)
            .and_then(|active| active.iter().find(|(name, _)| name == &cache_name))
        {
            return Ok(*existing_id);
        }
        let id = self.allocate_cache_id();
        self.caches.insert(id, Vec::new());
        self.origins.entry(origin).or_default().push((cache_name, id));
        self.persist();
        Ok(id)
    }

    fn storage_keys(&mut self, origin: ImmutableOrigin) -> Result<Vec<String>, String> {
        Ok(self
            .origins
            .get(&origin)
            .map(|caches| caches.iter().map(|(name, _)| name.clone()).collect())
            .unwrap_or_default())
    }

    fn storage_match(
        &mut self,
        origin: ImmutableOrigin,
        request_url: &str,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
        cache_name: Option<&str>,
    ) -> Result<Option<CachedHttpEntry>, String> {
        let Some(caches) = self.origins.get(&origin) else {
            return Ok(None);
        };

        if let Some(target_name) = cache_name {
            let Some((_, id)) = caches.iter().find(|(name, _)| name == target_name) else {
                return Ok(None);
            };
            let Some(entries) = self.caches.get(id) else {
                return Ok(None);
            };
            return Ok(entries
                .iter()
                .find(|entry| {
                    request_matches_cached(entry, request_url, request_method, request_headers, query)
                })
                .cloned());
        }

        for (_, id) in caches {
            let Some(entries) = self.caches.get(id) else {
                continue;
            };
            if let Some(matched) = entries.iter().find(|entry| {
                request_matches_cached(entry, request_url, request_method, request_headers, query)
            }) {
                return Ok(Some(matched.clone()));
            }
        }
        Ok(None)
    }

    fn match_cache(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        request_url: &str,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
    ) -> Result<Option<CachedHttpEntry>, String> {
        let Some(entries) = self.cache_entries(&origin, cache_name, cache_id) else {
            return Ok(None);
        };
        Ok(entries
            .iter()
            .find(|entry| {
                request_matches_cached(entry, request_url, request_method, request_headers, query)
            })
            .cloned())
    }

    fn match_all(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        request_url: Option<&str>,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
    ) -> Result<Vec<CachedHttpEntry>, String> {
        let Some(entries) = self.cache_entries(&origin, cache_name, cache_id) else {
            return Ok(Vec::new());
        };
        match request_url {
            None => Ok(entries.to_vec()),
            Some(url) => Ok(entries
                .iter()
                .filter(|entry| {
                    request_matches_cached(entry, url, request_method, request_headers, query)
                })
                .cloned()
                .collect()),
        }
    }

    fn put(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        entries: Vec<CachedHttpEntry>,
    ) -> Result<(), String> {
        for entry in &entries {
            if entry_size_bytes(entry) > MAX_CACHE_ENTRY_BYTES {
                return Err("QuotaExceededError".to_owned());
            }
        }

        for (idx, entry) in entries.iter().enumerate() {
            for other in &entries[idx + 1..] {
                if request_matches_cached(
                    entry,
                    &other.request_url,
                    &other.request_method,
                    &other.request_headers,
                    CacheQueryParams {
                        ignore_search: false,
                        ignore_method: false,
                        ignore_vary: false,
                    },
                ) {
                    return Err("InvalidStateError".to_owned());
                }
            }
        }

        let Some(target_id) = self.resolve_cache_id(&origin, cache_name, cache_id) else {
            return Ok(());
        };

        let mut updated_entries = self
            .caches
            .get(&target_id)
            .cloned()
            .unwrap_or_default();
        for entry in entries {
            let url = entry.request_url.clone();
            let method = entry.request_method.clone();
            let headers = entry.request_headers.clone();
            updated_entries.retain(|existing| {
                !request_matches_cached(
                    existing,
                    &url,
                    &method,
                    &headers,
                    CacheQueryParams {
                        ignore_search: false,
                        ignore_method: false,
                        ignore_vary: false,
                    },
                )
            });
            updated_entries.push(entry);
        }

        let is_active = self.is_cache_active(&origin, target_id);
        let other_caches_bytes: usize = self
            .origins
            .get(&origin)
            .map(|active| {
                active
                    .iter()
                    .filter(|(_, id)| *id != target_id)
                    .filter_map(|(_, id)| self.caches.get(id))
                    .flat_map(|list| list.iter())
                    .map(entry_size_bytes)
                    .sum()
            })
            .unwrap_or(0);
        let updated_cache_bytes: usize = updated_entries.iter().map(entry_size_bytes).sum();
        if other_caches_bytes.saturating_add(updated_cache_bytes) > MAX_CACHE_ORIGIN_BYTES {
            return Err("QuotaExceededError".to_owned());
        }

        self.caches.insert(target_id, updated_entries);
        if is_active {
            self.persist();
        }
        Ok(())
    }

    fn delete(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        request_url: &str,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
    ) -> Result<bool, String> {
        let Some(target_id) = self.resolve_cache_id(&origin, cache_name, cache_id) else {
            return Ok(false);
        };
        let is_active = self.is_cache_active(&origin, target_id);
        let Some(entries) = self.caches.get_mut(&target_id) else {
            return Ok(false);
        };

        let before = entries.len();
        entries.retain(|entry| {
            !request_matches_cached(entry, request_url, request_method, request_headers, query)
        });
        let removed = entries.len() != before;
        if removed && is_active {
            self.persist();
        }
        Ok(removed)
    }

    fn keys(
        &mut self,
        origin: ImmutableOrigin,
        cache_name: &str,
        cache_id: Option<u64>,
        request_url: Option<&str>,
        request_method: &str,
        request_headers: &[(String, Vec<u8>)],
        query: CacheQueryParams,
    ) -> Result<Vec<CachedHttpEntry>, String> {
        self.match_all(
            origin,
            cache_name,
            cache_id,
            request_url,
            request_method,
            request_headers,
            query,
        )
    }

    fn delete_cache(&mut self, origin: ImmutableOrigin, cache_name: &str) -> Result<bool, String> {
        let Some(caches) = self.origins.get_mut(&origin) else {
            return Ok(false);
        };
        let Some(idx) = caches.iter().position(|(name, _)| name == cache_name) else {
            return Ok(false);
        };
        caches.remove(idx);
        if caches.is_empty() {
            self.origins.remove(&origin);
        }
        self.persist();
        Ok(true)
    }

    fn clear_data_for_sites(&mut self, sites: &[String]) {
        if sites.is_empty() {
            return;
        }
        let mut removed_ids = Vec::new();
        self.origins.retain(|origin, active| {
            if origin_matches_sites(origin, sites) {
                removed_ids.extend(active.iter().map(|(_, id)| *id));
                false
            } else {
                true
            }
        });
        if !removed_ids.is_empty() {
            for id in removed_ids {
                self.caches.remove(&id);
            }
            self.persist();
        }
    }

    fn clear_all(&mut self) {
        if self.origins.is_empty() && self.caches.is_empty() {
            return;
        }
        self.origins.clear();
        self.caches.clear();
        self.persist();
    }

    fn list_origins(&self) -> Vec<OriginDescriptor> {
        self.origins
            .keys()
            .filter(|origin| origin.is_tuple())
            .map(|origin| OriginDescriptor::new(origin.ascii_serialization().into_owned()))
            .collect()
    }

    fn origin_usage(&self, origin: &ImmutableOrigin) -> u64 {
        self.origins
            .get(origin)
            .map(|active| {
                active
                    .iter()
                    .filter_map(|(_, id)| self.caches.get(id))
                    .flat_map(|list| list.iter())
                    .map(|entry| entry_size_bytes(entry) as u64)
                    .sum()
            })
            .unwrap_or(0)
    }
}

pub trait CacheStorageThreadFactory {
    fn new(config_dir: Option<PathBuf>, temporary_storage: bool) -> Self;
}

impl CacheStorageThreadFactory for CacheStorageThreadHandle {
    fn new(config_dir: Option<PathBuf>, temporary_storage: bool) -> CacheStorageThreadHandle {
        let (generic_sender, generic_receiver) = generic_channel::channel().unwrap();
        let mut temp_dir: Option<tempfile::TempDir> = None;
        let persist_dir = if temporary_storage {
            None
        } else {
            let base_dir = config_dir
                .unwrap_or_else(|| {
                    let tmp_dir = tempfile::tempdir().unwrap();
                    let path = tmp_dir.path().to_path_buf();
                    temp_dir = Some(tmp_dir);
                    path
                })
                .join("cachestorage");
            let storage_dir = base_dir.join("default_v1");
            if let Err(error) = std::fs::create_dir_all(&storage_dir) {
                warn!(
                    "Failed to create CacheStorage storage directory {:?}: {error:?}",
                    storage_dir
                );
            }
            Some(storage_dir)
        };
        let sender_clone = generic_sender.clone();
        thread::Builder::new()
            .name("CacheStorageThread".to_owned())
            .spawn(move || {
                // Keep temp_dir alive until the thread finishes shutting down.
                let _temp_dir = temp_dir;
                let exit_sender = {
                    let engine = MemCacheStorageEngine::new(persist_dir);
                    let cache_storage_thread =
                        CacheStorageThread::new(sender_clone, generic_receiver, engine);
                    cache_storage_thread.start()
                };
                drop(_temp_dir);
                if let Some(sender) = exit_sender {
                    let _ = sender.send(());
                }
            })
            .expect("Thread spawning failed");

        CacheStorageThreadHandle::new(generic_sender)
    }
}

struct CacheStorageThread<E: CacheStorageEngine> {
    receiver: GenericReceiver<CacheStorageThreadMessage>,
    _sender: GenericSender<CacheStorageThreadMessage>,
    engine: E,
}

impl<E> CacheStorageThread<E>
where
    E: CacheStorageEngine,
{
    pub fn new(
        _sender: GenericSender<CacheStorageThreadMessage>,
        receiver: GenericReceiver<CacheStorageThreadMessage>,
        engine: E,
    ) -> CacheStorageThread<E> {
        CacheStorageThread {
            _sender,
            receiver,
            engine,
        }
    }

    pub fn start(mut self) -> Option<GenericSender<()>> {
        while let Ok(message) = self.receiver.recv() {
            match message {
                CacheStorageThreadMessage::HasCache {
                    op_id,
                    cache_name,
                    callback,
                    proxy: _,
                    origin,
                } => {
                    let result = self.engine.has_cache(origin, &cache_name);
                    if callback
                        .send(CacheStorageThreadResponse::HasCacheResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for HasCache message.");
                    }
                },
                CacheStorageThreadMessage::OpenCache {
                    op_id,
                    cache_name,
                    callback,
                    proxy: _,
                    origin,
                } => {
                    let (result, cache_id) = match self.engine.open_cache(origin, cache_name.clone()) {
                        Ok(id) => (Ok(()), Some(id)),
                        Err(err) => (Err(err), None),
                    };
                    if callback
                        .send(CacheStorageThreadResponse::OpenCacheResult {
                            op_id,
                            result,
                            cache_name,
                            cache_id,
                        })
                        .is_err()
                    {
                        debug!("Failed to send response to script for OpenCache message.");
                    }
                },
                CacheStorageThreadMessage::StorageKeys {
                    op_id,
                    callback,
                    origin,
                } => {
                    let result = self.engine.storage_keys(origin);
                    if callback
                        .send(CacheStorageThreadResponse::StorageKeysResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for StorageKeys message.");
                    }
                },
                CacheStorageThreadMessage::StorageMatch {
                    op_id,
                    request_url,
                    request_method,
                    request_headers,
                    query,
                    cache_name,
                    callback,
                    origin,
                } => {
                    let result = self.engine.storage_match(
                        origin,
                        &request_url,
                        &request_method,
                        &request_headers,
                        query,
                        cache_name.as_deref(),
                    );
                    if callback
                        .send(CacheStorageThreadResponse::MatchResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for StorageMatch message.");
                    }
                },
                CacheStorageThreadMessage::Match {
                    op_id,
                    cache_name,
                    cache_id,
                    request_url,
                    request_method,
                    request_headers,
                    query,
                    callback,
                    origin,
                } => {
                    let result = self.engine.match_cache(
                        origin,
                        &cache_name,
                        cache_id,
                        &request_url,
                        &request_method,
                        &request_headers,
                        query,
                    );
                    if callback
                        .send(CacheStorageThreadResponse::MatchResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for Match message.");
                    }
                },
                CacheStorageThreadMessage::MatchAll {
                    op_id,
                    cache_name,
                    cache_id,
                    request_url,
                    request_method,
                    request_headers,
                    query,
                    callback,
                    origin,
                } => {
                    let result = self.engine.match_all(
                        origin,
                        &cache_name,
                        cache_id,
                        request_url.as_deref(),
                        &request_method,
                        &request_headers,
                        query,
                    );
                    if callback
                        .send(CacheStorageThreadResponse::MatchAllResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for MatchAll message.");
                    }
                },
                CacheStorageThreadMessage::Put {
                    op_id,
                    cache_name,
                    cache_id,
                    entries,
                    callback,
                    origin,
                } => {
                    let result = self.engine.put(origin, &cache_name, cache_id, entries);
                    if callback
                        .send(CacheStorageThreadResponse::PutResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for Put message.");
                    }
                },
                CacheStorageThreadMessage::Delete {
                    op_id,
                    cache_name,
                    cache_id,
                    request_url,
                    request_method,
                    request_headers,
                    query,
                    callback,
                    origin,
                } => {
                    let result = self.engine.delete(
                        origin,
                        &cache_name,
                        cache_id,
                        &request_url,
                        &request_method,
                        &request_headers,
                        query,
                    );
                    if callback
                        .send(CacheStorageThreadResponse::DeleteResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for Delete message.");
                    }
                },
                CacheStorageThreadMessage::Keys {
                    op_id,
                    cache_name,
                    cache_id,
                    request_url,
                    request_method,
                    request_headers,
                    query,
                    callback,
                    origin,
                } => {
                    let result = self.engine.keys(
                        origin,
                        &cache_name,
                        cache_id,
                        request_url.as_deref(),
                        &request_method,
                        &request_headers,
                        query,
                    );
                    if callback
                        .send(CacheStorageThreadResponse::KeysResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for Keys message.");
                    }
                },
                CacheStorageThreadMessage::DeleteCache {
                    op_id,
                    cache_name,
                    callback,
                    proxy: _,
                    origin,
                } => {
                    let result = self.engine.delete_cache(origin, &cache_name);
                    if callback
                        .send(CacheStorageThreadResponse::DeleteCacheResult { op_id, result })
                        .is_err()
                    {
                        debug!("Failed to send response to script for DeleteCache message.");
                    }
                },
                CacheStorageThreadMessage::ClearDataForSites { sites, sender } => {
                    self.engine.clear_data_for_sites(&sites);
                    let _ = sender.send(());
                },
                CacheStorageThreadMessage::ClearAll { sender } => {
                    self.engine.clear_all();
                    let _ = sender.send(());
                },
                CacheStorageThreadMessage::ListOrigins { sender } => {
                    let _ = sender.send(self.engine.list_origins());
                },
                CacheStorageThreadMessage::OriginUsage { origin, sender } => {
                    let _ = sender.send(self.engine.origin_usage(&origin));
                },
                CacheStorageThreadMessage::Exit(sender) => {
                    return Some(sender);
                },
            }
        }
        None
    }
}
