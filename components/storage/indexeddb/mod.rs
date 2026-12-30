/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

mod engines;

use std::borrow::ToOwned;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::thread;

use log::{debug, error, warn};
use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
use profile_traits::generic_callback::GenericCallback;
use profile_traits::mem::{
    ProcessReports, ProfilerChan as MemProfilerChan, Report, ReportKind, perform_memory_report,
};
use profile_traits::path;
use rusqlite::Error as RusqliteError;
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::generic_channel::{self, GenericReceiver, GenericSender, ReceiveError};
use servo_base::threadpool::ThreadPool;
use servo_url::origin::ImmutableOrigin;
use storage_traits::client_storage::StorageProxyMap;
use storage_traits::indexeddb::{
    AsyncOperation, BackendError, BackendResult, ConnectionMsg, CreateObjectResult, DatabaseInfo,
    DbResult, DeleteDatabaseMsg, IndexedDBThreadMsg, IndexedDBTxnMode, KeyPath, SyncOperation,
    TxnCompleteMsg,
};
use uuid::Uuid;

use crate::indexeddb::engines::{KvsEngine, KvsOperation, KvsTransaction, SqliteEngine};
use crate::shared::is_sqlite_disk_full_error;

pub trait IndexedDBThreadFactory {
    fn new(mem_profiler_chan: MemProfilerChan, reporter_name: String) -> Self;
}

impl IndexedDBThreadFactory for GenericSender<IndexedDBThreadMsg> {
    fn new(
        mem_profiler_chan: MemProfilerChan,
        reporter_name: String,
    ) -> GenericSender<IndexedDBThreadMsg> {
        let (chan, port) = generic_channel::channel().unwrap();
        let chan2 = chan.clone();

        let manager_sender = chan.clone();

        thread::Builder::new()
            .name("IndexedDBManager".to_owned())
            .spawn(move || {
                mem_profiler_chan.run_with_memory_reporting(
                    || IndexedDBManager::new(port, manager_sender).start(),
                    reporter_name,
                    chan2,
                    IndexedDBThreadMsg::CollectMemoryReport,
                );
            })
            .expect("Thread spawning failed");

        chan
    }
}

/// A key used to track databases.
#[derive(Clone, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
pub struct IndexedDBDescription {
    pub origin: ImmutableOrigin,
    pub name: String,
}

#[derive(MallocSizeOf)]
struct TxnInfo {
    created_seq: u64,
    mode: IndexedDBTxnMode,
    scope: FxHashSet<String>,
    issued: u64,
    next_unhandled: u64,
    handled_pending: FxHashSet<u64>,
}

#[derive(MallocSizeOf)]
enum PendingAbort {
    Script(GenericCallback<TxnCompleteMsg>),
    Abandoned,
}

#[derive(MallocSizeOf)]
struct IndexedDBEnvironment<E: KvsEngine> {
    engine: E,
    manager_sender: GenericSender<IndexedDBThreadMsg>,
    transactions: FxHashMap<u64, KvsTransaction>,
    next_created_seq: u64,
    txn_info: FxHashMap<u64, TxnInfo>,
    // When nonempty, lists every live transaction in creation order. All are
    // writers on one store, so only the head can start or commit.
    same_store_writers: VecDeque<u64>,
    queued_readwrite: VecDeque<u64>,
    queued_readonly: VecDeque<u64>,
    // Fast membership checks + de-dup for queued_*.
    queued_readwrite_set: FxHashSet<u64>,
    queued_readonly_set: FxHashSet<u64>,
    running_readwrite: Option<u64>,
    // SQLite allows only one writer, including between callback batches.
    writer: Option<u64>,
    deferred_upgrade: Option<Uuid>,
    pending_aborts: FxHashMap<u64, PendingAbort>,
    running_readonly: HashSet<u64>,
    pending_commit_callbacks: FxHashMap<u64, Vec<GenericCallback<TxnCompleteMsg>>>,
}

impl<E: KvsEngine> IndexedDBEnvironment<E> {
    fn new(
        engine: E,
        manager_sender: GenericSender<IndexedDBThreadMsg>,
    ) -> IndexedDBEnvironment<E> {
        IndexedDBEnvironment {
            engine,
            manager_sender,
            transactions: FxHashMap::default(),
            next_created_seq: 0,
            txn_info: FxHashMap::default(),
            same_store_writers: VecDeque::new(),
            queued_readwrite: VecDeque::new(),
            queued_readonly: VecDeque::new(),
            queued_readwrite_set: FxHashSet::default(),
            queued_readonly_set: FxHashSet::default(),
            running_readwrite: None,
            writer: None,
            deferred_upgrade: None,
            pending_aborts: FxHashMap::default(),
            running_readonly: HashSet::new(),
            pending_commit_callbacks: FxHashMap::default(),
        }
    }

    fn register_transaction(&mut self, txn: u64, mode: IndexedDBTxnMode, scope: Vec<String>) {
        if self.txn_info.contains_key(&txn) {
            return;
        }
        if mode == IndexedDBTxnMode::Readwrite &&
            scope.len() == 1 &&
            (self.txn_info.is_empty() ||
                self.same_store_writers
                    .front()
                    .is_some_and(|head| self.txn_info[head].scope.contains(&scope[0])))
        {
            self.same_store_writers.push_back(txn);
        } else {
            self.same_store_writers.clear();
        }
        let created_seq = self.next_created_seq;
        self.next_created_seq += 1;
        self.txn_info.insert(
            txn,
            TxnInfo {
                created_seq,
                mode: mode.clone(),
                scope: scope.into_iter().collect(),
                issued: 0,
                next_unhandled: 0,
                handled_pending: FxHashSet::default(),
            },
        );
        self.transactions
            .entry(txn)
            .or_insert_with(|| KvsTransaction {
                requests: VecDeque::new(),
                mode,
            });
    }

    fn begin_upgrade(
        &mut self,
        txn: u64,
        version: u64,
        scope: Vec<String>,
    ) -> Result<(), E::Error> {
        self.engine.begin_upgrade(txn, version)?;
        self.writer = Some(txn);
        self.register_transaction(txn, IndexedDBTxnMode::Versionchange, scope);
        Ok(())
    }

    fn scopes_overlap(a: &TxnInfo, b: &TxnInfo) -> bool {
        a.mode == IndexedDBTxnMode::Versionchange
            || b.mode == IndexedDBTxnMode::Versionchange
            || !a.scope.is_disjoint(&b.scope)
    }

    fn earlier_overlapping_live_exists<F>(&self, txn: u64, predicate: F) -> bool
    where
        F: Fn(&TxnInfo) -> bool,
    {
        let Some(current) = self.txn_info.get(&txn) else {
            return false;
        };
        self.txn_info.iter().any(|(other_txn, other)| {
            *other_txn != txn &&
                other.created_seq < current.created_seq &&
                Self::scopes_overlap(current, other) &&
                predicate(other)
        })
    }

    fn can_start_by_spec(&self, txn: u64) -> bool {
        if let Some(&head) = self.same_store_writers.front() {
            return txn == head;
        }
        let Some(info) = self.txn_info.get(&txn) else {
            return false;
        };
        match info.mode {
            IndexedDBTxnMode::Readonly => !self.earlier_overlapping_live_exists(txn, |other| {
                other.mode != IndexedDBTxnMode::Readonly
            }),
            IndexedDBTxnMode::Readwrite | IndexedDBTxnMode::Versionchange => {
                !self.earlier_overlapping_live_exists(txn, |_other| true)
            },
        }
    }

    fn enqueue_txn(&mut self, txn: u64, mode: &IndexedDBTxnMode) {
        match mode {
            IndexedDBTxnMode::Readonly => {
                if self.queued_readonly_set.insert(txn) {
                    self.queued_readonly.push_back(txn);
                }
            },
            _ => {
                if self.queued_readwrite_set.insert(txn) {
                    self.queued_readwrite.push_back(txn);
                }
            },
        }
    }

    fn queue_operation(
        &mut self,
        store_name: &str,
        serial_number: u64,
        request_id: u64,
        operation: AsyncOperation,
    ) {
        let Some(transaction) = self.transactions.get_mut(&serial_number) else {
            operation.notify_error(BackendError::Abort);
            return;
        };
        if self.pending_aborts.contains_key(&serial_number) {
            operation.notify_error(BackendError::Abort);
            return;
        }
        let info = self.txn_info.get_mut(&serial_number).unwrap();
        info.issued = info.issued.max(request_id + 1);
        transaction.requests.push_back(KvsOperation {
            operation,
            store_name: String::from(store_name),
        });
        // Schema messages are synchronous and can immediately follow this request.
        // Execute in manager receive order, without waiting for a script callback
        // or a batch-complete message that could be behind the schema change.
        if transaction.mode == IndexedDBTxnMode::Versionchange {
            self.engine.process_transaction(
                serial_number,
                KvsTransaction {
                    mode: IndexedDBTxnMode::Versionchange,
                    requests: std::mem::take(&mut transaction.requests),
                },
                Box::new(|| {}),
            );
            return;
        }
        if transaction.requests.len() == 1 {
            let mode = transaction.mode.clone();
            self.enqueue_txn(serial_number, &mode);
        }
    }

    /// <https://w3c.github.io/IndexedDB/#transaction-scheduling>
    fn schedule_transactions(&mut self, origin: ImmutableOrigin, db_name: &str) {
        let readonly_len = self.queued_readonly.len();
        for _ in 0..readonly_len {
            let Some(txn) = self.queued_readonly.pop_front() else {
                break;
            };

            self.queued_readonly_set.remove(&txn);

            let Some(transaction) = self.transactions.get(&txn) else {
                continue;
            };
            if self.running_readonly.contains(&txn) {
                if !transaction.requests.is_empty() && self.queued_readonly_set.insert(txn) {
                    self.queued_readonly.push_back(txn);
                }
                continue;
            }
            if transaction.requests.is_empty() {
                continue;
            }
            // Keep the first replies of overlapping readers in dispatch order. Later
            // batches can interleave; never wait for another reader to commit.
            let current = &self.txn_info[&txn];
            let waiting_for_first_reply = current.next_unhandled == 0
                && self.running_readonly.iter().any(|running| {
                    let other = &self.txn_info[running];
                    other.next_unhandled == 0 && Self::scopes_overlap(current, other)
                });
            if waiting_for_first_reply || !self.can_start_by_spec(txn) {
                if self.queued_readonly_set.insert(txn) {
                    self.queued_readonly.push_back(txn);
                }
                continue;
            }

            // Mark running and start async.
            // DO NOT clear here; clear on EngineTxnBatchComplete.
            self.running_readonly.insert(txn);
            self.start_transaction(origin.clone(), db_name.to_string(), txn, None);
        }

        // Start at most one readwrite txn.
        if self.running_readwrite.is_some() {
            return;
        }
        let readwrite_len = self.queued_readwrite.len();
        for _ in 0..readwrite_len {
            let Some(txn) = self.queued_readwrite.pop_front() else {
                break;
            };

            self.queued_readwrite_set.remove(&txn);

            let Some(transaction) = self.transactions.get(&txn) else {
                continue;
            };

            if self.writer.is_some_and(|owner| owner != txn) {
                if !transaction.requests.is_empty() && self.queued_readwrite_set.insert(txn) {
                    self.queued_readwrite.push_back(txn);
                }
                continue;
            }

            if transaction.requests.is_empty() {
                continue;
            }
            if !self.can_start_by_spec(txn) {
                if self.queued_readwrite_set.insert(txn) {
                    self.queued_readwrite.push_back(txn);
                }
                continue;
            }

            // Mark running and start async.
            // DO NOT clear here; clear on EngineTxnBatchComplete.
            self.running_readwrite = Some(txn);
            self.writer = Some(txn);
            self.start_transaction(origin, db_name.to_string(), txn, None);
            return;
        }
    }

    // Executes all requests for a transaction (without committing)
    fn start_transaction(
        &mut self,
        origin: ImmutableOrigin,
        db_name: String,
        txn: u64,
        sender: Option<GenericSender<BackendResult<()>>>,
    ) {
        // https://w3c.github.io/IndexedDB/#transaction-lifetime
        // Take the current queued batch of requests for this txn.
        // If more requests arrive while the engine is running, they’ll be queued into
        // transaction.requests and scheduled in a later batch once we receive EngineTxnBatchComplete.
        let (mode, requests) = match self.transactions.get_mut(&txn) {
            Some(transaction) => {
                let mode = transaction.mode.clone();
                let requests = std::mem::take(&mut transaction.requests);
                (mode, requests)
            },
            None => {
                // If a manual starter is waiting, treat as "nothing to do".
                if let Some(sender) = sender {
                    let _ = sender.send(Ok(()));
                }
                return;
            },
        };

        if requests.is_empty() {
            if let Some(sender) = sender {
                let _ = sender.send(Ok(()));
            }
            // Important: if there was no work, do NOT send EngineTxnBatchComplete,
            // otherwise we can create a pointless reschedule loop.
            return;
        }

        let manager_sender = self.manager_sender.clone();
        self.engine.process_transaction(
            txn,
            KvsTransaction { mode, requests },
            Box::new(move || {
                // Notify the manager thread when the engine finishes so it can:
                // - clear running_readonly / running_readwrite
                // - re-run scheduling (maybe start next queued txn or next batch)
                if let Err(err) = manager_sender.send(IndexedDBThreadMsg::EngineTxnBatchComplete {
                    origin,
                    db_name,
                    txn,
                }) {
                    error!(
                        "Failed to send IndexedDBThreadMsg::EngineTxnBatchComplete: {:?}",
                        err
                    );
                    // TODO: Prevent backend/manager shutdown while a transaction batch is
                    // running so completion notification cannot be dropped in normal flow.
                }

                // We have a sender if the transaction is started manually, and they
                // probably want to know when it is finished.
                if let Some(sender) = sender {
                    let _ = sender.send(Ok(()));
                }
            }),
        );
    }

    fn mark_request_handled(&mut self, txn: u64, request_id: u64) {
        let Some(info) = self.txn_info.get_mut(&txn) else {
            return;
        };
        if request_id == info.next_unhandled {
            info.next_unhandled += 1;
            while info.handled_pending.remove(&info.next_unhandled) {
                info.next_unhandled += 1;
            }
        } else if request_id > info.next_unhandled {
            info.handled_pending.insert(request_id);
        }
    }

    fn can_notify_txn_maybe_commit(&self, txn: u64) -> bool {
        if self.running_readwrite == Some(txn) || self.running_readonly.contains(&txn) {
            return false;
        }
        // Avoid if the txn is still queued or has queued operations.
        if self.queued_readonly_set.contains(&txn) || self.queued_readwrite_set.contains(&txn) {
            return false;
        }
        self.transactions
            .get(&txn)
            .is_some_and(|t| t.requests.is_empty())
    }

    fn can_commit_now(&self, txn: u64) -> bool {
        self.can_notify_txn_maybe_commit(txn)
            && self
                .txn_info
                .get(&txn)
                .is_some_and(|info| info.next_unhandled == info.issued)
            && self.can_start_by_spec(txn)
    }

    fn queue_pending_commit_callback(
        &mut self,
        txn: u64,
        callback: GenericCallback<TxnCompleteMsg>,
    ) {
        self.pending_commit_callbacks
            .entry(txn)
            .or_default()
            .push(callback);
    }

    fn take_pending_commit_callbacks(&mut self, txn: u64) -> Vec<GenericCallback<TxnCompleteMsg>> {
        self.pending_commit_callbacks
            .remove(&txn)
            .unwrap_or_default()
    }

    fn maybe_commit_candidates(&self) -> Vec<u64> {
        if let Some(&head) = self.same_store_writers.front() {
            return if self.can_commit_now(head) {
                vec![head]
            } else {
                Vec::new()
            };
        }
        let mut candidates: Vec<(u64, u64)> = self
            .txn_info
            .iter()
            .filter_map(|(txn, info)| {
                if !self.can_commit_now(*txn) {
                    return None;
                }
                Some((*txn, info.created_seq))
            })
            .collect();
        candidates.sort_by_key(|(_, created_seq)| *created_seq);
        candidates.into_iter().map(|(txn, _)| txn).collect()
    }

    fn finish_transaction(&mut self, txn: u64) {
        // A global can disappear while the worker still owns the SQLite
        // connection. Keep its writer slot until the worker hands it back.
        if self.running_readwrite == Some(txn) || self.running_readonly.contains(&txn) {
            self.pending_aborts.insert(txn, PendingAbort::Abandoned);
            return;
        }
        if self.txn_info.remove(&txn).is_some() {
            if self.same_store_writers.front() == Some(&txn) {
                self.same_store_writers.pop_front();
            } else {
                // Out-of-order abandonment: use the general scheduler until idle.
                self.same_store_writers.clear();
            }
        }
        if self.transactions.contains_key(&txn) {
            self.abort_transaction(txn);
        }
    }

    fn abort_transaction(&mut self, txn: u64) {
        self.engine.abort_transaction(txn);
        if self.writer == Some(txn) {
            self.writer = None;
        }

        // Keep scheduling metadata until script reports TransactionFinished.
        // https://w3c.github.io/IndexedDB/#transaction-lifetime
        if let Some(transaction) = self.transactions.remove(&txn) {
            for request in transaction.requests {
                request.operation.notify_error(BackendError::Abort);
            }
        }
        self.queued_readonly.retain(|queued| *queued != txn);
        self.queued_readwrite.retain(|queued| *queued != txn);
        self.queued_readonly_set.remove(&txn);
        self.queued_readwrite_set.remove(&txn);
        if self.running_readwrite == Some(txn) {
            self.running_readwrite = None;
        }
        self.running_readonly.remove(&txn);
        self.pending_aborts.remove(&txn);
        self.pending_commit_callbacks.remove(&txn);
    }

    #[cfg(test)]
    fn key_generator_current_number(&self, store_name: &str) -> Option<i64> {
        self.engine.key_generator_current_number(store_name)
    }

    fn object_store_names(&self) -> DbResult<Vec<String>> {
        self.engine
            .object_store_names()
            .map_err(|err| format!("{err:?}"))
    }

    fn create_index(
        &self,
        store_name: &str,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> DbResult<CreateObjectResult> {
        self.engine
            .create_index(store_name, index_name, key_path, unique, multi_entry)
            .map_err(|err| format!("{err:?}"))
    }

    fn delete_index(&self, store_name: &str, index_name: String) -> DbResult<()> {
        self.engine
            .delete_index(store_name, index_name)
            .map_err(|err| format!("{err:?}"))
    }

    fn create_object_store(
        &mut self,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> DbResult<CreateObjectResult> {
        self.engine
            .create_store(store_name, key_path, auto_increment)
            .map_err(|err| format!("{err:?}"))
    }

    fn delete_object_store(&mut self, store_name: &str) -> DbResult<()> {
        // https://www.w3.org/TR/IndexedDB-3/#dom-idbdatabase-deleteobjectstore
        // Step 7. Destroy store.
        self.engine
            .delete_store(store_name)
            .map_err(|err| format!("{err:?}"))
    }

    // A delayed message from an abandoned upgrade must not affect a later one.
    fn change_schema<T>(
        &mut self,
        txn: u64,
        change: impl FnOnce(&mut Self) -> DbResult<T>,
    ) -> BackendResult<T> {
        if self.engine.active_upgrade() != Some(txn) {
            return Err(BackendError::Abort);
        }
        change(self).map_err(|error| {
            self.abort_transaction(txn);
            BackendError::from(error)
        })
    }

    fn version(&self) -> Result<u64, E::Error> {
        self.engine.version()
    }

    fn set_version(&mut self, version: u64) -> DbResult<()> {
        self.engine
            .set_version(version)
            .map_err(|err| format!("{err:?}"))
    }
}

fn backend_error_from_sqlite_error(err: RusqliteError) -> BackendError {
    if is_sqlite_disk_full_error(&err) {
        BackendError::QuotaExceeded
    } else {
        BackendError::DbErr(format!("{err:?}"))
    }
}

/// <https://w3c.github.io/IndexedDB/#delete-a-database>
#[derive(MallocSizeOf)]
enum DeleteState {
    Queued,
    Waiting {
        old_version: u64,
        pending_versionchange: HashSet<Uuid>,
        blocked_sent: bool,
    },
    Deleting,
    Done,
}

/// <https://w3c.github.io/IndexedDB/#request-open-request>
/// Used here to implement the
/// <https://w3c.github.io/IndexedDB/#connection-queue>
#[derive(MallocSizeOf)]
enum OpenRequest {
    Open {
        /// The callback used to send a result to script.
        sender: GenericCallback<ConnectionMsg>,

        /// The name of the database.
        db_name: String,

        /// Optionnaly, a requested db version.
        /// Note: when the open algorithm starts, this will be mutated and set to something as per the algo.
        version: Option<u64>,

        /// <https://w3c.github.io/IndexedDB/#request-processed-flag>
        processed: bool,

        /// Optionally, a version pending upgrade.
        pending_upgrade: Option<VersionUpgrade>,

        /// This request is pending on these connections to close.
        pending_close: HashSet<Uuid>,

        /// This request is pending on these connections to fire a versionchange event.
        /// Note: This starts as equal to `pending_close`, but when all events have fired,
        /// not all connections need to have closed, in which case the `blocked` event
        /// is fired on this request.
        pending_versionchange: HashSet<Uuid>,

        id: Uuid,

        /// <https://storage.spec.whatwg.org/#storage-proxy-map>
        proxy_map: StorageProxyMap,
    },
    Delete {
        sender: GenericCallback<DeleteDatabaseMsg>,
        state: DeleteState,
        id: Uuid,

        /// <https://storage.spec.whatwg.org/#storage-proxy-map>
        proxy_map: StorageProxyMap,
    },
}

impl OpenRequest {
    fn get_id(&self) -> Uuid {
        let id = match self {
            OpenRequest::Open {
                sender: _,
                db_name: _,
                version: _,
                processed: _,
                pending_upgrade: _,
                pending_close: _,
                pending_versionchange: _,
                id,
                proxy_map: _,
            } => id,
            OpenRequest::Delete { id, .. } => id,
        };
        *id
    }

    fn is_open(&self) -> bool {
        match self {
            OpenRequest::Open {
                sender: _,
                db_name: _,
                version: _,
                processed: _,
                pending_upgrade: _,
                pending_close: _,
                pending_versionchange: _,
                id: _,
                proxy_map: _,
            } => true,
            OpenRequest::Delete { .. } => false,
        }
    }

    /// An open request remains pending until it has been processed,
    /// and while waiting on upgrade completion or other connections.
    fn is_pending(&self) -> bool {
        match self {
            OpenRequest::Open {
                sender: _,
                db_name: _,
                version: _,
                processed,
                pending_upgrade,
                pending_close,
                pending_versionchange,
                id: _,
                proxy_map: _,
            } => {
                !processed ||
                    pending_upgrade.is_some() ||
                    !pending_close.is_empty() ||
                    !pending_versionchange.is_empty()
            },
            OpenRequest::Delete { state, .. } => !matches!(state, DeleteState::Done),
        }
    }

    /// Abort the open request,
    /// optionally returning a version to revert to.
    fn abort(&self) -> Option<VersionUpgrade> {
        match self {
            OpenRequest::Open {
                sender,
                db_name,
                version: _,
                processed: _,
                pending_close: _,
                pending_versionchange: _,
                pending_upgrade,
                id,
                proxy_map: _,
            } => {
                if sender
                    .send(ConnectionMsg::AbortError {
                        name: db_name.clone(),
                        id: *id,
                    })
                    .is_err()
                {
                    error!("Failed to send ConnectionMsg::Connection to script.");
                };
                pending_upgrade.clone()
            },
            OpenRequest::Delete { sender, .. } => {
                if sender
                    .send(DeleteDatabaseMsg::Finished(Err(BackendError::DbNotFound)))
                    .is_err()
                {
                    error!("Failed to send result of database delete to script.");
                };
                None
            },
        }
    }
}

#[derive(Clone, MallocSizeOf)]
struct VersionUpgrade {
    old: u64,
    new: u64,
    transaction: u64,
}

/// <https://w3c.github.io/IndexedDB/#connection>
#[derive(MallocSizeOf)]
struct Connection {
    /// <https://w3c.github.io/IndexedDB/#connection-close-pending-flag>
    close_pending: bool,

    /// The callback used to send a result to script.
    sender: GenericCallback<ConnectionMsg>,
}

struct IndexedDBManager {
    port: GenericReceiver<IndexedDBThreadMsg>,
    manager_sender: GenericSender<IndexedDBThreadMsg>,
    databases: HashMap<IndexedDBDescription, IndexedDBEnvironment<SqliteEngine>>,
    thread_pool: Arc<ThreadPool>,

    /// Script IDs have a nonzero low word. Reserve zero there for upgrades.
    next_upgrade: u32,

    /// <https://w3c.github.io/IndexedDB/#connection-queue>
    connection_queues: HashMap<IndexedDBDescription, VecDeque<OpenRequest>>,

    /// <https://w3c.github.io/IndexedDB/#connection>
    connections: HashMap<IndexedDBDescription, HashMap<Uuid, Connection>>,
}

impl IndexedDBManager {
    fn new(
        port: GenericReceiver<IndexedDBThreadMsg>,
        manager_sender: GenericSender<IndexedDBThreadMsg>,
    ) -> IndexedDBManager {
        debug!("New indexedDBManager");

        IndexedDBManager {
            port,
            manager_sender,
            databases: HashMap::new(),
            thread_pool: ThreadPool::global(),
            next_upgrade: 0,
            connection_queues: Default::default(),
            connections: Default::default(),
        }
    }
}

impl IndexedDBManager {
    fn start(&mut self) {
        loop {
            // FIXME:(arihant2math) No message *most likely* means that
            // the ipc sender has been dropped, so we break the look
            let message = match self.port.recv() {
                Ok(msg) => msg,
                Err(ReceiveError::Disconnected) => {
                    break;
                },
                Err(e) => {
                    warn!("Error in IndexedDB thread: {e:?}");
                    continue;
                },
            };
            match message {
                IndexedDBThreadMsg::Sync(SyncOperation::Exit(sender)) => {
                    let _ = sender.send(());
                    break;
                },
                IndexedDBThreadMsg::Sync(operation) => {
                    self.handle_sync_operation(operation);
                },
                IndexedDBThreadMsg::Async(
                    origin,
                    db_name,
                    store_name,
                    txn,
                    request_id,
                    _mode,
                    operation,
                ) => {
                    if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                        // Queues an operation for a transaction without starting it
                        db.queue_operation(&store_name, txn, request_id, operation);
                        db.schedule_transactions(origin, &db_name);
                    } else {
                        operation.notify_error(BackendError::Abort);
                    }
                },
                IndexedDBThreadMsg::EngineTxnBatchComplete {
                    origin,
                    db_name,
                    txn,
                } => {
                    let should_notify =
                        if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                            // Decide which running flag to clear based on txn mode.
                            let mode = db.transactions.get(&txn).map(|t| t.mode.clone());

                            match mode {
                                Some(IndexedDBTxnMode::Readonly) => {
                                    db.running_readonly.remove(&txn);
                                },
                                Some(_) if db.running_readwrite == Some(txn) => {
                                    db.running_readwrite = None;
                                },
                                Some(_) => {},
                                None => {
                                    // txn might have been aborted/removed; nothing to clear
                                },
                            }

                            if let Some(abort) = db.pending_aborts.remove(&txn) {
                                match abort {
                                    PendingAbort::Script(callback) => self.handle_sync_operation(
                                        SyncOperation::Abort(callback, origin, db_name, txn),
                                    ),
                                    PendingAbort::Abandoned => {
                                        self.finish_transactions(origin, db_name, [txn]);
                                    },
                                }
                                continue;
                            }
                            // If more requests were queued while this batch was running,
                            // schedule again now.
                            db.schedule_transactions(origin.clone(), &db_name);
                            db.can_notify_txn_maybe_commit(txn)
                        } else {
                            false
                        };
                    if should_notify {
                        self.handle_sync_operation(SyncOperation::TxnMaybeCommit {
                            origin,
                            db_name,
                            txn,
                        });
                    }
                },
                IndexedDBThreadMsg::DeleteDatabaseComplete {
                    origin,
                    db_name,
                    id,
                    result,
                } => {
                    let key = IndexedDBDescription {
                        origin,
                        name: db_name,
                    };
                    if let Some(OpenRequest::Delete {
                        sender,
                        state,
                        id: current,
                        ..
                    }) = self
                        .connection_queues
                        .get_mut(&key)
                        .and_then(|queue| queue.front_mut())
                        && *current == id
                        && matches!(state, DeleteState::Deleting)
                    {
                        *state = DeleteState::Done;
                        let _ = sender.send(DeleteDatabaseMsg::Finished(result));
                        self.maybe_remove_front_from_queue(&key);
                        self.advance_connection_queue(key);
                    }
                },
                IndexedDBThreadMsg::CollectMemoryReport(sender) => {
                    let reports = self.collect_memory_reports();
                    sender.send(ProcessReports::new(reports));
                },
            }
        }
    }

    fn dispatch_txn_maybe_commit(&self, origin: ImmutableOrigin, db_name: String, txn: u64) {
        let key = IndexedDBDescription {
            origin,
            name: db_name.clone(),
        };
        let Some(connections) = self.connections.get(&key) else {
            return;
        };
        for connection in connections.values() {
            if connection.close_pending {
                continue;
            }
            let _ = connection.sender.send(ConnectionMsg::TxnMaybeCommit {
                db_name: db_name.clone(),
                txn,
            });
        }
    }

    fn finish_transactions(
        &mut self,
        origin: ImmutableOrigin,
        db_name: String,
        txns: impl IntoIterator<Item = u64>,
    ) {
        let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) else {
            return;
        };
        // Remove the whole global's queued work before waking any waiters.
        for txn in txns {
            db.finish_transaction(txn);
        }
        if db.txn_info.is_empty() {
            let waiting = db.deferred_upgrade.take();
            let key = IndexedDBDescription {
                origin,
                name: db_name,
            };
            match self
                .connection_queues
                .get(&key)
                .and_then(|queue| queue.front())
            {
                Some(OpenRequest::Open {
                    id,
                    version: Some(version),
                    ..
                }) if Some(*id) == waiting => {
                    self.upgrade_database(key.clone(), *version);
                    if self.maybe_remove_front_from_queue(&key) {
                        self.advance_connection_queue(key);
                    }
                },
                Some(OpenRequest::Delete { .. }) => self.advance_connection_queue(key),
                _ => {},
            }
            return;
        }
        db.schedule_transactions(origin.clone(), &db_name);
        for candidate in db.maybe_commit_candidates() {
            self.handle_txn_maybe_commit(origin.clone(), db_name.clone(), candidate);
        }
    }

    fn handle_txn_maybe_commit(&mut self, origin: ImmutableOrigin, db_name: String, txn: u64) {
        let key = IndexedDBDescription {
            origin: origin.clone(),
            name: db_name.clone(),
        };
        let (callbacks, result) = {
            let Some(db) = self.databases.get_mut(&key) else {
                return;
            };
            if !db.can_commit_now(txn) {
                return;
            }
            let callbacks = db.take_pending_commit_callbacks(txn);
            if callbacks.is_empty() {
                self.dispatch_txn_maybe_commit(origin, db_name, txn);
                return;
            }
            let result = db
                .engine
                .commit_transaction(txn)
                .map_err(backend_error_from_sqlite_error);
            db.transactions.remove(&txn);
            if db.writer == Some(txn) {
                db.writer = None;
            }
            db.schedule_transactions(origin.clone(), &db_name);
            (callbacks, result)
        };

        for callback in callbacks {
            if callback
                .send(TxnCompleteMsg {
                    origin: origin.clone(),
                    db_name: db_name.clone(),
                    txn,
                    result: result.clone(),
                })
                .is_err()
            {
                error!(
                    "Failed to send deferred commit completion for db '{}' txn {}.",
                    db_name, txn
                );
            }
        }
    }

    /// Handle when an upgrade transaction finishes in script.
    fn handle_upgrade_transaction_finished(
        &mut self,
        name: String,
        origin: ImmutableOrigin,
        txn: u64,
        committed: bool,
    ) {
        let key = IndexedDBDescription {
            name: name.clone(),
            origin: origin.clone(),
        };

        if committed {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(false, "A connection queue should exist.");
            };
            let Some(front) = queue.front() else {
                return debug_assert!(false, "A pending open request should exist.");
            };
            let OpenRequest::Open {
                pending_upgrade: Some(pending_upgrade),
                ..
            } = front
            else {
                return;
            };
            if pending_upgrade.transaction != txn {
                return;
            }

            let Some(open_request) = queue.pop_front() else {
                return;
            };
            let OpenRequest::Open {
                sender,
                db_name,
                version: _,
                processed: _,
                pending_upgrade: Some(pending_upgrade),
                pending_close: _,
                pending_versionchange: _,
                id,
                proxy_map: _,
            } = open_request
            else {
                return;
            };
            let VersionUpgrade { new, .. } = pending_upgrade;
            let object_store_names = self
                .databases
                .get(&key)
                .and_then(|db| db.object_store_names().ok())
                .unwrap_or_default();
            if sender
                .send(ConnectionMsg::Connection {
                    id,
                    name: db_name,
                    version: new,
                    upgraded: true,
                    object_store_names,
                })
                .is_err()
            {
                error!("Failed to send ConnectionMsg::Connection to script.");
            };

            self.advance_connection_queue(key);
            return;
        }

        let (request_id, proxy_map) = {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(false, "A connection queue should exist.");
            };
            let Some(front) = queue.front() else {
                return debug_assert!(false, "A pending open request should exist.");
            };
            let OpenRequest::Open {
                pending_upgrade: Some(pending_upgrade),
                id,
                proxy_map,
                db_name: _,
                ..
            } = front
            else {
                return;
            };
            if pending_upgrade.transaction != txn {
                return;
            }
            (*id, (*proxy_map).clone())
        };

        self.abort_pending_upgrade(name, request_id, origin, &proxy_map);
    }

    /// Run the next open request in the queue.
    fn advance_connection_queue(&mut self, key: IndexedDBDescription) {
        loop {
            let is_open = {
                let Some(queue) = self.connection_queues.get_mut(&key) else {
                    return;
                };
                if queue.is_empty() {
                    return;
                }
                queue.front().expect("Queue is not empty.").is_open()
            };

            if is_open {
                self.open_database(key.clone());
            } else {
                self.delete_database(key.clone());
            }

            let was_pruned = self.maybe_remove_front_from_queue(&key);

            if !was_pruned {
                // Both opens and deletes can suspend at the head of the queue.
                break;
            }
        }
    }

    /// Remove the record at the front if it is not pending.
    fn maybe_remove_front_from_queue(&mut self, key: &IndexedDBDescription) -> bool {
        let (is_empty, was_pruned) = {
            let Some(queue) = self.connection_queues.get_mut(key) else {
                debug_assert!(false, "A connection queue should exist.");
                return false;
            };
            let mut pruned = false;
            let front_is_pending = queue.front().map(|record| record.is_pending());
            if let Some(is_pending) = front_is_pending &&
                !is_pending
            {
                queue.pop_front().expect("Queue has a non-pending item.");
                pruned = true
            }
            (queue.is_empty(), pruned)
        };
        if is_empty {
            self.connection_queues.remove(key);
        }
        was_pruned
    }

    fn remove_connection(&mut self, key: &IndexedDBDescription, id: &Uuid) {
        let is_empty = {
            let Some(connections) = self.connections.get_mut(key) else {
                return debug!("Connection already removed.");
            };
            connections.remove(id);
            connections.is_empty()
        };

        if is_empty {
            self.connections.remove(key);
        }
    }

    /// Revert the backing database state after aborting an upgrade transaction.
    ///
    /// <https://w3c.github.io/IndexedDB/#abort-an-upgrade-transaction>
    /// IndexedDB §5.8 step 3 restores the previous version, or `0` if the database
    /// was newly created. Step 4 restores the previous object store set, or the
    /// empty set if the database was newly created. Servo eagerly creates the
    /// backing database with version `0` and no stores during open, so aborting
    /// that first upgrade must roll back to the pre-creation state by deleting the
    /// placeholder backing store entirely.
    ///
    /// Related: <https://github.com/servo/servo/pull/42998>
    fn revert_aborted_upgrade(
        &mut self,
        key: &IndexedDBDescription,
        transaction: u64,
        proxy_map: &StorageProxyMap,
    ) {
        let Some(db) = self.databases.get_mut(key) else {
            return;
        };
        // A disappearing global may skip Abort and TransactionFinished. A late
        // teardown after COMMIT must not delete a committed first version.
        db.finish_transaction(transaction);
        if matches!(db.version(), Ok(0)) {
            if let Some(db) = self.databases.remove(key) {
                // Note: ensure db is dropped before deleting directory,
                // to get around windows file locks.
                drop(db);
                let response = proxy_map
                    .handle
                    .delete_database(proxy_map.bottle_id, key.name.clone())
                    .recv();
                if response.is_err() {
                    error!("Failed to communicate with client storage.");
                    return;
                }
                if response.unwrap().is_err() {
                    error!("Failed to delete database {:?}", key.name);
                }
            }
        }
    }

    /// Aborting the current upgrade for an origin.
    // https://w3c.github.io/IndexedDB/#abort-an-upgrade-transaction
    fn abort_pending_upgrade(
        &mut self,
        name: String,
        id: Uuid,
        origin: ImmutableOrigin,
        proxy_map: &StorageProxyMap,
    ) {
        let key = IndexedDBDescription { name, origin };
        let upgrade = {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return debug_assert!(
                    false,
                    "There should be a connection queue for the aborted upgrade."
                );
            };
            let Some(open_request) = queue.pop_front() else {
                return debug_assert!(false, "There should be an open request to upgrade.");
            };
            if open_request.get_id() != id {
                return debug_assert!(
                    false,
                    "Open request to abort should be at the head of the queue."
                );
            }
            open_request.abort()
        };
        if let Some(upgrade) = upgrade {
            self.revert_aborted_upgrade(&key, upgrade.transaction, proxy_map);
        }

        self.remove_connection(&key, &id);

        self.advance_connection_queue(key);
    }

    /// Aborting all upgrades for an origin
    // https://w3c.github.io/IndexedDB/#abort-an-upgrade-transaction
    fn abort_pending_upgrades(
        &mut self,
        pending_upgrades: HashMap<String, HashSet<Uuid>>,
        origin: ImmutableOrigin,
        proxy_map: StorageProxyMap,
    ) {
        for (name, ids) in pending_upgrades.into_iter() {
            let mut upgrade_to_revert: Option<VersionUpgrade> = None;
            let key = IndexedDBDescription {
                name: name.clone(),
                origin: origin.clone(),
            };
            for id in ids.iter() {
                self.remove_connection(&key, id);
            }
            let removed_front;
            {
                let is_empty = {
                    let Some(queue) = self.connection_queues.get_mut(&key) else {
                        continue;
                    };
                    removed_front = queue
                        .front()
                        .is_some_and(|front| ids.contains(&front.get_id()));
                    queue.retain_mut(|open_request| {
                        if ids.contains(&open_request.get_id()) {
                            let upgrade = open_request.abort();
                            if upgrade_to_revert.is_none()
                                && let Some(upgrade) = upgrade
                            {
                                upgrade_to_revert = Some(upgrade);
                            }
                            false
                        } else {
                            true
                        }
                    });
                    queue.is_empty()
                };
                if is_empty {
                    self.connection_queues.remove(&key);
                }
            }
            if let Some(upgrade) = upgrade_to_revert {
                self.revert_aborted_upgrade(&key, upgrade.transaction, &proxy_map);
            }
            if removed_front {
                self.advance_connection_queue(key);
            } else if let Some(OpenRequest::Delete {
                state:
                    DeleteState::Waiting {
                        pending_versionchange,
                        ..
                    },
                ..
            }) = self
                .connection_queues
                .get_mut(&key)
                .and_then(|queue| queue.front_mut())
            {
                // A discarded global will not acknowledge its queued events.
                pending_versionchange.retain(|id| !ids.contains(id));
                self.advance_connection_queue(key);
            }
        }
    }

    /// <https://w3c.github.io/IndexedDB/#open-a-database-connection>
    fn open_a_database_connection(
        &mut self,
        sender: GenericCallback<ConnectionMsg>,
        origin: ImmutableOrigin,
        db_name: String,
        version: Option<u64>,
        id: Uuid,
        proxy_map: StorageProxyMap,
    ) {
        let key = IndexedDBDescription {
            name: db_name.clone(),
            origin,
        };
        let open_request = OpenRequest::Open {
            sender,
            db_name,
            version,
            processed: false,
            pending_close: Default::default(),
            pending_versionchange: Default::default(),
            pending_upgrade: None,
            id,
            proxy_map,
        };
        let should_continue = {
            // Step 1: Let queue be the connection queue for storageKey and name.
            let queue = self.connection_queues.entry(key.clone()).or_default();

            // Step 2: Add request to queue.
            queue.push_back(open_request);
            queue.len() == 1
        };

        // Step 3: Wait until all previous requests in queue have been processed.
        if should_continue {
            self.open_database(key.clone());
            self.maybe_remove_front_from_queue(&key);
        }
    }

    fn get_database(
        &self,
        origin: ImmutableOrigin,
        db_name: String,
    ) -> Option<&IndexedDBEnvironment<SqliteEngine>> {
        let idb_description = IndexedDBDescription {
            origin,
            name: db_name,
        };

        self.databases.get(&idb_description)
    }

    fn get_database_mut(
        &mut self,
        origin: ImmutableOrigin,
        db_name: String,
    ) -> Option<&mut IndexedDBEnvironment<SqliteEngine>> {
        let idb_description = IndexedDBDescription {
            origin,
            name: db_name,
        };

        self.databases.get_mut(&idb_description)
    }

    /// <https://w3c.github.io/IndexedDB/#upgrade-a-database>
    /// To upgrade a database with connection (a connection),
    /// a new version, and a request, run these steps:
    fn upgrade_database(&mut self, key: IndexedDBDescription, new_version: u64) {
        let Some(queue) = self.connection_queues.get_mut(&key) else {
            return debug_assert!(false, "A connection queue should exist.");
        };
        let Some(open_request) = queue.front_mut() else {
            return debug_assert!(false, "An open request should be in the queue.");
        };
        let OpenRequest::Open {
            sender,
            db_name,
            version: _,
            processed,
            id,
            pending_close: _,
            pending_versionchange: _,
            pending_upgrade,
            proxy_map,
        } = open_request
        else {
            return;
        };

        // Step 1: Let db be connection’s database.
        let db = self
            .databases
            .get_mut(&key)
            .expect("Db should have been opened.");

        // A close can reach the manager before the last transaction finishes.
        // Its writer needs this same event loop to commit and release SQLite.
        if !db.txn_info.is_empty() {
            db.deferred_upgrade = Some(*id);
            return;
        }

        // Step 2: Let transaction be a new upgrade transaction with connection used as connection.
        let transaction = u64::from(self.next_upgrade) << 32;
        self.next_upgrade = self.next_upgrade.checked_add(1).expect("upgrade ID exhausted");

        // Steps 3–9: begin before publishing the new version, even when the
        // upgrade never issues a data request.
        *processed = true;
        let start = db.version().and_then(|old| {
            let scope = db.engine.object_store_names()?;
            db.begin_upgrade(transaction, new_version, scope.clone())?;
            Ok((old, scope))
        });
        let (old_version, scope) = match start {
            Ok(started) => started,
            Err(error) => {
                let id = *id;
                let _ = sender.send(ConnectionMsg::DatabaseError {
                    id,
                    name: db_name.clone(),
                    error: backend_error_from_sqlite_error(error),
                });
                let proxy_map = proxy_map.clone();
                self.revert_aborted_upgrade(&key, transaction, &proxy_map);
                self.remove_connection(&key, &id);
                return;
            },
        };
        let upgrade = VersionUpgrade {
            old: old_version,
            new: new_version,
            transaction,
        };

        // Step 10: Queue a database task to run these steps.
        if sender
            .send(ConnectionMsg::Upgrade {
                id: *id,
                name: db_name.clone(),
                version: new_version,
                old_version,
                transaction,
                object_store_names: scope,
            })
            .is_err()
        {
            let id = *id;
            let proxy_map = proxy_map.clone();
            self.revert_aborted_upgrade(&key, transaction, &proxy_map);
            self.remove_connection(&key, &id);
            return;
        }

        // Step 11: Wait for transaction to finish.
        // Queue progression remains blocked while `pending_upgrade` is set.
        *pending_upgrade = Some(upgrade);
    }

    /// <https://w3c.github.io/IndexedDB/#open-a-database-connection>
    fn handle_version_change_done(
        &mut self,
        name: String,
        from_id: Uuid,
        old_version: u64,
        origin: ImmutableOrigin,
    ) {
        let key = IndexedDBDescription {
            name: name.clone(),
            origin,
        };
        let (can_upgrade, version) = {
            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return;
            };
            let Some(open_request) = queue.front_mut() else {
                return;
            };
            if let OpenRequest::Delete { state, .. } = open_request {
                if let DeleteState::Waiting {
                    pending_versionchange,
                    ..
                } = state
                    && pending_versionchange.remove(&from_id)
                {
                    self.advance_connection_queue(key);
                }
                return;
            }
            let OpenRequest::Open {
                sender,
                db_name: _,
                version,
                id,
                pending_upgrade: _,
                processed: _,
                pending_versionchange,
                pending_close,
                proxy_map: _,
            } = open_request
            else {
                return debug_assert!(
                    false,
                    "An request to open a connection should be in the queue."
                );
            };
            if !pending_versionchange.remove(&from_id) {
                return;
            }

            // Step 10.3: Wait for all of the events to be fired.
            if !pending_versionchange.is_empty() {
                return;
            }

            let Some(version) = *version else {
                return debug_assert!(
                    false,
                    "An upgrade version should have been determined by now."
                );
            };

            // Step 10.4: If any of the connections in openConnections are still not closed,
            // queue a database task to fire a version change event named blocked
            // at request with db’s version and version.
            if !pending_close.is_empty() &&
                sender
                    .send(ConnectionMsg::Blocked {
                        name,
                        id: *id,
                        version,
                        old_version,
                    })
                    .is_err()
            {
                return debug!("Script exit during indexeddb database open");
            }

            (pending_close.is_empty(), version)
        };

        // Step 10.5: Wait until all connections in openConnections are closed.
        // Note: if we still need to wait, the algorithm will continue in the handling of the close message.
        if can_upgrade {
            // Step 10.6: Run upgrade a database using connection, version and request.
            self.upgrade_database(key.clone(), version);

            let was_pruned = self.maybe_remove_front_from_queue(&key);
            if was_pruned {
                self.advance_connection_queue(key);
            }
        }
    }

    /// <https://w3c.github.io/IndexedDB/#open-a-database-connection>
    /// The part where the open request is ready for processing.
    fn open_database(&mut self, key: IndexedDBDescription) {
        let Some(queue) = self.connection_queues.get_mut(&key) else {
            return debug_assert!(false, "A connection queue should exist.");
        };
        let Some(open_request) = queue.front_mut() else {
            return debug_assert!(false, "An open request should be in the queue.");
        };
        let OpenRequest::Open {
            sender,
            db_name,
            version,
            id,
            processed,
            pending_upgrade: _pending_upgrade,
            pending_close,
            pending_versionchange,
            proxy_map,
        } = open_request
        else {
            return debug_assert!(
                false,
                "An request to open a connection should be in the queue."
            );
        };

        let requested_version = *version;

        // Step 4: Let db be the database named name in origin, or null otherwise.
        let db_version = match self.databases.entry(key.clone()) {
            Entry::Vacant(e) => {
                // Step 5: If version is undefined, let version be 1 if db is null, or db’s version otherwise.
                // Note: done below with the zero as first tuple item.

                // https://www.w3.org/TR/IndexedDB/#open-a-database-connection
                // Step 6: If db is null, let db be a new database
                // with name name, version 0 (zero), and with no object stores.
                // If this fails for any reason, return an appropriate error
                // (e.g. a "QuotaExceededError" or "UnknownError" DOMException).
                let Ok(response) = proxy_map
                    .handle
                    .create_database(proxy_map.bottle_id, db_name.clone())
                    .recv()
                else {
                    if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                        id: *id,
                        name: db_name.clone(),
                        error: BackendError::DbErr(
                            "Failed to communicate with client storage.".to_string(),
                        ),
                    }) {
                        debug!("Script exit during indexeddb database open {:?}", e);
                    }
                    return;
                };
                let (path, created) = match response {
                    Ok((path, created)) => (path, created),
                    Err(err) => {
                        if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                            id: *id,
                            name: db_name.clone(),
                            error: BackendError::DbErr(format!("{err:?}")),
                        }) {
                            debug!("Script exit during indexeddb database open {:?}", e);
                        }
                        return;
                    },
                };
                let engine = match SqliteEngine::new(path, created, &key, self.thread_pool.clone())
                {
                    Ok(engine) => engine,
                    Err(err) => {
                        let error = backend_error_from_sqlite_error(err);
                        if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                            id: *id,
                            name: db_name.clone(),
                            error,
                        }) {
                            debug!("Script exit during indexeddb database open {:?}", e);
                        }
                        *processed = true;
                        return;
                    },
                };
                let created_db_path = engine.created_db_path();
                let db = IndexedDBEnvironment::new(engine, self.manager_sender.clone());
                let db_version = match db.version() {
                    Ok(version) => version,
                    Err(err) => {
                        let error = backend_error_from_sqlite_error(err);
                        if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                            id: *id,
                            name: db_name.clone(),
                            error,
                        }) {
                            debug!("Script exit during indexeddb database open {:?}", e);
                        }
                        *processed = true;
                        return;
                    },
                };

                *version = if created_db_path {
                    Some(requested_version.unwrap_or(1))
                } else {
                    Some(requested_version.unwrap_or(db_version))
                };

                e.insert(db);
                db_version
            },
            Entry::Occupied(db) => {
                let db_version = match db.get().version() {
                    Ok(version) => version,
                    Err(err) => {
                        let error = backend_error_from_sqlite_error(err);
                        if let Err(e) = sender.send(ConnectionMsg::DatabaseError {
                            id: *id,
                            name: db_name.clone(),
                            error,
                        }) {
                            debug!("Script exit during indexeddb database open {:?}", e);
                        }
                        *processed = true;
                        return;
                    },
                };
                // Step 5: If version is undefined, let version be 1 if db is null, or db’s version otherwise.
                *version = Some(requested_version.unwrap_or(db_version));
                db_version
            },
        };

        let Some(version) = *version else {
            return debug_assert!(
                false,
                "An upgrade version should have been determined by now."
            );
        };

        // Step 7: If db’s version is greater than version,
        // return a newly created "VersionError" DOMException
        // and abort these steps.
        if version < db_version {
            if sender
                .send(ConnectionMsg::VersionError {
                    name: db_name.clone(),
                    id: *id,
                })
                .is_err()
            {
                debug!("Script exit during indexeddb database open");
            }
            *processed = true;
            return;
        }

        // Step 8: Let connection be a new connection to db.
        // Step 9: Set connection’s version to version.
        let connection = Connection {
            close_pending: false,
            sender: sender.clone(),
        };
        let entry = self.connections.entry(key.clone()).or_default();
        entry.insert(*id, connection);

        // Step 10: If db’s version is less than version, then:
        if db_version < version {
            // Step 10.1: Let openConnections be the set of all connections,
            // except connection, associated with db.
            let open_connections = entry
                .iter_mut()
                .filter(|(other_id, conn)| !conn.close_pending && *other_id != id);
            for (id_to_close, conn) in open_connections {
                // Step 10.2: For each entry of openConnections
                // queue a database task to fire a version change event
                // named versionchange at entry with db’s version and version.
                if conn
                    .sender
                    .send(ConnectionMsg::VersionChange {
                        name: db_name.clone(),
                        id: *id_to_close,
                        version: Some(version),
                        old_version: db_version,
                    })
                    .is_err()
                {
                    error!("Failed to send ConnectionMsg::Connection to script.");
                };
                pending_close.insert(*id_to_close);
                pending_versionchange.insert(*id_to_close);
            }
            if !pending_close.is_empty() {
                // Step 10.3: Wait for all of the events to be fired.
                return;
            }

            // Step 10.6: Run upgrade a database using connection, version and request.
            self.upgrade_database(key, version);
            return;
        }

        // Step 11:
        let object_store_names = self
            .databases
            .get(&key)
            .and_then(|db| db.object_store_names().ok())
            .unwrap_or_default();
        *processed = true;
        if sender
            .send(ConnectionMsg::Connection {
                name: db_name.clone(),
                id: *id,
                version: db_version,
                upgraded: false,
                object_store_names,
            })
            .is_err()
        {
            error!("Failed to send ConnectionMsg::Connection to script.");
        };
    }

    /// <https://www.w3.org/TR/IndexedDB/#delete-a-database>
    /// The part adding the request to the connection queue.
    fn start_delete_database(
        &mut self,
        key: IndexedDBDescription,
        id: Uuid,
        proxy_map: StorageProxyMap,
        sender: GenericCallback<DeleteDatabaseMsg>,
    ) {
        let open_request = OpenRequest::Delete {
            sender,
            state: DeleteState::Queued,
            proxy_map,
            id,
        };

        let should_continue = {
            // Step 1: Let queue be the connection queue for storageKey and name.
            let queue = self.connection_queues.entry(key.clone()).or_default();

            // Step 2: Add request to queue.
            queue.push_back(open_request);
            queue.len() == 1
        };

        // Step 3: Wait until all previous requests in queue have been processed.
        if should_continue {
            self.advance_connection_queue(key);
        }
    }

    /// <https://www.w3.org/TR/IndexedDB/#delete-a-database>
    fn delete_database(&mut self, key: IndexedDBDescription) {
        let Some(queue) = self.connection_queues.get_mut(&key) else {
            return debug_assert!(false, "A connection queue should exist.");
        };
        let Some(open_request) = queue.front_mut() else {
            return debug_assert!(false, "An open request should be in the queue.");
        };
        let OpenRequest::Delete {
            sender,
            state,
            id,
            proxy_map,
        } = open_request
        else {
            return debug_assert!(false, "Expected a delete request.");
        };

        if matches!(state, DeleteState::Queued) {
            // Steps 4-6. No later open can join this set until the delete finishes.
            let Some(db) = self.databases.get(&key) else {
                *state = DeleteState::Done;
                let _ = sender.send(DeleteDatabaseMsg::Finished(Ok(0)));
                return;
            };
            let old_version = match db.version() {
                Ok(version) => version,
                Err(err) => {
                    *state = DeleteState::Done;
                    let _ = sender.send(DeleteDatabaseMsg::Finished(Err(
                        backend_error_from_sqlite_error(err),
                    )));
                    return;
                },
            };
            let mut pending_versionchange = HashSet::new();
            if let Some(connections) = self.connections.get_mut(&key) {
                connections.retain(|id, connection| {
                    if connection.close_pending {
                        return true;
                    }
                    if connection
                        .sender
                        .send(ConnectionMsg::VersionChange {
                            name: key.name.clone(),
                            id: *id,
                            version: None,
                            old_version,
                        })
                        .is_err()
                    {
                        return false;
                    }
                    pending_versionchange.insert(*id);
                    true
                });
            }
            *state = DeleteState::Waiting {
                old_version,
                pending_versionchange,
                blocked_sent: false,
            };
        }

        let DeleteState::Waiting {
            old_version,
            pending_versionchange,
            blocked_sent,
        } = state
        else {
            return;
        };

        // Steps 7-9. close() inside a handler arrives before its acknowledgement.
        if !pending_versionchange.is_empty() {
            return;
        }
        let old_version = *old_version;
        // CloseDatabase removes the connection before its last transaction finishes.
        // Leave the manager free to process commits and abandoned worker batches.
        if self
            .connections
            .get(&key)
            .is_some_and(|connections| !connections.is_empty())
            || self
                .databases
                .get(&key)
                .is_some_and(|db| !db.txn_info.is_empty())
        {
            if !*blocked_sent {
                *blocked_sent = true;
                let _ = sender.send(DeleteDatabaseMsg::Blocked { old_version });
            }
            return;
        }

        // Steps 10-12. Release SQLite file locks before asking client storage to
        // delete the directory. Keep this queue head until its reply arrives.
        *state = DeleteState::Deleting;
        self.connections.remove(&key);
        self.databases.remove(&key);
        let reply = proxy_map
            .handle
            .delete_database(proxy_map.bottle_id, key.name.clone());
        let manager = self.manager_sender.clone();
        let id = *id;
        self.thread_pool.spawn(move || {
            let result = match reply.recv() {
                Ok(Ok(())) => Ok(old_version),
                Ok(Err(err)) => Err(BackendError::DbErr(err)),
                Err(err) => Err(BackendError::DbErr(format!(
                    "Client storage error: {err:?}"
                ))),
            };
            let _ = manager.send(IndexedDBThreadMsg::DeleteDatabaseComplete {
                origin: key.origin,
                db_name: key.name,
                id,
                result,
            });
        });
    }

    /// <https://w3c.github.io/IndexedDB/#closing-connection>
    fn close_database(&mut self, origin: ImmutableOrigin, id: Uuid, name: String) {
        // Step 1: Set connection’s close pending flag to true.
        // TODO: seems like a script only flag.

        // Step 2: If the forced flag is true,
        // then for each transaction created using connection
        // run abort a transaction with transaction and newly created "AbortError" DOMException.
        // Step 3: Wait for all transactions created using connection to complete.
        // Once they are complete, connection is closed.
        // TODO: transaction lifecycle.

        // Step 4: If the forced flag is true, then fire an event named close at connection.
        // TODO: implement, probably only on the script side of things.

        // Note: below we are continuing
        // <https://w3c.github.io/IndexedDB/#open-a-database-connection>
        // in the case that an open request is waiting for connections to close.
        let key = IndexedDBDescription { origin, name };
        let (can_upgrade, version) = {
            self.remove_connection(&key, &id);

            let Some(queue) = self.connection_queues.get_mut(&key) else {
                return;
            };
            let Some(open_request) = queue.front_mut() else {
                return;
            };
            if matches!(open_request, OpenRequest::Delete { .. }) {
                self.advance_connection_queue(key);
                return;
            }
            if let OpenRequest::Open {
                sender: _,
                db_name: _,
                version,
                id: _,
                processed: _,
                pending_upgrade,
                pending_versionchange,
                pending_close,
                proxy_map: _,
            } = open_request
            {
                pending_close.remove(&id);
                (
                    // Note: need to exclude requests that have already started upgrading.
                    pending_close.is_empty() &&
                        pending_versionchange.is_empty() &&
                        !pending_upgrade.is_some(),
                    *version,
                )
            } else {
                (false, None)
            }
        };

        // <https://w3c.github.io/IndexedDB/#open-a-database-connection>
        // Step 10.3: Wait for all of the events to be fired.
        // Step 10.5: Wait until all connections in openConnections are closed.
        // Note: both conditions must be checked here,
        // because that is the condition enabling the upgrade to proceed.
        if can_upgrade {
            // Step 10.6: Run upgrade a database using connection, version and request.
            let Some(version) = version else {
                return debug_assert!(
                    false,
                    "An upgrade version should have been determined by now."
                );
            };
            self.upgrade_database(key.clone(), version);

            let was_pruned = self.maybe_remove_front_from_queue(&key);
            if was_pruned {
                self.advance_connection_queue(key);
            }
        }
    }

    fn handle_sync_operation(&mut self, operation: SyncOperation) {
        match operation {
            SyncOperation::GetDatabases(sender, origin) => {
                // The in-parallel steps of https://www.w3.org/TR/IndexedDB/#dom-idbfactory-databases

                // Step 4.1 Let databases be the set of databases in storageKey.
                // If this cannot be determined for any reason,
                // then queue a database task to reject p with an appropriate error
                // (e.g. an "UnknownError" DOMException) and terminate these steps.
                // TODO: separate database and connection concepts.
                // For now using `self.databases`, which track connections.

                // Step 4.2: Let result be a new list.
                let info_list: Vec<DatabaseInfo> = self
                    .databases
                    .iter()
                    .filter_map(|(description, info)| {
                        // Step 4.3: For each db of databases:
                        // Enumeration must not publish an uncommitted version.
                        let version = match self
                            .connection_queues
                            .get(description)
                            .and_then(|queue| queue.front())
                        {
                            Some(OpenRequest::Open {
                                pending_upgrade: Some(upgrade),
                                ..
                            }) if info.engine.active_upgrade() == Some(upgrade.transaction) => {
                                Ok(upgrade.old)
                            },
                            _ => info.version(),
                        };
                        if let Ok(version) = version {
                            // Step 4.3.4: If db’s version is 0, then continue.
                            if version == 0 {
                                None
                            } else {
                                // Step 4.3.5: Let info be a new IDBDatabaseInfo dictionary.
                                // Step 4.3.6: Set info’s name dictionary member to db’s name.
                                // Step 4.3.7: Set info’s version dictionary member to db’s version.
                                // Step 4.3.8: Append info to result.
                                if description.origin == origin {
                                    Some(DatabaseInfo {
                                        name: description.name.clone(),
                                        version,
                                    })
                                } else {
                                    None
                                }
                            }
                        } else {
                            None
                        }
                    })
                    .collect();

                // IndexedDB `databases()` / "get a list of databases" returns the visible list;
                // filtering out non-user-visible entries must not turn success into an internal error.
                // https://w3c.github.io/IndexedDB/#dom-idbfactory-databases
                let result = Ok(info_list);

                // Step 4.4: Queue a database task to resolve p with result.
                if sender.send(result).is_err() {
                    debug!("Couldn't send SyncOperation::GetDatabases reply.");
                }
            },
            SyncOperation::CloseDatabase(origin, id, db_name) => {
                self.close_database(origin, id, db_name);
            },
            SyncOperation::OpenDatabase(sender, origin, db_name, version, id, proxy_map) => {
                self.open_a_database_connection(sender, origin, db_name, version, id, proxy_map);
            },
            SyncOperation::AbortPendingUpgrades {
                pending_upgrades,
                origin,
                proxy_map,
            } => {
                self.abort_pending_upgrades(pending_upgrades, origin, proxy_map);
            },
            SyncOperation::DeleteDatabase(callback, origin, db_name, proxy_map, id) => {
                let idb_description = IndexedDBDescription {
                    origin,
                    name: db_name,
                };
                self.start_delete_database(idb_description, id, proxy_map, callback);
            },
            SyncOperation::GetObjectStore(sender, origin, db_name, store_name) => {
                let result = self
                    .get_database(origin, db_name)
                    .ok_or(BackendError::DbNotFound)
                    .and_then(|db| {
                        db.engine
                            .store_definition(&store_name)
                            .map_err(|err| BackendError::DbErr(err.to_string()))
                    });
                let _ = sender.send(result);
            },
            SyncOperation::CreateIndex(
                origin,
                db_name,
                txn,
                store_name,
                index_name,
                key_path,
                unique,
                multi_entry,
            ) => {
                if let Some(db) = self.get_database_mut(origin, db_name) {
                    let _ = db.change_schema(txn, |db| {
                        db.create_index(&store_name, index_name, key_path, unique, multi_entry)
                    });
                }
            },
            SyncOperation::PopulateIndex {
                sender,
                origin,
                db_name,
                txn,
                store_name,
                index_name,
                entries,
            } => {
                let result = self
                    .get_database_mut(origin, db_name)
                    .ok_or(BackendError::DbNotFound)
                    .and_then(|db| {
                        db.change_schema(txn, |db| {
                            db.engine
                                .populate_index(&store_name, &index_name, entries)
                                .map_err(|err| err.to_string())
                        })
                    });
                let _ = sender.send(result);
            },
            SyncOperation::DeleteIndex(origin, db_name, txn, store_name, index_name) => {
                if let Some(db) = self.get_database_mut(origin, db_name) {
                    let _ = db.change_schema(txn, |db| db.delete_index(&store_name, index_name));
                }
            },
            SyncOperation::RenameIndex {
                sender,
                origin,
                db_name,
                txn,
                store_name,
                old_name,
                new_name,
            } => {
                let result = self
                    .get_database_mut(origin, db_name)
                    .ok_or(BackendError::DbNotFound)
                    .and_then(|db| {
                        db.change_schema(txn, |db| {
                            db.engine
                                .rename_index(&store_name, &old_name, &new_name)
                                .map_err(|err| format!("{err:?}"))
                        })
                    });
                let _ = sender.send(result);
            },
            SyncOperation::Commit(callback, origin, db_name, txn) => {
                // https://w3c.github.io/IndexedDB/#commit-a-transaction
                if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone())
                    && db.transactions.contains_key(&txn)
                {
                    db.queue_pending_commit_callback(txn, callback);
                    self.handle_txn_maybe_commit(origin, db_name, txn);
                } else if callback
                    .send(TxnCompleteMsg {
                        origin,
                        db_name: db_name.clone(),
                        txn,
                        result: Err(BackendError::Abort),
                    })
                    .is_err()
                {
                    error!(
                        "Failed to report missing transaction for db '{}' txn {}.",
                        db_name, txn
                    );
                }
            },
            SyncOperation::Abort(abort_callback, origin, db_name, txn) => {
                // https://w3c.github.io/IndexedDB/#abort-a-transaction
                // “When a transaction is aborted the implementation must undo (roll back) any changes that were made to the database during that transaction.”
                let pending_commit_callbacks =
                    if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                        if db.running_readwrite == Some(txn) || db.running_readonly.contains(&txn) {
                            // A late abort cannot restore a dead global's callback.
                            db.pending_aborts
                                .entry(txn)
                                .or_insert(PendingAbort::Script(abort_callback));
                            return;
                        }
                        let callbacks = db.take_pending_commit_callbacks(txn);
                        db.abort_transaction(txn);
                        callbacks
                    } else {
                        Vec::new()
                    };
                if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                    db.schedule_transactions(origin.clone(), &db_name);
                }
                for callback in pending_commit_callbacks {
                    if callback
                        .send(storage_traits::indexeddb::TxnCompleteMsg {
                            origin: origin.clone(),
                            db_name: db_name.clone(),
                            txn,
                            result: Err(BackendError::Abort),
                        })
                        .is_err()
                    {
                        error!(
                            "Failed to send deferred abort completion for db '{}' txn {}.",
                            db_name, txn
                        );
                    }
                }
                if abort_callback
                    .send(storage_traits::indexeddb::TxnCompleteMsg {
                        origin,
                        db_name: db_name.clone(),
                        txn,
                        result: Err(BackendError::Abort),
                    })
                    .is_err()
                {
                    error!(
                        "Failed to send abort completion for db '{}' txn {}.",
                        db_name, txn
                    );
                }
            },
            SyncOperation::UpgradeTransactionFinished {
                origin,
                db_name,
                txn,
                committed,
            } => {
                self.handle_upgrade_transaction_finished(db_name, origin, txn, committed);
            },
            SyncOperation::RequestHandled {
                origin,
                db_name,
                txn,
                request_id,
            } => {
                // https://w3c.github.io/IndexedDB/#transaction-lifecycl
                // The implementation must attempt to commit an inactive transaction
                // when all requests placed against the transaction have completed
                // and their returned results handled, no new requests have been
                // placed against the transaction, and the transaction has not been aborted

                let should_notify =
                    if let Some(db) = self.get_database_mut(origin.clone(), db_name.clone()) {
                        db.mark_request_handled(txn, request_id);
                        db.can_notify_txn_maybe_commit(txn)
                    } else {
                        false
                    };
                if should_notify {
                    self.handle_sync_operation(SyncOperation::TxnMaybeCommit {
                        origin,
                        db_name,
                        txn,
                    });
                }
            },
            SyncOperation::TxnMaybeCommit {
                origin,
                db_name,
                txn,
            } => {
                self.handle_txn_maybe_commit(origin, db_name, txn);
            },
            SyncOperation::TransactionFinished {
                origin,
                db_name,
                txn,
            } => self.finish_transactions(origin, db_name, [txn]),
            SyncOperation::AbandonTransactions {
                origin,
                db_name,
                txns,
            } => self.finish_transactions(origin, db_name, txns),
            SyncOperation::CreateTransaction {
                txn,
                origin,
                db_name,
                mode,
                scope,
            } => {
                let key = IndexedDBDescription {
                    origin: origin.clone(),
                    name: db_name.clone(),
                };
                if let Some(db) = self.databases.get_mut(&key) {
                    db.register_transaction(txn, mode, scope);
                    db.schedule_transactions(origin, &db_name);
                }
            },
            SyncOperation::UpgradeVersion(sender, origin, db_name, txn, version) => {
                if let Some(db) = self.get_database_mut(origin, db_name) {
                    let result = db.change_schema(txn, |db| {
                        let current = db.version().map_err(|err| format!("{err:?}"))?;
                        if version > current {
                            db.set_version(version)?;
                        }
                        Ok(current.max(version))
                    });
                    let _ = sender.send(result);
                } else {
                    let _ = sender.send(Err(BackendError::DbNotFound));
                }
            },
            SyncOperation::CreateObjectStore(
                sender,
                origin,
                db_name,
                txn,
                store_name,
                key_paths,
                auto_increment,
            ) => {
                if let Some(db) = self.get_database_mut(origin, db_name) {
                    let result = db.change_schema(txn, |db| {
                        db.create_object_store(&store_name, key_paths, auto_increment)
                    });
                    let _ = sender.send(result);
                } else {
                    let _ = sender.send(Err(BackendError::DbNotFound));
                }
            },
            SyncOperation::RenameObjectStore {
                sender,
                origin,
                db_name,
                txn,
                old_name,
                new_name,
            } => {
                let result = self
                    .get_database_mut(origin, db_name)
                    .ok_or(BackendError::DbNotFound)
                    .and_then(|db| {
                        db.change_schema(txn, |db| {
                            db.engine
                                .rename_store(&old_name, &new_name)
                                .map_err(|err| format!("{err:?}"))
                        })
                    });
                let _ = sender.send(result);
            },
            SyncOperation::DeleteObjectStore(sender, origin, db_name, txn, store_name) => {
                if let Some(db) = self.get_database_mut(origin, db_name) {
                    let result = db.change_schema(txn, |db| db.delete_object_store(&store_name));
                    let _ = sender.send(result);
                } else {
                    let _ = sender.send(Err(BackendError::DbNotFound));
                }
            },
            SyncOperation::Version(sender, origin, db_name) => {
                if let Some(db) = self.get_database(origin, db_name) {
                    let _ = sender.send(db.version().map_err(backend_error_from_sqlite_error));
                } else {
                    let _ = sender.send(Err(BackendError::DbNotFound));
                }
            },
            SyncOperation::NotifyEndOfVersionChange {
                name,
                id,
                old_version,
                origin,
            } => {
                self.handle_version_change_done(name, id, old_version, origin);
            },
            SyncOperation::Exit(_) => {
                unreachable!("We must've already broken out of event loop.");
            },
        }
    }

    fn collect_memory_reports(&self) -> Vec<Report> {
        let mut reports = vec![];
        perform_memory_report(|ops| {
            reports.push(Report {
                path: path!["indexeddb"],
                kind: ReportKind::ExplicitJemallocHeapSize,
                size: self.connections.size_of(ops) +
                    self.databases.size_of(ops) +
                    self.connection_queues.size_of(ops),
            });
        });
        reports
    }
}

#[cfg(test)]
mod tests {
    use servo_base::generic_channel;
    use servo_base::threadpool::ThreadPool;
    use servo_url::ImmutableOrigin;
    use storage_traits::indexeddb::{IndexedDBTxnMode, KeyPath};
    use url::Host;

    use super::{IndexedDBDescription, IndexedDBEnvironment};
    use crate::indexeddb::engines::SqliteEngine;

    fn test_origin() -> ImmutableOrigin {
        ImmutableOrigin::Tuple(
            "test_origin".to_string(),
            Host::Domain("localhost".to_string()),
            80,
        )
    }

    fn scheduling_environment() -> (tempfile::TempDir, IndexedDBEnvironment<SqliteEngine>) {
        let dir = tempfile::tempdir().unwrap();
        let description = IndexedDBDescription {
            name: "scheduling".into(),
            origin: test_origin(),
        };
        let engine = SqliteEngine::new(
            dir.path().to_path_buf(),
            true,
            &description,
            ThreadPool::global(),
        )
        .unwrap();
        let (sender, _receiver) = generic_channel::channel().unwrap();
        (dir, IndexedDBEnvironment::new(engine, sender))
    }

    #[test]
    fn empty_writers_wait_for_script_finish_in_creation_order() {
        let (_dir, mut env) = scheduling_environment();
        for txn in [90, 4, 71, 4] {
            env.register_transaction(txn, IndexedDBTxnMode::Readwrite, vec!["s".into()]);
        }
        assert_eq!(env.maybe_commit_candidates(), [90]);
        assert!(!env.can_start_by_spec(4));
        // Backend commit removes the transaction before script reports completion.
        env.transactions.remove(&90);
        assert!(env.maybe_commit_candidates().is_empty());
        env.finish_transaction(90);
        assert_eq!(env.maybe_commit_candidates(), [4]);
        env.abort_transaction(4);
        assert!(env.maybe_commit_candidates().is_empty());
        env.finish_transaction(4);
        assert_eq!(env.maybe_commit_candidates(), [71]);
        env.finish_transaction(71);
        assert!(env.maybe_commit_candidates().is_empty());
    }

    #[test]
    fn mixed_scopes_and_abandoned_writers_preserve_eligible_transactions() {
        use IndexedDBTxnMode::{Readonly, Readwrite};

        let (_dir, mut env) = scheduling_environment();
        for txn in [9, 2, 7] {
            env.register_transaction(txn, Readwrite, vec!["s".into()]);
        }
        env.finish_transaction(2);
        assert_eq!(env.maybe_commit_candidates(), [9]);
        env.finish_transaction(9);
        assert_eq!(env.maybe_commit_candidates(), [7]);
        env.finish_transaction(7);

        env.register_transaction(6, Readwrite, vec!["s".into()]);
        env.register_transaction(5, Readwrite, vec!["s".into()]);
        env.register_transaction(3, Readwrite, vec!["t".into()]);
        assert_eq!(env.maybe_commit_candidates(), [6, 3]);
        env.register_transaction(8, Readonly, vec!["s".into()]);
        env.register_transaction(1, Readonly, vec!["s".into()]);
        env.register_transaction(10, Readwrite, vec!["s".into()]);
        env.finish_transaction(6);
        env.finish_transaction(5);
        assert_eq!(env.maybe_commit_candidates(), [3, 8, 1]);
    }

    #[test]
    fn upgrade_orders_requests_with_schema_changes_and_rolls_back_on_abort() {
        use std::sync::mpsc;
        use std::time::Duration;

        use profile_traits::generic_callback::GenericCallback;
        use profile_traits::time::ProfilerChan;
        use storage_traits::indexeddb::{
            AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, IndexedDBKeyType,
            PutItemResult,
        };

        use crate::indexeddb::engines::KvsEngine;

        let base_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let description = IndexedDBDescription {
            name: "test_db".to_string(),
            origin: test_origin(),
        };
        let open = |created| {
            let engine = SqliteEngine::new(
                base_dir.path().to_path_buf(),
                created,
                &description,
                ThreadPool::global(),
            )
            .unwrap();
            let (sender, _receiver) = generic_channel::channel().unwrap();
            IndexedDBEnvironment::new(engine, sender)
        };
        let add = |env: &mut IndexedDBEnvironment<SqliteEngine>, txn, id, value| {
            let (tx, rx) = mpsc::channel();
            let callback = GenericCallback::new(ProfilerChan(None), move |result| {
                tx.send(result.unwrap()).unwrap();
            })
            .unwrap();
            env.queue_operation(
                "books",
                txn,
                id,
                AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                    callback,
                    key: None,
                    value: vec![value],
                    indexes: vec![],
                    should_overwrite: false,
                }),
            );
            rx
        };
        let read = |env: &mut IndexedDBEnvironment<SqliteEngine>, txn, id, key| {
            let (tx, rx) = mpsc::channel();
            let callback = GenericCallback::new(ProfilerChan(None), move |result| {
                tx.send(result.unwrap()).unwrap();
            })
            .unwrap();
            env.queue_operation(
                "books",
                txn,
                id,
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                    callback,
                    key_range: IndexedDBKeyType::Number(key).into(),
                }),
            );
            rx
        };
        let timeout = Duration::from_secs(5);
        let mut env = open(true);
        env.begin_upgrade(1, 1, vec![]).unwrap();
        env.create_object_store("books", None, true).unwrap();
        env.create_index(
            "books",
            "by_author".to_string(),
            KeyPath::String("author".to_string()),
            false,
            false,
        )
        .unwrap();
        let first = add(&mut env, 1, 0, 7);
        assert_eq!(
            first.recv_timeout(timeout).unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(1.0))
        );
        assert!(!env.can_commit_now(1));
        env.mark_request_handled(1, 0);
        assert!(env.can_commit_now(1));
        env.engine.commit_transaction(1).unwrap();
        drop(env);

        let mut env = open(false);
        env.begin_upgrade(2, 2, vec!["books".into()]).unwrap();
        // No callback or batch completion is consumed between the requests and DDL.
        let second = add(&mut env, 2, 0, 8);
        let before_delete = read(&mut env, 2, 1, 2.0);
        assert!(
            env.change_schema(1, |db| db.delete_object_store("books"))
                .is_err()
        );
        env.change_schema(2, |db| db.delete_object_store("books"))
            .unwrap();
        env.change_schema(2, |db| db.create_object_store("books", None, true))
            .unwrap();
        let replacement = add(&mut env, 2, 2, 9);
        assert_eq!(
            second.recv_timeout(timeout).unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(2.0))
        );
        assert_eq!(
            before_delete.recv_timeout(timeout).unwrap().unwrap(),
            Some(vec![8])
        );
        assert_eq!(
            replacement.recv_timeout(timeout).unwrap().unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(1.0))
        );
        env.abort_transaction(2);
        assert_eq!(env.version().unwrap(), 1);
        assert!(
            env.change_schema(2, |db| db.delete_object_store("books"))
                .is_err()
        );
        drop(env);

        let mut env = open(false);
        assert_eq!(env.version().unwrap(), 1);
        assert_eq!(env.engine.store_definition("books").unwrap().indexes[0].name, "by_author");
        env.begin_upgrade(3, 2, vec!["books".into()]).unwrap();
        assert_eq!(
            read(&mut env, 3, 0, 1.0)
                .recv_timeout(timeout)
                .unwrap()
                .unwrap(),
            Some(vec![7])
        );
        assert_eq!(
            add(&mut env, 3, 1, 10)
                .recv_timeout(timeout)
                .unwrap()
                .unwrap(),
            PutItemResult::Key(IndexedDBKeyType::Number(2.0))
        );
        env.finish_transaction(3);
        env.begin_upgrade(4, 2, vec!["books".into()]).unwrap();
        env.create_object_store("empty", None, false).unwrap();
        env.engine.commit_transaction(4).unwrap();
        drop(env);
        let env = open(false);
        assert_eq!(env.version().unwrap(), 2);
        assert!(
            env.object_store_names()
                .unwrap()
                .contains(&"empty".to_owned())
        );
        assert_eq!(env.key_generator_current_number("books"), Some(2));
    }

    #[test]
    fn test_abort_transaction_restores_readwrite_key_generator_current_number() {
        use crate::indexeddb::engines::{KvsEngine, KvsOperation, KvsTransaction};
        use profile_traits::generic_callback::GenericCallback;
        use profile_traits::time::ProfilerChan;
        use storage_traits::indexeddb::{
            AsyncOperation, AsyncReadWriteOperation, IndexedDBKeyType, PutItemResult,
        };

        let base_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let thread_pool = ThreadPool::global();
        let description = IndexedDBDescription {
            name: "test_db".to_string(),
            origin: test_origin(),
        };
        let engine = SqliteEngine::new(
            base_dir.path().to_path_buf(),
            true,
            &description,
            thread_pool,
        )
        .unwrap();
        let (sender, _receiver) = generic_channel::channel().unwrap();
        let mut env = IndexedDBEnvironment::new(engine, sender);

        env.create_object_store("books", None, true).unwrap();
        assert_eq!(env.key_generator_current_number("books"), Some(1));

        let add = |engine: &mut SqliteEngine, txn, expected| {
            let (tx, rx) = std::sync::mpsc::channel();
            let callback = GenericCallback::new(ProfilerChan(None), move |result| {
                tx.send(result.unwrap()).unwrap();
            })
            .unwrap();
            let (done, completed) = std::sync::mpsc::channel();
            engine.process_transaction(
                txn,
                KvsTransaction {
                    mode: IndexedDBTxnMode::Readwrite,
                    requests: [KvsOperation {
                        store_name: "books".into(),
                        operation: AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                            callback,
                            key: None,
                            value: vec![7],
                            indexes: vec![],
                            should_overwrite: false,
                        }),
                    }]
                    .into(),
                },
                Box::new(move || done.send(()).unwrap()),
            );
            completed.recv().unwrap();
            assert_eq!(
                rx.recv().unwrap().unwrap(),
                PutItemResult::Key(IndexedDBKeyType::Number(expected))
            );
        };
        env.register_transaction(1, IndexedDBTxnMode::Readwrite, vec!["books".to_string()]);
        add(&mut env.engine, 1, 1.0);
        add(&mut env.engine, 1, 2.0);
        env.abort_transaction(1);

        assert_eq!(env.key_generator_current_number("books"), Some(1));
        // A leaked row would make the next non-overwriting add fail.
        add(&mut env.engine, 2, 1.0);
        env.engine.commit_transaction(2).unwrap();
        assert_eq!(env.key_generator_current_number("books"), Some(2));
    }
}
