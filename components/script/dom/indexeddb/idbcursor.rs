/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::Heap;
use js::jsval::{JSVal, UndefinedValue};
use js::rust::{HandleValue, MutableHandleValue};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use storage_traits::indexeddb::{
    AsyncOperation, AsyncReadOnlyOperation, AsyncReadWriteOperation, IndexedDBKeyRange,
    IndexedDBKeyType, IndexedDBRecord,
};

use crate::dom::bindings::codegen::Bindings::IDBCursorBinding::{
    IDBCursorDirection, IDBCursorMethods,
};
use crate::dom::bindings::codegen::Bindings::IDBIndexBinding::IDBIndexMethods;
use crate::dom::bindings::codegen::UnionTypes::IDBObjectStoreOrIDBIndex;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::globalscope::GlobalScope;
use crate::dom::indexeddb::idbindex::IDBIndex;
use crate::dom::indexeddb::idbobjectstore::IDBObjectStore;
use crate::dom::indexeddb::idbrequest::IDBRequest;
use crate::dom::indexeddb::idbtransaction::IDBTransaction;
use crate::indexeddb::{convert_value_to_key, key_type_to_jsval};
use js::structured_clone::{Destination, ReadTarget};

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) enum ObjectStoreOrIndex {
    ObjectStore(Dom<IDBObjectStore>),
    Index(Dom<IDBIndex>),
}

#[dom_struct]
pub(crate) struct IDBCursor {
    reflector_: Reflector,

    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-transaction>
    transaction: Dom<IDBTransaction>,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-range>
    #[no_trace]
    range: IndexedDBKeyRange,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-source>
    source: ObjectStoreOrIndex,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-direction>
    direction: IDBCursorDirection,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-position>
    #[no_trace]
    position: DomRefCell<Option<IndexedDBKeyType>>,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-key>
    #[no_trace]
    key: DomRefCell<Option<IndexedDBKeyType>>,
    #[ignore_malloc_size_of = "mozjs"]
    cached_key: DomRefCell<Option<Heap<JSVal>>>,
    #[ignore_malloc_size_of = "mozjs"]
    cached_primary_key: DomRefCell<Option<Heap<JSVal>>>,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-value>
    #[ignore_malloc_size_of = "mozjs"]
    value: Heap<JSVal>,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-got-value-flag>
    got_value: Cell<bool>,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-object-store-position>
    #[no_trace]
    object_store_position: DomRefCell<Option<IndexedDBKeyType>>,
    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-key-only-flag>
    key_only: bool,

    /// <https://w3c.github.io/IndexedDB/#cursor-request>
    request: MutNullableDom<IDBRequest>,
}

impl IDBCursor {
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    pub(crate) fn new_inherited(
        transaction: &IDBTransaction,
        direction: IDBCursorDirection,
        got_value: bool,
        source: ObjectStoreOrIndex,
        range: IndexedDBKeyRange,
        key_only: bool,
    ) -> IDBCursor {
        IDBCursor {
            reflector_: Reflector::new(),
            transaction: Dom::from_ref(transaction),
            range,
            source,
            direction,
            position: DomRefCell::new(None),
            key: DomRefCell::new(None),
            cached_key: DomRefCell::new(None),
            cached_primary_key: DomRefCell::new(None),
            value: Heap::default(),
            got_value: Cell::new(got_value),
            object_store_position: DomRefCell::new(None),
            key_only,
            request: Default::default(),
        }
    }

    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        transaction: &IDBTransaction,
        direction: IDBCursorDirection,
        got_value: bool,
        source: ObjectStoreOrIndex,
        range: IndexedDBKeyRange,
        key_only: bool,
    ) -> DomRoot<IDBCursor> {
        reflect_dom_object_with_cx(
            Box::new(IDBCursor::new_inherited(
                transaction,
                direction,
                got_value,
                source,
                range,
                key_only,
            )),
            global,
            cx,
        )
    }

    fn set_position(&self, position: Option<IndexedDBKeyType>) {
        let changed = *self.position.borrow() != position;
        *self.position.borrow_mut() = position;
        if changed {
            *self.cached_primary_key.borrow_mut() = None;
        }
    }

    fn set_key(&self, key: Option<IndexedDBKeyType>) {
        let key_changed = {
            let current_key = self.key.borrow();
            current_key.as_ref() != key.as_ref()
        };
        *self.key.borrow_mut() = key;
        if key_changed {
            *self.cached_key.borrow_mut() = None;
        }
    }

    fn set_object_store_position(&self, object_store_position: Option<IndexedDBKeyType>) {
        let changed = *self.object_store_position.borrow() != object_store_position;
        *self.object_store_position.borrow_mut() = object_store_position;
        if changed {
            *self.cached_primary_key.borrow_mut() = None;
        }
    }

    pub(crate) fn set_request(&self, request: &IDBRequest) {
        self.request.set(Some(request));
    }

    pub(crate) fn value(&self, mut out: MutableHandleValue) {
        out.set(self.value.get());
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#cursor-effective-key>
    pub(crate) fn effective_key(&self) -> Option<IndexedDBKeyType> {
        match &self.source {
            ObjectStoreOrIndex::ObjectStore(_) => self.position.borrow().clone(),
            ObjectStoreOrIndex::Index(_) => self.object_store_position.borrow().clone(),
        }
    }
}

impl IDBCursorMethods<crate::DomTypeHolder> for IDBCursor {
    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbcursor-source>
    fn Source(&self) -> IDBObjectStoreOrIDBIndex {
        match &self.source {
            ObjectStoreOrIndex::ObjectStore(source) => {
                IDBObjectStoreOrIDBIndex::IDBObjectStore(source.as_rooted())
            }
            ObjectStoreOrIndex::Index(source) => {
                IDBObjectStoreOrIDBIndex::IDBIndex(source.as_rooted())
            }
        }
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbcursor-direction>
    fn Direction(&self) -> IDBCursorDirection {
        self.direction
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbcursor-key>
    fn Key(&self, cx: &mut JSContext, mut value: MutableHandleValue) {
        // The key getter steps are to return the result of converting a key to a value with the cursor’s current key.
        //
        // NOTE: If key returns an object (e.g. a Date or Array), it returns the
        // same object instance every time it is inspected, until the cursor’s key is changed.
        // This means that if the object is modified, those modifications will be seen by
        // anyone inspecting the value of the cursor. However modifying such an object does not
        // modify the contents of the database.
        if let Some(cached) = &*self.cached_key.borrow() {
            value.set(cached.get());
            return;
        }

        match self.key.borrow().as_ref() {
            Some(key) => key_type_to_jsval(cx, key, value.reborrow()),
            None => value.set(UndefinedValue()),
        }

        *self.cached_key.borrow_mut() = Some(Heap::default());
        self.cached_key.borrow().as_ref().unwrap().set(value.get());
    }

    /// <https://www.w3.org/TR/IndexedDB-3/#dom-idbcursor-primarykey>
    fn PrimaryKey(&self, cx: &mut JSContext, mut value: MutableHandleValue) {
        // NOTE: If primaryKey returns an object (e.g. a Date or Array),
        // it returns the same object instance every time it is inspected,
        // until the cursor’s effective key is changed. This means that if the object is modified,
        // those modifications will be seen by anyone inspecting the value of the cursor.
        // However modifying such an object does not modify the contents of the database.
        if let Some(cached) = &*self.cached_primary_key.borrow() {
            value.set(cached.get());
            return;
        }

        match self.effective_key() {
            Some(effective_key) => key_type_to_jsval(cx, &effective_key, value.reborrow()),
            None => value.set(UndefinedValue()),
        }

        *self.cached_primary_key.borrow_mut() = Some(Heap::default());
        self.cached_primary_key
            .borrow()
            .as_ref()
            .unwrap()
            .set(value.get());
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbcursor-request>
    fn Request(&self) -> DomRoot<IDBRequest> {
        self.request
            .get()
            .expect("IDBCursor.request should be set when cursor is opened")
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbcursor-continue>
    fn Continue(&self, cx: &mut JSContext, key: HandleValue) -> Fallible<()> {
        self.move_cursor(cx, Some(key), None, 0)
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbcursor-continueprimarykey>
    fn ContinuePrimaryKey(
        &self,
        cx: &mut JSContext,
        key: HandleValue,
        primary_key: HandleValue,
    ) -> Fallible<()> {
        self.move_cursor(cx, Some(key), Some(primary_key), 0)
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbcursor-advance>
    fn Advance(&self, cx: &mut JSContext, count: u32) -> Fallible<()> {
        let offset = count
            .checked_sub(1)
            .ok_or_else(|| Error::Type(c"Count must be positive".to_owned()))?;
        self.move_cursor(cx, None, None, offset)
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbcursor-update>
    fn Update(&self, cx: &mut JSContext, value: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        let (store, key) = self.write_target()?;
        let request = store.store_value(cx, value, Some(key), false)?;
        request.set_cursor_source(self);
        Ok(request)
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbcursor-delete>
    fn Delete(&self, cx: &mut JSContext) -> Fallible<DomRoot<IDBRequest>> {
        let (store, key) = self.write_target()?;
        let request = IDBRequest::execute_async(
            cx,
            store,
            |callback| {
                AsyncOperation::ReadWrite(AsyncReadWriteOperation::RemoveItem {
                    callback,
                    key_range: IndexedDBKeyRange::only(key),
                })
            },
            None,
            None,
        )?;
        request.set_cursor_source(self);
        Ok(request)
    }
}

impl IDBCursor {
    fn store(&self) -> &IDBObjectStore {
        match &self.source {
            ObjectStoreOrIndex::ObjectStore(store) => store,
            ObjectStoreOrIndex::Index(index) => index.store(),
        }
    }

    fn verify_source(&self) -> Fallible<()> {
        match &self.source {
            ObjectStoreOrIndex::ObjectStore(store) => store.verify_not_deleted(),
            ObjectStoreOrIndex::Index(index) => index.store().verify_index(index, &index.Name()),
        }
    }

    fn write_target(&self) -> Fallible<(&IDBObjectStore, IndexedDBKeyType)> {
        let store = self.store();
        store.check_readwrite_transaction_active()?;
        self.verify_source()?;
        if !self.got_value.get() || self.key_only {
            return Err(Error::InvalidState(None));
        }
        Ok((
            store,
            self.effective_key().ok_or(Error::InvalidState(None))?,
        ))
    }

    fn reverse(&self) -> bool {
        matches!(
            self.direction,
            IDBCursorDirection::Prev | IDBCursorDirection::Prevunique
        )
    }

    fn unique(&self) -> bool {
        matches!(
            self.direction,
            IDBCursorDirection::Nextunique | IDBCursorDirection::Prevunique
        )
    }

    fn move_cursor(
        &self,
        cx: &mut JSContext,
        key: Option<HandleValue>,
        primary: Option<HandleValue>,
        offset: u32,
    ) -> Fallible<()> {
        self.store().check_transaction_active()?;
        self.verify_source()?;
        if primary.is_some()
            && (self.unique() || matches!(self.source, ObjectStoreOrIndex::ObjectStore(_)))
        {
            return Err(Error::InvalidAccess(None));
        }
        if !self.got_value.get() {
            return Err(Error::InvalidState(None));
        }

        // Implicit continuation excludes the current pair, even after deletion.
        let mut primary_bound = None;
        let reverse = self.reverse();
        let mut key_range = self.range.clone();
        let (bound, open) = if reverse {
            (&mut key_range.upper, &mut key_range.upper_open)
        } else {
            (&mut key_range.lower, &mut key_range.lower_open)
        };
        if let Some(key) = key.filter(|key| primary.is_some() || !key.is_undefined()) {
            let key = convert_value_to_key(cx, key, None)?.into_result()?;
            if let Some(primary) = primary {
                primary_bound = Some(convert_value_to_key(cx, primary, None)?.into_result()?);
            }
            let position = self.position.borrow();
            let position = position.as_ref().ok_or(Error::InvalidState(None))?;
            let current = self.object_store_position.borrow();
            let target = (&key, primary_bound.as_ref());
            let previous = (position, primary_bound.as_ref().and(current.as_ref()));
            if (reverse && target >= previous) || (!reverse && target <= previous) {
                return Err(Error::Data(None));
            }
            *bound = Some(key);
            *open = false;
        } else {
            *bound = self.position.borrow().clone();
            if !self.unique() {
                primary_bound = self.object_store_position.borrow().clone();
            }
            *open = true;
        }
        self.iterate(cx, key_range, offset, primary_bound)?;
        self.got_value.set(false);
        Ok(())
    }

    pub(super) fn iterate(
        &self,
        cx: &mut JSContext,
        range: IndexedDBKeyRange,
        offset: u32,
        primary_bound: Option<IndexedDBKeyType>,
    ) -> Fallible<DomRoot<IDBRequest>> {
        // Key conversion can run script that deletes or renames the index.
        self.verify_source()?;
        IDBRequest::execute_async(
            cx,
            self.store(),
            |callback| {
                AsyncOperation::ReadOnly(match &self.source {
                    ObjectStoreOrIndex::ObjectStore(_) => AsyncReadOnlyOperation::Iterate {
                        callback,
                        key_range: range,
                        reverse: self.reverse(),
                        key_only: self.key_only,
                        offset,
                    },
                    ObjectStoreOrIndex::Index(index) => AsyncReadOnlyOperation::IndexIterate {
                        callback,
                        name: index.Name().into(),
                        range,
                        reverse: self.reverse(),
                        unique: self.unique(),
                        key_only: self.key_only,
                        offset,
                        primary_bound,
                    },
                })
            },
            self.request.get(),
            Some(Trusted::new(self)),
        )
    }
}

/// <https://w3c.github.io/IndexedDB/#iterate-a-cursor>
pub(crate) fn iterate_cursor(
    global: &GlobalScope,
    cx: &mut JSContext,
    target: &Trusted<IDBCursor>,
    record: Option<IndexedDBRecord>,
) -> Fallible<Option<DomRoot<IDBCursor>>> {
    let cursor = target.root();
    let Some(record) = record else {
        cursor.set_key(None);
        if matches!(cursor.source, ObjectStoreOrIndex::Index(_)) {
            cursor.set_object_store_position(None);
        }
        cursor.value.set(UndefinedValue());
        return Ok(None);
    };
    if !cursor.key_only {
        rooted!(&in(cx) let mut value = UndefinedValue());
        super::idbrequest::read_record(
            cx,
            global,
            &record.value,
            ReadTarget::Value(value.handle_mut(), Destination::Stored),
        )?;
        cursor.value.set(value.get());
    }
    if matches!(cursor.source, ObjectStoreOrIndex::Index(_)) {
        cursor.set_object_store_position(Some(record.primary_key));
    }
    cursor.set_position(Some(record.key.clone()));
    cursor.set_key(Some(record.key));
    cursor.got_value.set(true);
    Ok(Some(cursor))
}
