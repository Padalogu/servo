/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::{Deref, DerefMut};

use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::{GenericCallback, GenericSender};
use servo_url::ImmutableOrigin;

use crate::client_storage::StorageProxyMap;
use crate::webstorage_thread::OriginDescriptor;

#[derive(Debug, Deserialize, Serialize)]
pub enum CacheStorageError<T> {
    Internal(T),
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CacheStorageThreadHandle {
    sender: GenericSender<CacheStorageThreadMessage>,
}

impl CacheStorageThreadHandle {
    pub fn new(sender: GenericSender<CacheStorageThreadMessage>) -> Self {
        CacheStorageThreadHandle { sender }
    }
}

impl From<CacheStorageThreadHandle> for GenericSender<CacheStorageThreadMessage> {
    fn from(handle: CacheStorageThreadHandle) -> Self {
        handle.sender
    }
}

impl From<GenericSender<CacheStorageThreadMessage>> for CacheStorageThreadHandle {
    fn from(sender: GenericSender<CacheStorageThreadMessage>) -> Self {
        CacheStorageThreadHandle::new(sender)
    }
}

impl Deref for CacheStorageThreadHandle {
    type Target = GenericSender<CacheStorageThreadMessage>;

    fn deref(&self) -> &Self::Target {
        &self.sender
    }
}

impl DerefMut for CacheStorageThreadHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sender
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Eq, Serialize)]
pub struct CacheQueryParams {
    pub ignore_search: bool,
    pub ignore_method: bool,
    pub ignore_vary: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Eq, Serialize)]
pub enum CachedResponseType {
    Basic,
    Cors,
    #[default]
    Default,
    Error,
    Opaque,
    Opaqueredirect,
}

fn default_response_has_body() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct CachedHttpEntry {
    pub request_url: String,
    pub request_method: String,
    pub request_headers: Vec<(String, Vec<u8>)>,
    #[serde(default)]
    pub request_reload_navigation: bool,
    #[serde(default)]
    pub request_history_navigation: bool,
    pub response_url: String,
    pub response_status: u16,
    pub response_status_text: Vec<u8>,
    pub response_headers: Vec<(String, Vec<u8>)>,
    pub response_body: Vec<u8>,
    #[serde(default)]
    pub response_type: CachedResponseType,
    #[serde(default = "default_response_has_body")]
    pub response_has_body: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageThreadMessage {
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    HasCache {
        op_id: u64,
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-storage-open>
    OpenCache {
        op_id: u64,
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-keys>
    StorageKeys {
        op_id: u64,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-match>
    StorageMatch {
        op_id: u64,
        request_url: String,
        request_method: String,
        request_headers: Vec<(String, Vec<u8>)>,
        query: CacheQueryParams,
        cache_name: Option<String>,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-match>
    Match {
        op_id: u64,
        cache_name: String,
        #[serde(default)]
        cache_id: Option<u64>,
        request_url: String,
        request_method: String,
        request_headers: Vec<(String, Vec<u8>)>,
        query: CacheQueryParams,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
    MatchAll {
        op_id: u64,
        cache_name: String,
        #[serde(default)]
        cache_id: Option<u64>,
        request_url: Option<String>,
        request_method: String,
        request_headers: Vec<(String, Vec<u8>)>,
        query: CacheQueryParams,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#batch-cache-operations-algorithm>
    Put {
        op_id: u64,
        cache_name: String,
        #[serde(default)]
        cache_id: Option<u64>,
        entries: Vec<CachedHttpEntry>,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
    Delete {
        op_id: u64,
        cache_name: String,
        #[serde(default)]
        cache_id: Option<u64>,
        request_url: String,
        request_method: String,
        request_headers: Vec<(String, Vec<u8>)>,
        query: CacheQueryParams,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    /// <https://w3c.github.io/ServiceWorker/#cache-keys>
    Keys {
        op_id: u64,
        cache_name: String,
        #[serde(default)]
        cache_id: Option<u64>,
        request_url: Option<String>,
        request_method: String,
        request_headers: Vec<(String, Vec<u8>)>,
        query: CacheQueryParams,
        callback: GenericCallback<CacheStorageThreadResponse>,
        origin: ImmutableOrigin,
    },
    DeleteCache {
        op_id: u64,
        cache_name: String,
        callback: GenericCallback<CacheStorageThreadResponse>,
        proxy: StorageProxyMap,
        origin: ImmutableOrigin,
    },
    ClearDataForSites {
        sites: Vec<String>,
        sender: GenericSender<()>,
    },
    ClearAll {
        sender: GenericSender<()>,
    },
    ListOrigins {
        sender: GenericSender<Vec<OriginDescriptor>>,
    },
    OriginUsage {
        origin: ImmutableOrigin,
        sender: GenericSender<u64>,
    },
    Exit(GenericSender<()>),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CacheStorageThreadResponse {
    HasCacheResult {
        op_id: u64,
        result: Result<bool, String>,
    },
    OpenCacheResult {
        op_id: u64,
        result: Result<(), String>,
        cache_name: String,
        #[serde(default)]
        cache_id: Option<u64>,
    },
    StorageKeysResult {
        op_id: u64,
        result: Result<Vec<String>, String>,
    },
    MatchResult {
        op_id: u64,
        result: Result<Option<CachedHttpEntry>, String>,
    },
    MatchAllResult {
        op_id: u64,
        result: Result<Vec<CachedHttpEntry>, String>,
    },
    PutResult {
        op_id: u64,
        result: Result<(), String>,
    },
    DeleteResult {
        op_id: u64,
        result: Result<bool, String>,
    },
    KeysResult {
        op_id: u64,
        result: Result<Vec<CachedHttpEntry>, String>,
    },
    DeleteCacheResult {
        op_id: u64,
        result: Result<bool, String>,
    },
}
