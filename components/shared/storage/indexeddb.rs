/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cmp::{Eq, Ord, Ordering, PartialEq, PartialOrd};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::{Debug, Display, Formatter};

use malloc_size_of_derive::MallocSizeOf;
use profile_traits::generic_callback::GenericCallback;
use profile_traits::mem::ReportsChan;
use serde::{Deserialize, Serialize};
use servo_base::generic_channel::GenericSender;
use servo_url::origin::ImmutableOrigin;
use uuid::Uuid;

use crate::client_storage::StorageProxyMap;

// TODO Box<dyn Error> is not serializable, fix needs to be found
pub type DbError = String;
/// A DbResult wraps any part of a call that has to reach into the backend (in this case sqlite.rs)
/// These errors could be anything, depending on the backend
pub type DbResult<T> = Result<T, DbError>;

/// Any error from the backend, a super-set of [`DbError`]
#[derive(Clone, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum BackendError {
    /// The requested database does not exist
    DbNotFound,
    /// The requested object store does not exist
    StoreNotFound,
    /// The storage quota was exceeded
    QuotaExceeded,
    /// A unique or no-overwrite constraint was violated
    Constraint,
    /// The transaction was aborted
    Abort,

    DbErr(DbError),
}

impl From<DbError> for BackendError {
    fn from(value: DbError) -> Self {
        BackendError::DbErr(value)
    }
}

impl Display for BackendError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::DbNotFound => write!(f, "DbNotFound"),
            BackendError::StoreNotFound => write!(f, "StoreNotFound"),
            BackendError::QuotaExceeded => write!(f, "QuotaExceeded"),
            BackendError::Constraint => write!(f, "Constraint"),
            BackendError::Abort => write!(f, "Abort"),
            BackendError::DbErr(err) => write!(f, "{err}"),
        }
    }
}

impl Error for BackendError {}

pub type BackendResult<T> = Result<T, BackendError>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, MallocSizeOf, Serialize)]
pub enum KeyPath {
    String(String),
    Sequence(Vec<String>),
}

// https://www.w3.org/TR/IndexedDB-3/#enumdef-idbtransactionmode
#[derive(Clone, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum IndexedDBTxnMode {
    Readonly,
    Readwrite,
    Versionchange,
}

/// <https://www.w3.org/TR/IndexedDB-3/#key-type>
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum IndexedDBKeyType {
    Number(f64),
    String(String),
    Binary(Vec<u8>),
    Date(f64),
    Array(Vec<IndexedDBKeyType>),
    // FIXME:(arihant2math) implment ArrayBuffer
}

fn normalize_zero(n: f64) -> f64 {
    if n == 0.0 { 0.0 } else { n }
}

impl IndexedDBKeyType {
    fn type_rank(&self) -> u8 {
        match self {
            IndexedDBKeyType::Number(_) => 0,
            IndexedDBKeyType::Date(_) => 1,
            IndexedDBKeyType::String(_) => 2,
            IndexedDBKeyType::Binary(_) => 3,
            IndexedDBKeyType::Array(_) => 4,
        }
    }
}

/// <https://www.w3.org/TR/IndexedDB-3/#compare-two-keys>
impl Ord for IndexedDBKeyType {
    fn cmp(&self, other: &Self) -> Ordering {
        // Steps 1-10: Array > Binary > String > Date > Number.
        let rank_cmp = self.type_rank().cmp(&other.type_rank());
        if rank_cmp != Ordering::Equal {
            return rank_cmp;
        }

        // Step 11: Same key type comparison.
        match (self, other) {
            (IndexedDBKeyType::Number(a), IndexedDBKeyType::Number(b)) |
            (IndexedDBKeyType::Date(a), IndexedDBKeyType::Date(b)) => {
                normalize_zero(*a).total_cmp(&normalize_zero(*b))
            },
            (IndexedDBKeyType::String(a), IndexedDBKeyType::String(b)) => {
                a.encode_utf16().cmp(b.encode_utf16())
            },
            (IndexedDBKeyType::Binary(a), IndexedDBKeyType::Binary(b)) => a.cmp(b),
            (IndexedDBKeyType::Array(a), IndexedDBKeyType::Array(b)) => a
                .iter()
                .zip(b.iter())
                .map(|(item_a, item_b)| item_a.cmp(item_b))
                .find(|&ord| ord != Ordering::Equal)
                .unwrap_or_else(|| a.len().cmp(&b.len())),
            _ => unreachable!("Distinct variants already handled by type_rank"),
        }
    }
}

impl PartialOrd for IndexedDBKeyType {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for IndexedDBKeyType {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for IndexedDBKeyType {}

/// <https://www.w3.org/TR/IndexedDB-3/#key-range>
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBKeyRange {
    pub lower: Option<IndexedDBKeyType>,
    pub upper: Option<IndexedDBKeyType>,
    pub lower_open: bool,
    pub upper_open: bool,
}

impl From<IndexedDBKeyType> for IndexedDBKeyRange {
    fn from(key: IndexedDBKeyType) -> Self {
        IndexedDBKeyRange {
            lower: Some(key.clone()),
            upper: Some(key),
            ..Default::default()
        }
    }
}

impl IndexedDBKeyRange {
    pub fn only(key: IndexedDBKeyType) -> Self {
        Self::from(key)
    }

    pub fn new(
        lower: Option<IndexedDBKeyType>,
        upper: Option<IndexedDBKeyType>,
        lower_open: bool,
        upper_open: bool,
    ) -> Self {
        IndexedDBKeyRange {
            lower,
            upper,
            lower_open,
            upper_open,
        }
    }

    pub fn lower_bound(key: IndexedDBKeyType, open: bool) -> Self {
        IndexedDBKeyRange {
            lower: Some(key),
            upper: None,
            lower_open: open,
            upper_open: true,
        }
    }

    pub fn upper_bound(key: IndexedDBKeyType, open: bool) -> Self {
        IndexedDBKeyRange {
            lower: None,
            upper: Some(key),
            lower_open: true,
            upper_open: open,
        }
    }

    // <https://www.w3.org/TR/IndexedDB-3/#in>
    pub fn contains(&self, key: &IndexedDBKeyType) -> bool {
        // A key is in a key range if both of the following conditions are fulfilled:
        // The lower bound is null, or it is less than key,
        // or it is both equal to key and the lower open flag is unset.
        // The upper bound is null, or it is greater than key,
        // or it is both equal to key and the upper open flag is unset
        let lower_bound_condition = self
            .lower
            .as_ref()
            .is_none_or(|lower| lower < key || (!self.lower_open && lower == key));
        let upper_bound_condition = self
            .upper
            .as_ref()
            .is_none_or(|upper| key < upper || (!self.upper_open && key == upper));
        lower_bound_condition && upper_bound_condition
    }

    pub fn is_singleton(&self) -> bool {
        self.lower.is_some() && self.lower == self.upper && !self.lower_open && !self.upper_open
    }

    pub fn as_singleton(&self) -> Option<&IndexedDBKeyType> {
        if self.is_singleton() {
            return Some(self.lower.as_ref().unwrap());
        }
        None
    }
}

/// <https://w3c.github.io/IndexedDB/#record-snapshot>
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBRecord {
    pub key: IndexedDBKeyType,
    pub primary_key: IndexedDBKeyType,
    pub value: Vec<u8>,
}

#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBRecords(pub Vec<IndexedDBRecord>);

#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Eq, Serialize)]
pub enum IndexedDBDirection {
    #[default]
    Next,
    Nextunique,
    Prev,
    Prevunique,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBIndex {
    pub name: String,
    pub key_path: KeyPath,
    pub multi_entry: bool,
    pub unique: bool,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct IndexedDBObjectStore {
    pub name: String,
    pub key_path: Option<KeyPath>,
    pub has_key_generator: bool,
    pub key_generator_current_number: Option<i64>,
    pub indexes: Vec<IndexedDBIndex>,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum PutItemResult {
    Key(IndexedDBKeyType),
    CannotOverwrite,
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum AsyncReadOnlyOperation {
    /// Gets the value associated with the given key in the associated idb data
    GetKey {
        callback: GenericCallback<BackendResult<Option<IndexedDBKeyType>>>,
        key_range: IndexedDBKeyRange,
        index_name: Option<String>,
    },
    GetItem {
        callback: GenericCallback<BackendResult<Option<Vec<u8>>>>,
        key_range: IndexedDBKeyRange,
        index_name: Option<String>,
    },

    GetAllKeys {
        callback: GenericCallback<BackendResult<Vec<IndexedDBKeyType>>>,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
        direction: IndexedDBDirection,
        index_name: Option<String>,
    },
    GetAllItems {
        callback: GenericCallback<BackendResult<Vec<Vec<u8>>>>,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
        direction: IndexedDBDirection,
        index_name: Option<String>,
    },
    GetAllRecords {
        callback: GenericCallback<BackendResult<IndexedDBRecords>>,
        key_range: IndexedDBKeyRange,
        count: Option<u32>,
        direction: IndexedDBDirection,
        index_name: Option<String>,
    },

    Count {
        callback: GenericCallback<BackendResult<u64>>,
        key_range: IndexedDBKeyRange,
        index_name: Option<String>,
    },
    Iterate {
        callback: GenericCallback<BackendResult<Vec<IndexedDBRecord>>>,
        key_range: IndexedDBKeyRange,
        index_name: Option<String>,
    },
}

impl AsyncReadOnlyOperation {
    fn notify_error(&self, error: BackendError) {
        let _ = match self {
            Self::GetKey { callback, .. } => callback.send(Err(error)),
            Self::GetItem { callback, .. } => callback.send(Err(error)),
            Self::GetAllKeys { callback, .. } => callback.send(Err(error)),
            Self::GetAllItems { callback, .. } => callback.send(Err(error)),
            Self::GetAllRecords { callback, .. } => callback.send(Err(error)),
            Self::Count { callback, .. } => callback.send(Err(error)),
            Self::Iterate { callback, .. } => callback.send(Err(error)),
        };
    }
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum AsyncReadWriteOperation {
    /// Sets the value of the given key in the associated idb data
    PutItem {
        callback: GenericCallback<BackendResult<PutItemResult>>,
        key: Option<IndexedDBKeyType>,
        value: Vec<u8>,
        should_overwrite: bool,
        /// New object store key generator current number to persist if the put succeeds.
        key_generator_current_number: Option<i64>,
        /// Extracted index keys `(index_name, keys)` to store with this record.
        index_values: Vec<(String, Vec<IndexedDBKeyType>)>,
    },

    /// Removes the key/value pair for the given key in the associated idb data
    RemoveItem {
        callback: GenericCallback<BackendResult<()>>,
        key_range: IndexedDBKeyRange,
    },
    /// Clears all key/value pairs in the associated idb data
    Clear(GenericCallback<BackendResult<()>>),
}

impl AsyncReadWriteOperation {
    fn notify_error(&self, error: BackendError) {
        let _ = match self {
            Self::PutItem { callback, .. } => callback.send(Err(error)),
            Self::RemoveItem { callback, .. } => callback.send(Err(error)),
            Self::Clear(callback) => callback.send(Err(error)),
        };
    }
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum CreateIndexStatus {
    Done(BackendResult<()>),
    NeedBackfill(Vec<(IndexedDBKeyType, Vec<u8>)>),
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum AsyncSchemaOperation {
    /// Creates a new index for the database
    CreateIndex {
        callback: GenericCallback<CreateIndexStatus>,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    },
    /// Backfills an index with existing records extracted in script
    BackfillIndex {
        callback: GenericCallback<BackendResult<()>>,
        index_name: String,
        entries: Vec<(IndexedDBKeyType, Vec<IndexedDBKeyType>)>,
    },
    /// Rename an index
    RenameIndex {
        callback: GenericCallback<BackendError>,
        index_name: String,
        new_name: String,
    },
    /// Delete an index
    DeleteIndex {
        callback: GenericCallback<BackendError>,
        index_name: String,
    },
    /// Creates a new store for the database
    CreateObjectStore {
        callback: GenericCallback<BackendError>,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    },
    /// Delete an existing object store in the database
    DeleteObjectStore {
        callback: GenericCallback<BackendError>,
    },
}

impl AsyncSchemaOperation {
    pub fn notify_error(&self, error: BackendError) {
        match self {
            AsyncSchemaOperation::CreateIndex { callback, .. } => {
                let _ = callback.send(CreateIndexStatus::Done(Err(error)));
            },
            AsyncSchemaOperation::BackfillIndex { callback, .. } => {
                let _ = callback.send(Err(error));
            },
            AsyncSchemaOperation::RenameIndex { .. } |
            AsyncSchemaOperation::DeleteIndex { .. } => {},
            AsyncSchemaOperation::CreateObjectStore { callback, .. } => {
                let _ = callback.send(error);
            },
            AsyncSchemaOperation::DeleteObjectStore { callback, .. } => {
                let _ = callback.send(error);
            },
        };
    }
}

/// Operations that are not executed instantly, but rather added to a
/// queue that is eventually run.
#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum AsyncOperation {
    ReadOnly(AsyncReadOnlyOperation),
    ReadWrite(AsyncReadWriteOperation),
    Schema(AsyncSchemaOperation),
}

impl AsyncOperation {
    pub fn notify_error(&self, error: BackendError) {
        match self {
            Self::ReadOnly(operation) => operation.notify_error(error),
            Self::ReadWrite(operation) => operation.notify_error(error),
            Self::Schema(operation) => operation.notify_error(error),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CreateObjectResult {
    Created,
    AlreadyExists,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
/// Messaging used in the context of connection lifecycle management.
pub enum ConnectionMsg {
    /// Error if a DB is opened for a version lower than the current db version.
    VersionError { name: String, id: Uuid },
    /// Opening a connection was aborted.
    AbortError { name: String, id: Uuid },
    /// A newly created connection with a version,
    /// updgraded or not.
    Connection {
        name: String,
        id: Uuid,
        version: u64,
        upgraded: bool,
        // https://w3c.github.io/IndexedDB/#upgrade-transaction-steps
        // Step 3. Set transaction’s scope to connection’s object store set.
        object_store_names: Vec<String>,
    },
    /// An upgrade transaction for a version started.
    Upgrade {
        name: String,
        id: Uuid,
        version: u64,
        old_version: u64,
        transaction: u64,
        // https://w3c.github.io/IndexedDB/#upgrade-transaction-steps
        // Step 3. Set transaction’s scope to connection’s object store set.
        object_store_names: Vec<String>,
    },
    /// A `versionchange` event should be fired for a connection.
    VersionChange {
        /// The id of the connection.
        id: Uuid,
        /// The name of the connection.
        name: String,
        version: Option<u64>,
        old_version: u64,
    },
    /// A `blocked` event should be fired for a connection.
    Blocked {
        name: String,
        id: Uuid,
        version: Option<u64>,
        old_version: u64,
    },
    /// A backend error related to the database occurred.
    DatabaseError {
        name: String,
        id: Uuid,
        error: BackendError,
    },
    /// Ask script to recheck whether a transaction can commit now.
    TxnMaybeCommit { db_name: String, txn: u64 },
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct TxnCompleteMsg {
    pub origin: ImmutableOrigin,
    pub db_name: String,
    pub txn: u64,
    pub result: BackendResult<()>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DatabaseInfo {
    pub name: String,
    pub version: u64,
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum DeleteDatabaseMsg {
    Blocked { old_version: u64 },
    Done(BackendResult<u64>),
}

#[derive(Debug, Deserialize, Serialize)]
pub enum SyncOperation {
    /// Gets existing databases.
    GetDatabases(
        GenericCallback<BackendResult<Vec<DatabaseInfo>>>,
        ImmutableOrigin,
    ),
    /// Upgrades the version of the database
    UpgradeVersion(
        /// Sender to send new version as the result of the operation
        GenericSender<BackendResult<u64>>,
        ImmutableOrigin,
        String, // Database
        u64,    // Serial number for the transaction
        u64,    // Version to upgrade to
    ),
    /// Get object store info
    GetObjectStore(
        GenericSender<BackendResult<IndexedDBObjectStore>>,
        ImmutableOrigin,
        String, // Database
        String, // Store
    ),
    /// Commits changes of a transaction to the database
    Commit(
        GenericCallback<TxnCompleteMsg>,
        ImmutableOrigin,
        String, // Database
        u64,    // Transaction serial number
    ),
    /// Aborts a transaction in the backend
    Abort(
        GenericCallback<TxnCompleteMsg>,
        ImmutableOrigin,
        String, // Database
        u64,    // Transaction serial number
    ),
    /// Upgrade transaction finished after its event was fired in script.
    UpgradeTransactionFinished {
        origin: ImmutableOrigin,
        db_name: String,
        txn: u64,
        committed: bool,
    },
    /// <https://w3c.github.io/IndexedDB/#transaction-lifetime
    /// Step 3:
    /// When each request associated with a transaction is processed,
    /// a success or error event will be fired. While the event is
    /// being dispatched, the transaction state is set to active, allowing
    /// additional requests to be made against the transaction. Once the
    /// event dispatch is complete, the transaction’s state is set to inactive again.
    RequestHandled {
        origin: ImmutableOrigin,
        db_name: String,
        txn: u64,
        request_id: u64,
    },
    CreateTransaction {
        sender: GenericSender<BackendResult<u64>>,
        origin: ImmutableOrigin,
        db_name: String,
        mode: IndexedDBTxnMode,
        scope: Vec<String>,
    },
    /// Request script to recheck transaction commit eligibility.
    TxnMaybeCommit {
        origin: ImmutableOrigin,
        db_name: String,
        txn: u64,
    },
    TransactionFinished {
        origin: ImmutableOrigin,
        db_name: String,
        txn: u64,
    },

    CloseDatabase(
        ImmutableOrigin,
        Uuid,
        String, // Database
    ),

    OpenDatabase(
        // Callback for the result.
        GenericCallback<ConnectionMsg>,
        // Origin of the request.
        ImmutableOrigin,
        // Name of the database.
        String,
        // Requested db version(optional).
        Option<u64>,
        // The id of the request.
        Uuid,
        // The Storage proxy map.
        StorageProxyMap,
    ),

    /// Deletes the database
    DeleteDatabase(
        GenericCallback<DeleteDatabaseMsg>,
        ImmutableOrigin,
        // Database name.
        String,
        // The Storage proxy map.
        StorageProxyMap,
        Uuid,
    ),

    /// Returns the version of the database
    Version(
        GenericSender<BackendResult<u64>>,
        ImmutableOrigin,
        String, // Database
    ),

    /// Abort pending database upgrades
    AbortPendingUpgrades {
        pending_upgrades: HashMap<String, HashSet<Uuid>>,
        origin: ImmutableOrigin,
        proxy_map: StorageProxyMap,
    },

    NotifyEndOfVersionChange {
        id: Uuid,
        name: String,
        old_version: u64,
        origin: ImmutableOrigin,
    },

    /// Send a reply when done cleaning up thread resources and then shut it down
    Exit(GenericSender<()>),
}

#[derive(Debug, Deserialize, Serialize)]
pub enum IndexedDBThreadMsg {
    Sync(SyncOperation),
    Async(
        ImmutableOrigin,
        String, // Database
        String, // ObjectStore
        u64,    // Serial number of the transaction that requests this operation
        u64,    // Monotonic request id in the transaction
        IndexedDBTxnMode,
        AsyncOperation,
    ),
    AsyncSchemaOperation {
        origin: ImmutableOrigin,
        database_name: String,
        store_name: String,
        operation: AsyncSchemaOperation,
        transaction_serial_number: u64,
    },
    BackfillIndex {
        origin: ImmutableOrigin,
        database_name: String,
        store_name: String,
        index_name: String,
        entries: Option<Vec<(IndexedDBKeyType, Vec<IndexedDBKeyType>)>>,
        callback: Option<GenericCallback<BackendResult<()>>>,
        transaction_serial_number: u64,
    },
    EngineTxnBatchComplete {
        origin: ImmutableOrigin,
        db_name: String,
        txn: u64,
    },

    /// Measure memory used by this thread and send the report over the provided channel.
    CollectMemoryReport(ReportsChan),
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_as_singleton() {
        let key = IndexedDBKeyType::Number(1.0);
        let key2 = IndexedDBKeyType::Number(2.0);
        let range = IndexedDBKeyRange::only(key.clone());
        assert!(range.is_singleton());
        assert!(range.as_singleton().is_some());
        let range = IndexedDBKeyRange::new(Some(key), Some(key2.clone()), false, false);
        assert!(!range.is_singleton());
        assert!(range.as_singleton().is_none());
        let full_range = IndexedDBKeyRange::new(None, None, false, false);
        assert!(!full_range.is_singleton());
        assert!(full_range.as_singleton().is_none());
    }

    #[test]
    fn test_key_ordering_type_precedence() {
        let ordered = vec![
            IndexedDBKeyType::Number(f64::INFINITY),
            IndexedDBKeyType::Date(0.0),
            IndexedDBKeyType::String(String::new()),
            IndexedDBKeyType::Binary(vec![]),
            IndexedDBKeyType::Array(vec![]),
        ];
        for pair in ordered.windows(2) {
            assert!(pair[0] < pair[1], "{:?} should be < {:?}", pair[0], pair[1]);
            assert_eq!(pair[0].cmp(&pair[1]), Ordering::Less);
            assert_eq!(pair[1].cmp(&pair[0]), Ordering::Greater);
        }
    }

    #[test]
    fn test_key_ordering_negative_zero() {
        let neg_zero_num = IndexedDBKeyType::Number(-0.0);
        let pos_zero_num = IndexedDBKeyType::Number(0.0);
        assert_eq!(neg_zero_num, pos_zero_num);
        assert_eq!(neg_zero_num.cmp(&pos_zero_num), Ordering::Equal);
        assert_eq!(neg_zero_num.partial_cmp(&pos_zero_num), Some(Ordering::Equal));

        let neg_zero_date = IndexedDBKeyType::Date(-0.0);
        let pos_zero_date = IndexedDBKeyType::Date(0.0);
        assert_eq!(neg_zero_date, pos_zero_date);
        assert_eq!(neg_zero_date.cmp(&pos_zero_date), Ordering::Equal);

        assert!(IndexedDBKeyType::Number(f64::NEG_INFINITY) < neg_zero_num);
        assert!(pos_zero_num < IndexedDBKeyType::Number(f64::INFINITY));
    }

    #[test]
    fn test_key_ordering_utf16_strings() {
        // In UTF-16 code units, U+10000 (surrogate pair [0xD800, 0xDC00]) precedes U+FFFF ([0xFFFF]).
        let supplementary = IndexedDBKeyType::String("\u{10000}".to_string());
        let bmp_max = IndexedDBKeyType::String("\u{FFFF}".to_string());
        assert!(supplementary < bmp_max);
        assert_eq!(supplementary.cmp(&bmp_max), Ordering::Less);

        assert!(
            IndexedDBKeyType::String("a".to_string()) <
                IndexedDBKeyType::String("aa".to_string())
        );
    }

    #[test]
    fn test_key_ordering_compound_arrays() {
        let empty = IndexedDBKeyType::Array(vec![]);
        let single = IndexedDBKeyType::Array(vec![IndexedDBKeyType::Number(1.0)]);
        let prefix_longer = IndexedDBKeyType::Array(vec![
            IndexedDBKeyType::Number(1.0),
            IndexedDBKeyType::Number(2.0),
        ]);
        let mixed = IndexedDBKeyType::Array(vec![
            IndexedDBKeyType::Number(1.0),
            IndexedDBKeyType::String("a".to_string()),
        ]);
        let neg_zero_arr = IndexedDBKeyType::Array(vec![IndexedDBKeyType::Number(-0.0)]);
        let pos_zero_arr = IndexedDBKeyType::Array(vec![IndexedDBKeyType::Number(0.0)]);

        assert!(empty < single);
        assert!(single < prefix_longer);
        assert!(prefix_longer < mixed);
        assert_eq!(neg_zero_arr, pos_zero_arr);
        assert_eq!(neg_zero_arr.cmp(&pos_zero_arr), Ordering::Equal);
    }
}
