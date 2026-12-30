/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::gc::MutableHandleValue;
use js::jsapi::Heap;
use js::jsval::{JSVal, NullValue};
use js::rust::HandleValue;
use js::structured_clone::{ReadTarget, StoredSnapshot};
use profile_traits::generic_channel::channel;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::IDBObjectStoreBinding::{
    IDBGetAllOptions, IDBIndexParameters,
};
use script_bindings::codegen::GenericUnionTypes::StringOrStringSequence;
use script_bindings::error::ErrorResult;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use servo_base::generic_channel::{GenericSend, GenericSender};
use storage_traits::indexeddb::{
    self, AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, IndexedDBKeyType,
    IndexedDBThreadMsg, SyncOperation,
};

use crate::dom::bindings::codegen::Bindings::IDBCursorBinding::IDBCursorDirection;
use crate::dom::bindings::codegen::Bindings::IDBDatabaseBinding::IDBObjectStoreParameters;
use crate::dom::bindings::codegen::Bindings::IDBIndexBinding::IDBIndexMethods;
use crate::dom::bindings::codegen::Bindings::IDBObjectStoreBinding::IDBObjectStoreMethods;
use crate::dom::bindings::codegen::Bindings::IDBTransactionBinding::{
    IDBTransactionMethods, IDBTransactionMode,
};
// We need to alias this name, otherwise test-tidy complains at &String reference.
use crate::dom::bindings::codegen::UnionTypes::StringOrStringSequence as StrOrStringSequence;
use crate::dom::bindings::conversions::{ConversionResult, root_from_handlevalue};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::domstringlist::DOMStringList;
use crate::dom::globalscope::GlobalScope;
use crate::dom::idbkeyrange::IDBKeyRange;
use crate::dom::indexeddb::idbcursor::{IDBCursor, ObjectStoreOrIndex};
use crate::dom::indexeddb::idbcursorwithvalue::IDBCursorWithValue;
use crate::dom::indexeddb::idbindex::IDBIndex;
use crate::dom::indexeddb::idbrequest::IDBRequest;
use crate::dom::indexeddb::idbtransaction::IDBTransaction;
use crate::indexeddb::{
    ExtractionResult, can_inject_key_into_value, convert_value_to_key, convert_value_to_key_range,
    extract_key, is_valid_key_path,
};

#[derive(Clone, JSTraceable, MallocSizeOf)]
pub enum KeyPath {
    String(DOMString),
    StringSequence(Vec<DOMString>),
}

impl KeyPath {
    pub(super) fn reflect(
        &self,
        cx: &mut JSContext,
        cached: &Heap<JSVal>,
        mut out: MutableHandleValue,
    ) {
        // Mutating the exposed array must not change the path used to extract keys.
        match self {
            Self::String(path) => path.safe_to_jsval(cx, out),
            Self::StringSequence(_) if cached.get().is_object() => out.set(cached.get()),
            Self::StringSequence(paths) => {
                paths.safe_to_jsval(cx, out.reborrow());
                cached.set(out.get());
            },
        }
    }
}

impl From<StringOrStringSequence> for KeyPath {
    fn from(value: StringOrStringSequence) -> Self {
        match value {
            StringOrStringSequence::String(s) => KeyPath::String(s),
            StringOrStringSequence::StringSequence(ss) => KeyPath::StringSequence(ss),
        }
    }
}

impl From<indexeddb::KeyPath> for KeyPath {
    fn from(value: indexeddb::KeyPath) -> Self {
        match value {
            indexeddb::KeyPath::String(string) => KeyPath::String(string.into()),
            indexeddb::KeyPath::Sequence(ss) => {
                KeyPath::StringSequence(ss.into_iter().map(Into::into).collect())
            },
        }
    }
}

impl From<KeyPath> for indexeddb::KeyPath {
    fn from(item: KeyPath) -> Self {
        match item {
            KeyPath::String(s) => Self::String(String::from(s)),
            KeyPath::StringSequence(ss) => {
                Self::Sequence(ss.into_iter().map(String::from).collect())
            },
        }
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct IDBObjectStoreRollbackState {
    newly_created_during_transaction: bool,
    rollback_name: Option<DOMString>,
    rollback_indexes: Option<HashMap<DOMString, Dom<IDBIndex>>>,
}

#[dom_struct]
pub struct IDBObjectStore {
    reflector_: Reflector,
    name: DomRefCell<DOMString>,
    key_path: Option<KeyPath>,
    #[ignore_malloc_size_of = "V8"]
    key_path_array: Heap<JSVal>,
    index_set: DomRefCell<HashMap<DOMString, Dom<IDBIndex>>>,
    #[conditional_malloc_size_of]
    index_names: DomRefCell<Option<Rc<Vec<DOMString>>>>,
    deleted: Cell<bool>,
    abort_state_on_abort: DomRefCell<Option<IDBObjectStoreRollbackState>>,
    transaction: Dom<IDBTransaction>,
    has_key_generator: bool,

    // We store the db name in the object store to address backend operations
    // that are keyed by (origin, database name, object store name).
    db_name: DOMString,
}

pub(crate) struct IDBObjectStoreAbortState {
    pub(crate) newly_created_during_transaction: bool,
    pub(crate) index_count: usize,
}

impl IDBObjectStore {
    pub fn new_inherited(
        db_name: DOMString,
        name: DOMString,
        options: &IDBObjectStoreParameters,
        abort_state: IDBObjectStoreAbortState,
        transaction: &IDBTransaction,
    ) -> IDBObjectStore {
        let key_path = options.keyPath.as_ref().map(|path| match path {
            StrOrStringSequence::String(inner) => KeyPath::String(inner.clone()),
            StrOrStringSequence::StringSequence(inner) => KeyPath::StringSequence(inner.clone()),
        });
        let has_key_generator = options.autoIncrement;
        let IDBObjectStoreAbortState {
            newly_created_during_transaction,
            index_count,
        } = abort_state;

        IDBObjectStore {
            reflector_: Reflector::new(),
            name: DomRefCell::new(name),
            key_path,
            key_path_array: Heap::default(),
            index_set: DomRefCell::new(HashMap::with_capacity(index_count)),
            index_names: DomRefCell::new(None),
            deleted: Cell::new(false),
            abort_state_on_abort: DomRefCell::new(Some(IDBObjectStoreRollbackState {
                newly_created_during_transaction,
                rollback_name: None,
                rollback_indexes: None,
            })),
            transaction: Dom::from_ref(transaction),
            has_key_generator,
            db_name,
        }
    }

    pub fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        db_name: DOMString,
        name: DOMString,
        options: &IDBObjectStoreParameters,
        abort_state: IDBObjectStoreAbortState,
        transaction: &IDBTransaction,
    ) -> DomRoot<IDBObjectStore> {
        reflect_dom_object_with_cx(
            Box::new(IDBObjectStore::new_inherited(
                db_name,
                name,
                options,
                abort_state,
                transaction,
            )),
            global,
            cx,
        )
    }

    pub fn get_name(&self) -> DOMString {
        self.name.borrow().clone()
    }

    /// <https://w3c.github.io/IndexedDB/#abort-an-upgrade-transaction>
    pub(crate) fn restore_metadata_after_abort(&self) {
        let Some(abort_state) = self.abort_state_on_abort.borrow_mut().take() else {
            return;
        };
        self.deleted.set(abort_state.newly_created_during_transaction);

        // Step 5.1. If handle’s object store was not newly created during transaction,
        // set handle’s name to its object store’s name.
        if !abort_state.newly_created_during_transaction &&
            let Some(name) = abort_state.rollback_name
        {
            *self.name.borrow_mut() = name;
        }

        // Step 5.2. Set handle’s index set to the set of indexes that reference
        // its object store.
        if let Some(indexes) = abort_state.rollback_indexes {
            for (name, index) in &indexes {
                index.set_handle_name(name.clone());
            }
            *self.index_set.borrow_mut() = indexes;
            self.index_names.borrow_mut().take();
        }
    }

    // Keep the original handles, even if an index is deleted and its name reused.
    fn snapshot_indexes_before_change(&self) {
        self.index_names.borrow_mut().take();
        if let Some(state) = self.abort_state_on_abort.borrow_mut().as_mut() {
            state
                .rollback_indexes
                .get_or_insert_with(|| self.index_set.borrow().clone());
        }
    }

    pub(crate) fn transaction(&self) -> DomRoot<IDBTransaction> {
        self.transaction.as_rooted()
    }

    fn get_idb_thread(&self) -> GenericSender<IndexedDBThreadMsg> {
        self.global().storage_threads().sender()
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#clone>
    fn serialize_value(
        &self,
        cx: &mut JSContext,
        value: HandleValue,
    ) -> Fallible<servo_constellation_traits::StructuredSerializedData> {
        // Step 1. Assert: transaction's state is active.
        debug_assert!(self.transaction.is_active());

        // Step 2. Set transaction's state to inactive.
        //
        // NOTE: The transaction is made inactive so that getters or other side
        // effects triggered by the cloning operation are unable to make
        // additional requests against the transaction.
        self.transaction.set_active_flag(false);

        let result = structuredclone::write(cx, value, None);
        self.transaction.set_active_flag(true);
        result
    }

    fn has_key_generator(&self) -> bool {
        self.has_key_generator
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#object-store-in-line-keys>
    fn uses_inline_keys(&self) -> bool {
        self.key_path.is_some()
    }

    pub(super) fn mark_deleted(&self) {
        self.deleted.set(true);
        self.snapshot_indexes_before_change();
        self.index_set.borrow_mut().clear();
    }

    pub(super) fn verify_not_deleted(&self) -> ErrorResult {
        if self.deleted.get() {
            return Err(Error::InvalidState(None));
        }
        Ok(())
    }

    /// Checks if the transaction is active, throwing a "TransactionInactiveError" DOMException if not.
    pub(super) fn check_transaction_active(&self) -> Fallible<()> {
        // Let transaction be this object store handle's transaction.
        let transaction = &self.transaction;

        // If transaction is not active, throw a "TransactionInactiveError" DOMException.
        // https://w3c.github.io/IndexedDB/#transaction-inactive
        // A transaction is in this state after control returns to the event loop after its creation, and when events are not being dispatched.
        // No requests can be made against the transaction when it is in this state.
        if !transaction.is_active() || !transaction.is_usable() {
            return Err(Error::TransactionInactive(None));
        }

        Ok(())
    }

    /// Checks if the transaction is active, throwing a "TransactionInactiveError" DOMException if not.
    /// it then checks if the transaction is a read-only transaction, throwing a "ReadOnlyError" DOMException if so.
    pub(super) fn check_readwrite_transaction_active(&self) -> Fallible<()> {
        // Let transaction be this object store handle's transaction.
        let transaction = &self.transaction;

        // If transaction is not active, throw a "TransactionInactiveError" DOMException.
        self.check_transaction_active()?;

        if let IDBTransactionMode::Readonly = transaction.get_mode() {
            return Err(Error::ReadOnly(None));
        }
        Ok(())
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#add-or-put>
    fn put(
        &self,
        cx: &mut JSContext,
        value: HandleValue,
        key: HandleValue,
        no_overwrite: bool,
    ) -> Fallible<DomRoot<IDBRequest>> {
        // Step 1. Let transaction be handle’s transaction.
        // Step 2. Let store be handle’s object store.
        // Step 3. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 4. If transaction’s state is not active, then throw a "TransactionInactiveError" DOMException.
        // Step 5. If transaction is a read-only transaction, throw a "ReadOnlyError" DOMException.
        self.check_readwrite_transaction_active()?;

        // Step 6. If store uses in-line keys and key was given, throw a "DataError"
        // DOMException.
        if !key.is_undefined() && self.uses_inline_keys() {
            return Err(Error::Data(None));
        }

        // Step 7. If store uses out-of-line keys and has no key generator and key
        // was not given, throw a "DataError" DOMException.
        if !self.uses_inline_keys() && !self.has_key_generator() && key.is_undefined() {
            return Err(Error::Data(None));
        }

        // Step 8. If key was given, then:
        let key = if key.is_undefined() {
            None
        } else {
            Some(convert_value_to_key(cx, key, None)?.into_result()?)
        };
        self.store_value(cx, value, key, no_overwrite)
    }

    pub(super) fn store_value(
        &self,
        cx: &mut JSContext,
        value: HandleValue,
        mut serialized_key: Option<IndexedDBKeyType>,
        no_overwrite: bool,
    ) -> Fallible<DomRoot<IDBRequest>> {
        let serialized = self.serialize_value(cx, value)?;
        let serialized_value =
            postcard::to_stdvec(&serialized).map_err(|_| Error::InvalidState(None))?;

        // Read the clone once for all key paths, never invoking the original getters again.
        let indexes = if self.key_path.is_some() || !self.index_set.borrow().is_empty() {
            let mut snapshot = StoredSnapshot::default();
            self.transaction.set_active_flag(false);
            let result = structuredclone::read_into(
                cx,
                &self.global(),
                serialized,
                ReadTarget::Snapshot(&mut snapshot),
                None,
            );
            self.transaction.set_active_flag(true);
            result?;
            snapshot.inspect(|value| self.extract_keys(cx, value, &mut serialized_key))?
        } else {
            Vec::new()
        };

        IDBRequest::execute_async(
            cx,
            self,
            |callback| {
                AsyncOperation::ReadWrite(AsyncReadWriteOperation::PutItem {
                    callback,
                    key: serialized_key,
                    value: serialized_value,
                    indexes,
                    should_overwrite: !no_overwrite,
                })
            },
            None,
            None,
        )
    }

    fn extract_keys(
        &self,
        cx: &mut JSContext,
        value: HandleValue,
        serialized_key: &mut Option<IndexedDBKeyType>,
    ) -> Fallible<Vec<indexeddb::IndexUpdate>> {
        // Step 11. If store uses in-line keys, then:
        let mut generated_path = None;
        if let Some(key_path) = self.key_path.as_ref() {
            // Step 11.1. Let kpk be the result of extracting a key from a value using a key
            // path with clone and store’s key path. Rethrow any exceptions.
            match extract_key(cx, value, key_path, false)? {
                // Step 11.2. If kpk is invalid, throw a "DataError" DOMException.
                ExtractionResult::Invalid => return Err(Error::Data(None)),
                // Step 11.3. If kpk is not failure, let key be kpk.
                ExtractionResult::Key(kpk) => {
                    // Only cursor.update supplies a key to an inline store.
                    if serialized_key.as_ref().is_some_and(|key| key != &kpk) {
                        return Err(Error::Data(None));
                    }
                    *serialized_key = Some(kpk);
                },
                // Step 11.4. Otherwise (kpk is failure):
                ExtractionResult::Failure => {
                    // Step 11.4.1. If store does not have a key generator, throw a
                    // "DataError" DOMException.
                    if serialized_key.is_some() || !self.has_key_generator() {
                        return Err(Error::Data(None));
                    }
                    let KeyPath::String(key_path) = key_path else {
                        return Err(Error::Data(None));
                    };
                    // Step 11.4.2. If check that a key could be injected into a value with
                    // clone and store’s key path return false, throw a "DataError"
                    // DOMException.
                    if !can_inject_key_into_value(cx, value, key_path)? {
                        return Err(Error::Data(None));
                    }

                    // Only the scheduled writer sees the preceding transaction's final counter.
                    generated_path = Some(key_path);
                },
            }
        }
        let mut indexes = Vec::with_capacity(self.index_set.borrow().len());
        for (name, index) in self.index_set.borrow().iter() {
            // Empty updates remove stale entries when a replacement no longer has a valid key.
            indexes.push(indexeddb::IndexUpdate {
                name: name.to_string(),
                keys: index.index_keys(cx, value, generated_path)?,
            });
        }
        Ok(indexes)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-opencursor>
    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-openkeycursor>
    pub(super) fn open_cursor(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        direction: IDBCursorDirection,
        key_only: bool,
        index: Option<&IDBIndex>,
    ) -> Fallible<DomRoot<IDBRequest>> {
        if let Some(index) = index {
            self.verify_index(index, &index.Name())?;
        } else {
            self.verify_not_deleted()?;
            self.check_transaction_active()?;
        }

        // Step 5. Let range be the result of running the steps to convert a value to a key range
        // with query. Rethrow any exceptions.
        //
        // The query parameter may be a key or an IDBKeyRange to use as the cursor's range. If null
        // or not given, an unbounded key range is used.
        let range = convert_value_to_key_range(cx, query, Some(false))?;

        // Step 6. Let cursor be a new cursor with transaction set to transaction, an undefined
        // position, direction set to direction, got value flag unset, and undefined key and value.
        let source = || match index {
            Some(index) => ObjectStoreOrIndex::Index(Dom::from_ref(index)),
            None => ObjectStoreOrIndex::ObjectStore(Dom::from_ref(self)),
        };
        //
        // NOTE: A cursor that has the key only flag unset implements the IDBCursorWithValue
        // interface as well.
        let cursor = if key_only {
            IDBCursor::new(
                cx,
                &self.global(),
                &self.transaction,
                direction,
                false,
                source(),
                range.clone(),
                key_only,
            )
        } else {
            DomRoot::upcast(IDBCursorWithValue::new(
                cx,
                &self.global(),
                &self.transaction,
                direction,
                false,
                source(),
                range.clone(),
                key_only,
            ))
        };

        let request = cursor.iterate(cx, range, 0, None)?;
        if let Some(index) = index {
            request.set_index_source(index);
        }
        cursor.set_request(&request);
        Ok(request)
    }

    pub(super) fn bulk_query(
        cx: &mut JSContext,
        query: HandleValue,
        count: Option<u32>,
    ) -> Fallible<(indexeddb::IndexedDBKeyRange, Option<u32>, bool, bool)> {
        if query.is_object() {
            let obj = query.to_object();
            // Invalid Dates, detached buffers and sparse arrays are still keys,
            // so conversion must reject them rather than read dictionary members.
            if js::v8_glue::date_value(obj).is_none()
                && js::v8_glue::native_array_length(obj).is_none()
                && !js::v8_glue::is_array_buffer(obj)
                && !js::v8_glue::is_array_buffer_view(obj)
                && root_from_handlevalue::<IDBKeyRange>(query, cx.into()).is_err()
            {
                let options = match IDBGetAllOptions::new(cx, query) {
                    Ok(ConversionResult::Success(options)) => options,
                    Ok(ConversionResult::Failure(error)) => {
                        return Err(Error::Type(error.into_owned()));
                    },
                    Err(()) => return Err(Error::JSFailed),
                };
                return Self::bulk_options(cx, &options);
            }
        }
        let range = convert_value_to_key_range(cx, query, None)?;
        Ok((range, count, false, false))
    }

    pub(super) fn bulk_options(
        cx: &mut JSContext,
        options: &IDBGetAllOptions,
    ) -> Fallible<(indexeddb::IndexedDBKeyRange, Option<u32>, bool, bool)> {
        let range = convert_value_to_key_range(cx, options.query.handle(), None)?;
        let reverse = matches!(
            options.direction,
            IDBCursorDirection::Prev | IDBCursorDirection::Prevunique
        );
        let unique = matches!(
            options.direction,
            IDBCursorDirection::Nextunique | IDBCursorDirection::Prevunique
        );
        Ok((range, options.count, reverse, unique))
    }

    pub(super) fn verify_index(&self, index: &IDBIndex, name: &DOMString) -> ErrorResult {
        self.verify_not_deleted()?;
        if !self
            .index_set
            .borrow()
            .get(name)
            .is_some_and(|current| std::ptr::eq(&**current, index))
        {
            return Err(Error::InvalidState(None));
        }
        self.check_transaction_active()
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbindex-name>
    pub(super) fn rename_index(
        &self,
        index: &IDBIndex,
        old_name: DOMString,
        new_name: DOMString,
    ) -> ErrorResult {
        if self.transaction.Mode() != IDBTransactionMode::Versionchange {
            return Err(Error::InvalidState(None));
        }
        self.verify_index(index, &old_name)?;
        if old_name == new_name {
            return Ok(());
        }
        if self.index_set.borrow().contains_key(&new_name) {
            return Err(Error::Constraint(None));
        }

        let (sender, receiver) = channel(self.global().time_profiler_chan().clone())
            .ok_or(Error::Operation(None))?;
        let operation = SyncOperation::RenameIndex {
            sender,
            origin: self.global().origin().immutable().clone(),
            db_name: self.db_name.to_string(),
            txn: self.transaction.get_serial_number(),
            store_name: self.name.borrow().to_string(),
            old_name: old_name.to_string(),
            new_name: new_name.to_string(),
        };
        self.get_idb_thread()
            .send(IndexedDBThreadMsg::Sync(operation))
            .map_err(|_| Error::Operation(None))?;
        receiver
            .recv()
            .map_err(|_| Error::Operation(None))?
            .map_err(crate::indexeddb::map_backend_error_to_dom_error)?;

        self.snapshot_indexes_before_change();
        let mut indexes = self.index_set.borrow_mut();
        indexes.remove(&old_name);
        indexes.insert(new_name.clone(), Dom::from_ref(index));
        index.set_handle_name(new_name);
        Ok(())
    }

    fn populate_index(
        &self,
        cx: &mut JSContext,
        index: &IDBIndex,
        name: &DOMString,
    ) -> ErrorResult {
        let global = self.global();
        let mut entries = Vec::new();
        loop {
            let (sender, receiver) =
                channel(global.time_profiler_chan().clone()).ok_or(Error::Operation(None))?;
            let operation = SyncOperation::PopulateIndex {
                sender,
                origin: global.origin().immutable().clone(),
                db_name: self.db_name.to_string(),
                txn: self.transaction.get_serial_number(),
                store_name: self.name.borrow().to_string(),
                index_name: name.to_string(),
                entries,
            };
            self.get_idb_thread()
                .send(IndexedDBThreadMsg::Sync(operation))
                .map_err(|_| Error::Operation(None))?;
            let batch = receiver
                .recv()
                .map_err(|_| Error::Operation(None))?
                .map_err(crate::indexeddb::map_backend_error_to_dom_error)?
                .ok_or(Error::Constraint(None))?;
            if batch.is_empty() {
                return Ok(());
            }
            entries = Vec::with_capacity(batch.len());
            for (key, bytes) in batch {
                let mut snapshot = StoredSnapshot::default();
                super::idbrequest::read_record(
                    cx,
                    &global,
                    &bytes,
                    ReadTarget::Snapshot(&mut snapshot),
                )?;
                let keys = snapshot.inspect(|value| index.index_keys(cx, value, None))?;
                entries.push((key, keys));
            }
        }
    }

    pub(crate) fn add_index(
        &self,
        cx: &mut JSContext,
        name: DOMString,
        options: &IDBIndexParameters,
        key_path: KeyPath,
    ) -> DomRoot<IDBIndex> {
        let index = IDBIndex::new(
            cx,
            &self.global(),
            self,
            name.clone(),
            options.multiEntry,
            options.unique,
            key_path,
        );
        self.index_set
            .borrow_mut()
            .insert(name, Dom::from_ref(&index));
        index
    }
}

impl IDBObjectStoreMethods<crate::DomTypeHolder> for IDBObjectStore {
    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-put>
    fn Put(
        &self,
        cx: &mut JSContext,
        value: HandleValue,
        key: HandleValue,
    ) -> Fallible<DomRoot<IDBRequest>> {
        // Step 1. Return the result of running add or put with this, value, key and the
        // no-overwrite flag false.
        self.put(cx, value, key, false)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-add>
    fn Add(
        &self,
        cx: &mut JSContext,
        value: HandleValue,
        key: HandleValue,
    ) -> Fallible<DomRoot<IDBRequest>> {
        // Step 1. Return the result of running add or put with this, value, key and the
        // no-overwrite flag true.
        self.put(cx, value, key, true)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-delete>
    fn Delete(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        // Step 1. Let transaction be this’s transaction.
        // Step 2. Let store be this's object store.
        // Step 3. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 4. If transaction’s state is not active, then throw a "TransactionInactiveError" DOMException.
        // Step 5. If transaction is a read-only transaction, throw a "ReadOnlyError" DOMException.
        self.check_readwrite_transaction_active()?;

        // Step 6. Let range be the result of running the steps to convert a value to a key range with query and null disallowed flag set. Rethrow any exceptions.
        let serialized_query = convert_value_to_key_range(cx, query, Some(true));
        // Step 7. Let operation be an algorithm to run delete records from an object store with store and range.
        // Step 8. Return the result (an IDBRequest) of running asynchronously execute a request with this and operation.
        serialized_query.and_then(|key_range| {
            IDBRequest::execute_async(
                cx,
                self,
                |callback| {
                    AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                        callback,
                        key_range,
                    })
                },
                None,
                None,
            )
        })
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-clear>
    fn Clear(&self, cx: &mut JSContext) -> Fallible<DomRoot<IDBRequest>> {
        // Step 1. Let transaction be this’s transaction.
        // Step 2. Let store be this's object store.
        // Step 3. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 4. If transaction’s state is not active, then throw a "TransactionInactiveError" DOMException.
        // Step 5. If transaction is a read-only transaction, throw a "ReadOnlyError" DOMException.
        self.check_readwrite_transaction_active()?;

        // Step 6. Let operation be an algorithm to run clear an object store with store.
        // Step 7. Return the result (an IDBRequest) of running asynchronously execute a request with this and operation.
        IDBRequest::execute_async(
            cx,
            self,
            |callback| AsyncOperation::ReadWrite(AsyncReadWriteOperation::Clear(callback)),
            None,
            None,
        )
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-get>
    fn Get(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        // Step 1. Let transaction be this’s transaction.
        // Step 2. Let store be this's object store.
        // Step 3. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 4. If transaction’s state is not active, then throw a "TransactionInactiveError" DOMException.
        self.check_transaction_active()?;

        // Step 5. Let range be the result of converting a value to a key range with query and true. Rethrow any exceptions.
        let serialized_query = convert_value_to_key_range(cx, query, Some(true));

        // Step 6. Let operation be an algorithm to run retrieve a value from an object store with the current Realm record, store, and range.
        // Step 7. Return the result (an IDBRequest) of running asynchronously execute a request with this and operation.
        serialized_query.and_then(|q| {
            IDBRequest::execute_async(
                cx,
                self,
                |callback| {
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetItem {
                        callback,
                        key_range: q,
                    })
                },
                None,
                None,
            )
        })
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-getkey>
    fn GetKey(&self, cx: &mut JSContext, query: HandleValue) -> Result<DomRoot<IDBRequest>, Error> {
        // Step 1. Let transaction be this’s transaction.
        // Step 2. Let store be this's object store.
        // Step 3. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 4. If transaction’s state is not active, then throw a "TransactionInactiveError" DOMException.
        self.check_transaction_active()?;

        // Step 5. Let range be the result of converting a value to a key range with query and true. Rethrow any exceptions.
        let serialized_query = convert_value_to_key_range(cx, query, Some(true));

        // Step 6. Run the steps to asynchronously execute a request and return the IDBRequest created by these steps.
        // The steps are run with this object store handle as source and the steps to retrieve a key from an object
        // store as operation, using store and range.
        serialized_query.and_then(|q| {
            IDBRequest::execute_async(
                cx,
                self,
                |callback| {
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetKey {
                        callback,
                        key_range: q,
                    })
                },
                None,
                None,
            )
        })
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbobjectstore-getall>
    fn GetAll(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        count: Option<u32>,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.verify_not_deleted()?;
        self.check_transaction_active()?;
        let (key_range, count, reverse, _) = Self::bulk_query(cx, query, count)?;
        IDBRequest::execute_async(
            cx,
            self,
            |callback| {
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllItems {
                    callback,
                    index: None,
                    unique: false,
                    key_range,
                    count,
                    reverse,
                })
            },
            None,
            None,
        )
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbobjectstore-getallkeys>
    fn GetAllKeys(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        count: Option<u32>,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.verify_not_deleted()?;
        self.check_transaction_active()?;
        let (key_range, count, reverse, _) = Self::bulk_query(cx, query, count)?;
        IDBRequest::execute_async(
            cx,
            self,
            |callback| {
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllKeys {
                    callback,
                    index: None,
                    unique: false,
                    key_range,
                    count,
                    reverse,
                })
            },
            None,
            None,
        )
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbobjectstore-getallrecords>
    fn GetAllRecords(
        &self,
        cx: &mut JSContext,
        options: script_bindings::trace::RootedTraceableBox<IDBGetAllOptions>,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.verify_not_deleted()?;
        self.check_transaction_active()?;
        let (key_range, count, reverse, _) = Self::bulk_options(cx, &options)?;
        IDBRequest::execute_async(
            cx,
            self,
            |callback| {
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::GetAllRecords {
                    callback,
                    index: None,
                    unique: false,
                    key_range,
                    count,
                    reverse,
                })
            },
            None,
            None,
        )
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-count>
    fn Count(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        // Step 1. Let transaction be this’s transaction.
        // Step 2. Let store be this's object store.
        // Step 3. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 4. If transaction’s state is not active, then throw a "TransactionInactiveError" DOMException.
        self.check_transaction_active()?;

        // Step 5. Let range be the result of converting a value to a key range with query. Rethrow any exceptions.
        let serialized_query = convert_value_to_key_range(cx, query, None);

        // Step 6. Let operation be an algorithm to run count the records in a range with store and range.
        // Step 7. Return the result (an IDBRequest) of running asynchronously execute a request with this and operation.
        serialized_query.and_then(|q| {
            IDBRequest::execute_async(
                cx,
                self,
                |callback| {
                    AsyncOperation::ReadOnly(AsyncReadOnlyOperation::Count {
                        callback,
                        key_range: q,
                    })
                },
                None,
                None,
            )
        })
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-opencursor>
    fn OpenCursor(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        direction: IDBCursorDirection,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.open_cursor(cx, query, direction, false, None)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-openkeycursor>
    fn OpenKeyCursor(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        direction: IDBCursorDirection,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.open_cursor(cx, query, direction, true, None)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-name>
    fn Name(&self) -> DOMString {
        self.name.borrow().clone()
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-name>
    fn SetName(&self, value: DOMString) -> ErrorResult {
        // Step 1. Let name be the given value.
        let name = value;

        // Step 2. Let transaction be this’s transaction.
        let transaction = &self.transaction;

        // Step 3. Let store be this’s object store.
        // Step 4. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 5. If transaction is not an upgrade transaction, throw an "InvalidStateError" DOMException.
        if transaction.Mode() != IDBTransactionMode::Versionchange {
            return Err(Error::InvalidState(None));
        }
        // Step 6. If transaction’s state is not active, throw a "TransactionInactiveError" DOMException.
        self.check_transaction_active()?;

        // Step 7. If store’s name is equal to name, terminate these steps.
        if *self.name.borrow() == name {
            return Ok(());
        }

        // Step 8. If an object store named name already exists in store’s database,
        // throw a "ConstraintError" DOMException.
        if transaction.Db().object_store_exists(&name) {
            return Err(Error::Constraint(None));
        }

        let old_name = self.name.borrow().clone();
        transaction.Db().rename_object_store(
            transaction.get_serial_number(),
            &old_name,
            name.clone(),
        )?;
        if let Some(abort_state) = self.abort_state_on_abort.borrow_mut().as_mut() &&
            abort_state.rollback_name.is_none()
        {
            abort_state.rollback_name = Some(old_name.clone());
        }

        // Step 10. Set this’s name to name.
        *self.name.borrow_mut() = name.clone();
        transaction.rename_object_store_handle_cache(&old_name, &name, self);
        Ok(())
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-keypath>
    fn KeyPath(&self, cx: &mut JSContext, mut ret_val: MutableHandleValue) {
        match &self.key_path {
            Some(path) => path.reflect(cx, &self.key_path_array, ret_val),
            None => ret_val.set(NullValue()),
        }
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-indexnames>
    fn IndexNames(&self, cx: &mut JSContext) -> DomRoot<DOMStringList> {
        let global = self.global();
        if let Some(names) = self.index_names.borrow().clone() {
            return DOMStringList::new(cx, &global, names);
        }
        let list = DOMStringList::new_sorted(cx, &global, self.index_set.borrow().keys());
        *self.index_names.borrow_mut() = Some(list.snapshot());
        list
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-transaction>
    fn Transaction(&self) -> DomRoot<IDBTransaction> {
        self.transaction()
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-autoincrement>
    fn AutoIncrement(&self) -> bool {
        self.has_key_generator()
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-createindex>
    fn CreateIndex(
        &self,
        cx: &mut JSContext,
        name: DOMString,
        key_path: StringOrStringSequence,
        options: &IDBIndexParameters,
    ) -> Fallible<DomRoot<IDBIndex>> {
        let key_path: KeyPath = key_path.into();
        // Step 3. If transaction is not an upgrade transaction, throw an "InvalidStateError" DOMException.
        if self.transaction.Mode() != IDBTransactionMode::Versionchange {
            return Err(Error::InvalidState(None));
        }

        // Step 4. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;
        // Step 5. If transaction is not active, throw a "TransactionInactiveError" DOMException.
        self.check_transaction_active()?;

        // Step 6. If an index named name already exists in store, throw a "ConstraintError" DOMException.
        if self.index_set.borrow().contains_key(&name) {
            return Err(Error::Constraint(None));
        }

        let js_key_path = match key_path.clone() {
            KeyPath::String(s) => StringOrStringSequence::String(s),
            KeyPath::StringSequence(s) => StringOrStringSequence::StringSequence(s),
        };

        // Step 7. If keyPath is not a valid key path, throw a "SyntaxError" DOMException.
        if !is_valid_key_path(&js_key_path) {
            return Err(Error::Syntax(None));
        }
        // Step 8. Let unique be set if options’s unique member is true, and unset otherwise.
        // Step 9. Let multiEntry be set if options’s multiEntry member is true, and unset otherwise.
        // Step 10. If keyPath is a sequence and multiEntry is set, throw an "InvalidAccessError" DOMException.
        if matches!(key_path, KeyPath::StringSequence(_)) && options.multiEntry {
            return Err(Error::InvalidAccess(None));
        }

        // Step 11. Let index be a new index in store.
        // Set index’s name to name and key path to keyPath. If unique is set, set index’s unique flag.
        // If multiEntry is set, set index’s multiEntry flag.
        let create_index_operation = SyncOperation::CreateIndex(
            self.global().origin().immutable().clone(),
            self.db_name.to_string(),
            self.transaction.get_serial_number(),
            self.name.borrow().to_string(),
            name.to_string(),
            key_path.clone().into(),
            options.unique,
            options.multiEntry,
        );
        if self
            .get_idb_thread()
            .send(IndexedDBThreadMsg::Sync(create_index_operation))
            .is_err()
        {
            return Err(Error::Operation(None));
        }

        // Step 12. Add index to this object store handle's index set.
        self.snapshot_indexes_before_change();
        let index = self.add_index(cx, name.clone(), options, key_path);
        match self.populate_index(cx, &index, &name) {
            Ok(()) => {},
            Err(Error::Constraint(_)) => self.transaction.defer_index_conflict(),
            Err(error) => {
                self.transaction.initiate_abort(cx, error);
                self.transaction.request_backend_abort();
            },
        }

        // Step 13. Return a new index handle associated with index and this object store handle.
        Ok(index)
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbobjectstore-deleteindex>
    fn DeleteIndex(&self, name: DOMString) -> Fallible<()> {
        // Step 3. If transaction is not an upgrade transaction, throw an "InvalidStateError" DOMException.
        if self.transaction.Mode() != IDBTransactionMode::Versionchange {
            return Err(Error::InvalidState(None));
        }
        // Step 4. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;
        // Step 5. If transaction is not active, throw a "TransactionInactiveError" DOMException.
        self.check_transaction_active()?;
        // Step 6. Let index be the index named name in store if one exists,
        // or throw a "NotFoundError" DOMException otherwise.
        if !self.index_set.borrow().contains_key(&name) {
            return Err(Error::NotFound(None));
        }
        // Step 7. Remove index from this object store handle's index set.
        self.snapshot_indexes_before_change();
        self.index_set.borrow_mut().retain(|n, _| n != &name);
        // Step 8. Destroy index.
        let delete_index_operation = SyncOperation::DeleteIndex(
            self.global().origin().immutable().clone(),
            self.db_name.to_string(),
            self.transaction.get_serial_number(),
            self.name.borrow().to_string(),
            String::from(name),
        );
        self.get_idb_thread()
            .send(IndexedDBThreadMsg::Sync(delete_index_operation))
            .unwrap();
        Ok(())
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbobjectstore-index>
    fn Index(&self, name: DOMString) -> Fallible<DomRoot<IDBIndex>> {
        // Step 3. If store has been deleted, throw an "InvalidStateError" DOMException.
        self.verify_not_deleted()?;

        // Step 4. If the transaction's state is finished, then throw an "InvalidStateError" DOMException.
        if !self.transaction.can_lookup_handles() {
            return Err(Error::InvalidState(None));
        }

        // Step 5. Let index be the index named name in this’s index set if one exists, or throw a "NotFoundError" DOMException otherwise.
        let index_set = self.index_set.borrow();
        let index = index_set.get(&name).ok_or(Error::NotFound(None))?;

        // Step 6. Return an index handle associated with index and this.
        Ok(index.as_rooted())
    }
}
