/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use log::error;
use malloc_size_of_derive::MallocSizeOf;
use sea_query::{
    ColumnDef, DeleteStatement, Expr, ExprTrait, Iden, InsertStatement, OnConflict, OptionEnum,
    Order, Query, QueryBuilder, SelectStatement, SqliteQueryBuilder, Table, Value,
};
use servo_config::pref;
use servo_url::ServoUrl;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock};

use crate::http_cache::{
    CacheEntry, CacheKey, CachedResource, HttpCacheAssignment, MemoryCacheLifecycle,
};

struct RusqliteValue(Value);
struct RusqliteValues(Vec<RusqliteValue>);

impl RusqliteValues {
    fn as_params(&self) -> Vec<&dyn rusqlite::ToSql> {
        self.0
            .iter()
            .map(|value| value as &dyn rusqlite::ToSql)
            .collect()
    }
}

impl rusqlite::ToSql for RusqliteValue {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        match &self.0 {
            Value::Bool(v) => v.to_sql(),
            Value::TinyInt(v) => v.to_sql(),
            Value::SmallInt(v) => v.to_sql(),
            Value::Int(v) => v.to_sql(),
            Value::BigInt(v) => v.to_sql(),
            Value::TinyUnsigned(v) => v.to_sql(),
            Value::SmallUnsigned(v) => v.to_sql(),
            Value::Unsigned(v) => v.to_sql(),
            Value::BigUnsigned(v) => v.to_sql(),
            Value::Float(v) => v.to_sql(),
            Value::Double(v) => v.to_sql(),
            Value::String(v) => match v {
                Some(v) => v.as_str().to_sql(),
                None => rusqlite::types::Null.to_sql(),
            },
            Value::Enum(v) => match v {
                OptionEnum::Some(v) => v.value.as_ref().to_sql(),
                OptionEnum::None(_) => rusqlite::types::Null.to_sql(),
            },
            Value::Char(v) => match v {
                Some(v) => Ok(rusqlite::types::ToSqlOutput::from(v.to_string())),
                None => rusqlite::types::Null.to_sql(),
            },
            Value::Bytes(v) => match v {
                Some(v) => v.as_slice().to_sql(),
                None => rusqlite::types::Null.to_sql(),
            },
        }
    }
}

trait RusqliteBinder {
    fn build_rusqlite<T: QueryBuilder>(&self, query_builder: T) -> (String, RusqliteValues);
}

macro_rules! impl_rusqlite_binder {
    ($stmt:ty) => {
        impl RusqliteBinder for $stmt {
            fn build_rusqlite<T: QueryBuilder>(&self, query_builder: T) -> (String, RusqliteValues) {
                let (query, values) = self.build(query_builder);
                (
                    query,
                    RusqliteValues(values.into_iter().map(RusqliteValue).collect()),
                )
            }
        }
    };
}

impl_rusqlite_binder!(SelectStatement);
impl_rusqlite_binder!(InsertStatement);
impl_rusqlite_binder!(DeleteStatement);

/// This data structure will be per [`HttpCacheAssignment`]. Currently, we only store HttpCacheAssignment::Public and otherwise return zero.
/// As this data structure stores the state of the cache, if other instances share the same sqlite database, special care has to be taken
/// to ensure conistency.
#[derive(MallocSizeOf)]
struct DiskCacheInner {
    sizes: HashMap<CacheKey, (usize, u64)>,
    order: VecDeque<(CacheKey, u64)>,
    next_gen: u64,
    size: usize,
    #[ignore_malloc_size_of = "Find a better way"]
    db: rusqlite::Connection,
    cache_assignment: HttpCacheAssignment,
}

#[derive(MallocSizeOf)]
/// A struct representing the disk cache.
pub(crate) struct DiskCache {
    path: PathBuf,
    max_size: usize,
    // the non constant data.
    inner: TokioMutex<DiskCacheInner>,
}

/// Identifications for sea_query of the cache table.
enum DiskCacheTable {
    Table,
    Key,
    Data,
    Size,
    InsertionTimestamp,
}

// Mapping between Enum variant and its corresponding string value
impl Iden for DiskCacheTable {
    fn unquoted(&self) -> &str {
        match self {
            DiskCacheTable::Table => "disk_cache",
            DiskCacheTable::Key => "key",
            DiskCacheTable::Data => "data",
            DiskCacheTable::Size => "size",
            DiskCacheTable::InsertionTimestamp => "insertion_timestamp",
        }
    }
}

fn storage_dir_for(temporary_storage: bool, disk_storage_path: &str) -> Option<PathBuf> {
    match (temporary_storage, disk_storage_path.is_empty()) {
        (false, false) => Some(disk_storage_path.into()),
        (true, true) => {
            // Security/privacy (HIGH-12): never spill temporary/private HTTP cache onto a
            // predictable `/tmp/cache.sqlite3` file. Keep cache strictly in-memory when
            // `temporary_storage` is enabled and no explicit disk cache path is configured.
            None
        },
        (true, false) => {
            error!(
                "Temporary storage cannot be set with explicit disk storage path. Disabling http_disk_cache"
            );
            None
        },
        (false, true) => None,
    }
}

/// Get the storage path out of `network_http_disk_cache` preference and `temporary_storage` option.
fn storage_dir() -> Option<PathBuf> {
    let disk_storage_path = pref!(network_http_disk_cache);
    storage_dir_for(
        servo_config::opts::get().temporary_storage,
        &disk_storage_path,
    )
}

impl DiskCache {
    /// Creates a new [`DiskCache`] if the preference is set.
    /// Creates the sqlite table if it does not exist and starts the db connection.
    pub(crate) fn new(
        cache_assignment: HttpCacheAssignment,
    ) -> (Option<Arc<DiskCache>>, MemoryCacheLifecycle) {
        // For private browsing we currently do not want to store any disk cache.
        let disk_cache_path = storage_dir();

        if let Some(disk_cache_path) = disk_cache_path &&
            cache_assignment == HttpCacheAssignment::Public
        {
            let Ok(max_disk_cache_size) = pref!(network_http_disk_cache_size).try_into() else {
                return (None, MemoryCacheLifecycle::empty());
            };
            Self::new_with_path(cache_assignment, disk_cache_path, max_disk_cache_size)
        } else {
            (None, MemoryCacheLifecycle::empty())
        }
    }

    /// Creates a new [`DiskCache`] backed by `<config_dir>/http_cache.sqlite` for an isolated
    /// persistent container partition (disabled for private or temporary-storage sessions).
    pub(crate) fn new_with_config_dir(
        cache_assignment: HttpCacheAssignment,
        config_dir: Option<&std::path::Path>,
    ) -> (Option<Arc<DiskCache>>, MemoryCacheLifecycle) {
        if cache_assignment != HttpCacheAssignment::Public ||
            servo_config::opts::get().temporary_storage
        {
            return (None, MemoryCacheLifecycle::empty());
        }
        let Some(dir) = config_dir else {
            return (None, MemoryCacheLifecycle::empty());
        };
        let Ok(max_disk_cache_size) = pref!(network_http_disk_cache_size).try_into() else {
            return (None, MemoryCacheLifecycle::empty());
        };
        let disk_cache_path = dir.join("http_cache.sqlite");
        Self::new_with_path(cache_assignment, disk_cache_path, max_disk_cache_size)
    }

    fn new_with_path(
        cache_assignment: HttpCacheAssignment,
        disk_cache_path: PathBuf,
        max_disk_cache_size: usize,
    ) -> (Option<Arc<DiskCache>>, MemoryCacheLifecycle) {
        if cache_assignment != HttpCacheAssignment::Public {
            return (None, MemoryCacheLifecycle::empty());
        }

        let Ok(db) = rusqlite::Connection::open(&disk_cache_path) else {
            error!("Could not open disk cache database");
            return (None, MemoryCacheLifecycle::empty());
        };

        let _ = db.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY;",
        );
        let query = Table::create()
            .table(DiskCacheTable::Table)
            .if_not_exists()
            .col(
                ColumnDef::new(DiskCacheTable::Key)
                    .text()
                    .not_null()
                    .primary_key(),
            )
            .col(ColumnDef::new(DiskCacheTable::Data).blob().not_null())
            .col(ColumnDef::new(DiskCacheTable::Size).integer().not_null())
            .col(
                ColumnDef::new(DiskCacheTable::InsertionTimestamp)
                    .integer()
                    .not_null(),
            )
            .build(SqliteQueryBuilder);
        if let Err(e) = db.execute(query.as_str(), ()) {
            error!("Could not create table. DB Error {:?}", e);
            return (None, MemoryCacheLifecycle::empty());
        }

        let (query, values) = Query::select()
            .columns([DiskCacheTable::Key, DiskCacheTable::Size])
            .from(DiskCacheTable::Table)
            .order_by(DiskCacheTable::InsertionTimestamp, Order::Asc)
            .build_rusqlite(SqliteQueryBuilder);

        let (sizes, order, next_gen, size) = {
            let Ok(mut st) = db.prepare(query.as_str()) else {
                error!("Could not get disk data");
                return (None, MemoryCacheLifecycle::empty());
            };
            let Ok(rows) = st.query_map(&*values.as_params(), |row| {
                let key_str: String = row.get(0)?;
                let entry_size: usize = row.get(1)?;
                Ok((key_str, entry_size))
            }) else {
                error!("Could not query disk cache entries");
                return (None, MemoryCacheLifecycle::empty());
            };

            let mut sizes = HashMap::new();
            let mut order = VecDeque::new();
            let mut next_gen: u64 = 0;
            let mut size: usize = 0;
            for row in rows {
                let Ok((key_str, entry_size)) = row else {
                    continue;
                };
                let Some(url) = ServoUrl::parse(&key_str).ok() else {
                    continue;
                };
                let key = CacheKey::from_url(url);
                next_gen += 1;
                if let Some((prev_size, _)) = sizes.insert(key.clone(), (entry_size, next_gen)) {
                    size = size.saturating_sub(prev_size);
                }
                size = size.saturating_add(entry_size);
                order.push_back((key, next_gen));
            }
            (sizes, order, next_gen, size)
        };

        let mut inner = DiskCacheInner {
            sizes,
            order,
            next_gen,
            size,
            db,
            cache_assignment,
        };
        if inner.size > max_disk_cache_size {
            Self::evict_overflow_locked(&mut inner, max_disk_cache_size);
        }

        let disk_cache_data = Arc::new(DiskCache {
            inner: TokioMutex::new(inner),
            path: disk_cache_path,
            max_size: max_disk_cache_size,
        });

        (
            Some(disk_cache_data.clone()),
            MemoryCacheLifecycle {
                disk_cache: Some(disk_cache_data),
            },
        )
    }

    fn compact_order_locked(inner: &mut DiskCacheInner) {
        if inner.order.len() <= inner.sizes.len().saturating_mul(2).max(256) {
            return;
        }
        inner.order.retain(|(k, generation)| {
            inner
                .sizes
                .get(k)
                .is_some_and(|(_, current_gen)| *current_gen == *generation)
        });
    }

    fn evict_overflow_locked(inner: &mut DiskCacheInner, max_size: usize) {
        let mut keys_to_delete = Vec::new();
        while inner.size > max_size {
            let Some((key, generation)) = inner.order.pop_front() else {
                break;
            };
            let is_current = inner
                .sizes
                .get(&key)
                .is_some_and(|(_, current_gen)| *current_gen == generation);
            if !is_current {
                continue;
            }
            if let Some((entry_size, _)) = inner.sizes.remove(&key) {
                inner.size = inner.size.saturating_sub(entry_size);
                keys_to_delete.push(key);
            }
        }

        if keys_to_delete.is_empty() {
            return;
        }

        for chunk in keys_to_delete.chunks(500) {
            let keys_ref = chunk.iter().map(|key| key.as_ref());
            let (query, values) = Query::delete()
                .from_table(DiskCacheTable::Table)
                .and_where(Expr::col(DiskCacheTable::Key).is_in(keys_ref))
                .build_rusqlite(SqliteQueryBuilder);

            if let Err(e) = inner.db.execute(query.as_str(), &*values.as_params()) {
                error!("Could not delete old disk cache entries: {e}");
            }
        }
    }

    /// Restores a cache entry from the disk if it exists without deleting it.
    #[servo_tracing::instrument(skip(self))]
    pub(crate) async fn get(&self, key: CacheKey) -> Option<Arc<TokioRwLock<Vec<CachedResource>>>> {
        let bytes = {
            let mut inner = self.inner.lock().await;
            if !inner.sizes.contains_key(&key) {
                return None;
            }
            let _span = profile_traits::trace_span!("query disk cache").entered();
            let (query, query_values) = Query::select()
                .columns([DiskCacheTable::Data])
                .from(DiskCacheTable::Table)
                .and_where(Expr::col(DiskCacheTable::Key).eq(key.as_ref()))
                .build_rusqlite(SqliteQueryBuilder);

            let data: Option<Vec<u8>> = inner
                .db
                .prepare(query.as_str())
                .ok()
                .and_then(|mut st| {
                    st.query_one(&*query_values.as_params(), |row| row.get::<_, Vec<u8>>(0))
                        .ok()
                });
            let Some(bytes) = data else {
                if let Some((removed_size, _)) = inner.sizes.remove(&key) {
                    inner.size = inner.size.saturating_sub(removed_size);
                }
                return None;
            };

            inner.next_gen += 1;
            let generation = inner.next_gen;
            if let Some(entry) = inner.sizes.get_mut(&key) {
                entry.1 = generation;
            }
            inner.order.push_back((key.clone(), generation));
            Self::compact_order_locked(&mut inner);
            bytes
        };

        let value: Vec<CachedResource> = {
            let _span = profile_traits::trace_span!("deserialize cache request").entered();
            match postcard::from_bytes(&bytes) {
                Ok(value) => value,
                Err(err) => {
                    error!("Could not deserialize cached resource: {err}");
                    self.invalidate(&key).await;
                    return None;
                },
            }
        };
        for resource in &value {
            resource.mark_persisted_to_disk();
        }
        Some(Arc::new(TokioRwLock::new(value)))
    }

    /// Stores a [`CacheEntry`] to disk.
    #[servo_tracing::instrument(skip(self))]
    pub(crate) async fn store(&self, key: CacheKey, entry: CacheEntry) {
        let entry_guard = entry.read().await;
        let done_resources: Vec<&CachedResource> = entry_guard
            .iter()
            .filter(|cached_resource| cached_resource.is_done() && !cached_resource.is_aborted())
            .collect();
        if done_resources.is_empty() || done_resources.iter().all(|r| r.is_persisted_to_disk()) {
            return;
        }
        let Ok(data) = postcard::to_stdvec(&done_resources) else {
            error!("Could not serialize cached resource");
            return;
        };
        let data_size = data.len();
        if data_size > self.max_size {
            return;
        }

        let mut inner = self.inner.lock().await;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let (query, params) = Query::insert()
            .into_table(DiskCacheTable::Table)
            .columns([
                DiskCacheTable::Key,
                DiskCacheTable::Data,
                DiskCacheTable::Size,
                DiskCacheTable::InsertionTimestamp,
            ])
            .on_conflict(
                OnConflict::column(DiskCacheTable::Key)
                    .update_columns([
                        DiskCacheTable::Data,
                        DiskCacheTable::Size,
                        DiskCacheTable::InsertionTimestamp,
                    ])
                    .to_owned(),
            )
            .values_panic([
                key.as_ref().into(),
                data.into(),
                (i64::try_from(data_size).unwrap_or(i64::MAX)).into(),
                timestamp.into(),
            ])
            .build_rusqlite(SqliteQueryBuilder);

        match inner.db.execute(query.as_str(), &*params.as_params()) {
            Ok(_) => {
                inner.next_gen += 1;
                let generation = inner.next_gen;
                if let Some((old_size, _)) =
                    inner.sizes.insert(key.clone(), (data_size, generation))
                {
                    inner.size = inner.size.saturating_sub(old_size);
                }
                inner.size = inner.size.saturating_add(data_size);
                inner.order.push_back((key, generation));
                Self::compact_order_locked(&mut inner);
                for resource in &done_resources {
                    resource.mark_persisted_to_disk();
                }
                Self::evict_overflow_locked(&mut inner, self.max_size);
            },
            Err(e) => {
                error!("Could not insert cache data. Error {e}");
            },
        }
    }

    /// Removes a single entry from the disk cache.
    #[servo_tracing::instrument(skip(self))]
    pub(crate) async fn invalidate(&self, key: &CacheKey) {
        let mut inner = self.inner.lock().await;
        let Some((removed_size, _)) = inner.sizes.remove(key) else {
            return;
        };
        inner.size = inner.size.saturating_sub(removed_size);
        let (query, values) = Query::delete()
            .from_table(DiskCacheTable::Table)
            .and_where(Expr::col(DiskCacheTable::Key).eq(key.as_ref()))
            .build_rusqlite(SqliteQueryBuilder);

        if let Err(e) = inner.db.execute(query.as_str(), &*values.as_params()) {
            error!("Could not delete disk cache entry: {e}");
        }
    }

    /// Clears the disk cache.
    /// Should only be called in sync context and will panic.
    #[servo_tracing::instrument(skip(self))]
    pub(crate) fn clear(&self) {
        let mut inner = self.inner.blocking_lock();
        let (query, params) = Query::delete()
            .from_table(DiskCacheTable::Table)
            .build_rusqlite(SqliteQueryBuilder);
        if inner
            .db
            .execute(query.as_str(), &*params.as_params())
            .is_err()
        {
            error!("Could not clear disk cache");
        }
        inner.sizes.clear();
        inner.order.clear();
        inner.size = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(url: &ServoUrl, body: Vec<u8>) -> CacheEntry {
        Arc::new(TokioRwLock::new(vec![CachedResource::new_for_test(
            url.clone(),
            body,
        )]))
    }

    #[tokio::test]
    async fn test_non_destructive_get_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cache.sqlite3");
        let url = ServoUrl::parse("https://example.com/resource").unwrap();
        let key = CacheKey::from_url(url.clone());

        {
            let (cache, _) = DiskCache::new_with_path(
                HttpCacheAssignment::Public,
                db_path.clone(),
                1024 * 1024,
            );
            let cache = cache.unwrap();
            let entry = make_entry(&url, vec![1, 2, 3, 4]);
            cache.store(key.clone(), entry).await;

            let first = cache.get(key.clone()).await.expect("first get should hit");
            assert!(first.read().await[0].is_persisted_to_disk());

            let second = cache
                .get(key.clone())
                .await
                .expect("second get should still hit");
            assert!(second.read().await[0].is_persisted_to_disk());
        }

        let (reopened, _) =
            DiskCache::new_with_path(HttpCacheAssignment::Public, db_path, 1024 * 1024);
        let reopened = reopened.unwrap();
        let persisted = reopened
            .get(key)
            .await
            .expect("entry should survive reopening SQLite file");
        assert!(persisted.read().await[0].is_persisted_to_disk());
    }

    #[tokio::test]
    async fn test_missing_key_short_circuits() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cache.sqlite3");
        let (cache, _) = DiskCache::new_with_path(HttpCacheAssignment::Public, db_path, 1024 * 1024);
        let cache = cache.unwrap();
        let missing = CacheKey::from_url(ServoUrl::parse("https://example.com/missing").unwrap());
        assert!(cache.get(missing).await.is_none());
    }

    #[tokio::test]
    async fn test_fifo_and_lru_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cache.sqlite3");
        let url1 = ServoUrl::parse("https://example.com/1").unwrap();
        let url2 = ServoUrl::parse("https://example.com/2").unwrap();
        let url3 = ServoUrl::parse("https://example.com/3").unwrap();
        let k1 = CacheKey::from_url(url1.clone());
        let k2 = CacheKey::from_url(url2.clone());
        let k3 = CacheKey::from_url(url3.clone());

        let sample_bytes =
            postcard::to_stdvec(&vec![CachedResource::new_for_test(url1.clone(), vec![7; 64])])
                .unwrap();
        let entry_len = sample_bytes.len();
        // Allow 2 entries, evict on the 3rd.
        let max_size = entry_len * 2 + entry_len / 2;

        let (cache, _) = DiskCache::new_with_path(HttpCacheAssignment::Public, db_path, max_size);
        let cache = cache.unwrap();

        cache.store(k1.clone(), make_entry(&url1, vec![7; 64])).await;
        cache.store(k2.clone(), make_entry(&url2, vec![8; 64])).await;
        // Touch k1 so k2 becomes the oldest (LRU).
        assert!(cache.get(k1.clone()).await.is_some());
        cache.store(k3.clone(), make_entry(&url3, vec![9; 64])).await;

        assert!(cache.get(k2).await.is_none(), "oldest entry k2 should be evicted");
        assert!(cache.get(k1).await.is_some(), "recently read k1 should remain");
        assert!(cache.get(k3).await.is_some(), "newest entry k3 should remain");
        assert!(cache.inner.lock().await.size <= max_size);
    }

    #[tokio::test]
    async fn test_write_once_persistence_and_clear_flag() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cache.sqlite3");
        let (cache, _) = DiskCache::new_with_path(HttpCacheAssignment::Public, db_path, 1024 * 1024);
        let cache = cache.unwrap();

        let url = ServoUrl::parse("https://example.com/once").unwrap();
        let key = CacheKey::from_url(url.clone());
        let entry = make_entry(&url, vec![1, 2, 3]);

        cache.store(key.clone(), entry.clone()).await;
        assert!(entry.read().await[0].is_persisted_to_disk());

        // Remove the row directly in SQLite while leaving persisted_to_disk = true.
        {
            let inner = cache.inner.lock().await;
            inner.db.execute("DELETE FROM disk_cache", ()).unwrap();
        }

        // Store should be skipped because persisted_to_disk is still true.
        cache.store(key.clone(), entry.clone()).await;
        {
            let inner = cache.inner.lock().await;
            let count: i64 = inner
                .db
                .query_row("SELECT COUNT(*) FROM disk_cache", (), |r| r.get(0))
                .unwrap();
            assert_eq!(count, 0);
        }

        // Clearing the flag re-enables persistence.
        entry.read().await[0].clear_persisted_to_disk();
        cache.store(key, entry.clone()).await;
        assert!(entry.read().await[0].is_persisted_to_disk());
        let inner = cache.inner.lock().await;
        let count: i64 = inner
            .db
            .query_row("SELECT COUNT(*) FROM disk_cache", (), |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_temporary_storage_disables_disk_cache_without_tmp_leak() {
        assert_eq!(storage_dir_for(true, ""), None);
        assert_eq!(storage_dir_for(true, "/var/tmp/explicit.sqlite3"), None);
        assert_eq!(storage_dir_for(false, ""), None);
        assert_eq!(
            storage_dir_for(false, "/profile/http_cache.sqlite3"),
            Some(PathBuf::from("/profile/http_cache.sqlite3"))
        );
    }
}
