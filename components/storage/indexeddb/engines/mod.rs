/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;

use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
use storage_traits::indexeddb::{
    AsyncOperation, CreateObjectResult, IndexedDBObjectStore, IndexedDBTxnMode, KeyPath,
};

pub use self::sqlite::SqliteEngine;

mod sqlite;

#[derive(MallocSizeOf)]
pub struct KvsOperation {
    pub store_name: String,
    pub operation: AsyncOperation,
}

#[derive(MallocSizeOf)]
pub struct KvsTransaction {
    // Mode could be used by a more optimal implementation of transactions
    // that has different allocated threadpools for reading and writing
    pub mode: IndexedDBTxnMode,
    pub requests: VecDeque<KvsOperation>,
}

pub trait KvsEngine: MallocSizeOf {
    type Error: std::error::Error;

    fn create_store(
        &self,
        store_name: &str,
        key_path: Option<KeyPath>,
        auto_increment: bool,
    ) -> Result<CreateObjectResult, Self::Error>;

    fn delete_store(&self, store_name: &str) -> Result<(), Self::Error>;

    fn rename_store(&self, old_name: &str, new_name: &str) -> Result<(), Self::Error>;

    #[expect(dead_code)]
    fn close_store(&self, store_name: &str) -> Result<(), Self::Error>;

    fn process_transaction(
        &mut self,
        txn: u64,
        transaction: KvsTransaction,
        on_complete: Box<dyn FnOnce() + Send + 'static>,
    );

    fn begin_upgrade(&mut self, txn: u64, version: u64) -> Result<(), Self::Error>;
    fn active_upgrade(&self) -> Option<u64>;
    fn commit_transaction(&mut self, txn: u64) -> Result<(), Self::Error>;
    fn abort_transaction(&mut self, txn: u64);

    #[cfg(test)]
    fn key_generator_current_number(&self, store_name: &str) -> Option<i64>;
    fn store_definition(&self, store_name: &str) -> Result<IndexedDBObjectStore, Self::Error>;
    fn object_store_names(&self) -> Result<Vec<String>, Self::Error>;

    fn create_index(
        &self,
        store_name: &str,
        index_name: String,
        key_path: KeyPath,
        unique: bool,
        multi_entry: bool,
    ) -> Result<CreateObjectResult, Self::Error>;
    fn delete_index(&self, store_name: &str, index_name: String) -> Result<(), Self::Error>;
    fn rename_index(
        &self,
        store_name: &str,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), Self::Error>;

    fn version(&self) -> Result<u64, Self::Error>;
    fn set_version(&self, version: u64) -> Result<(), Self::Error>;
}
