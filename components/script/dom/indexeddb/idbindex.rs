/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::MutableHandleValue;
use js::jsapi::Heap;
use js::jsval::JSVal;
use js::rust::HandleValue;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::IDBIndexBinding::IDBIndexMethods;
use script_bindings::error::{ErrorResult, Fallible};
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use script_bindings::str::DOMString;
use storage_traits::indexeddb::{
    AsyncOperation, AsyncReadOnlyOperation, IndexKey, IndexedDBKeyType,
};

use crate::dom::bindings::codegen::Bindings::IDBCursorBinding::IDBCursorDirection;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::dom::idbobjectstore::KeyPath;
use crate::dom::indexeddb::idbobjectstore::IDBObjectStore;
use crate::dom::indexeddb::idbrequest::IDBRequest;
use crate::indexeddb::{ExtractionResult, convert_value_to_key_range, extract_key};

#[dom_struct]
pub(crate) struct IDBIndex {
    reflector_: Reflector,
    object_store: DomRoot<IDBObjectStore>,
    name: DomRefCell<DOMString>,
    multi_entry: bool,
    unique: bool,
    key_path: KeyPath,
    #[ignore_malloc_size_of = "V8"]
    key_path_array: Heap<JSVal>,
}

impl IDBIndex {
    pub fn new_inherited(
        object_store: DomRoot<IDBObjectStore>,
        name: DOMString,
        multi_entry: bool,
        unique: bool,
        key_path: KeyPath,
    ) -> IDBIndex {
        IDBIndex {
            reflector_: Reflector::new(),
            object_store,
            name: DomRefCell::new(name),
            multi_entry,
            unique,
            key_path,
            key_path_array: Heap::default(),
        }
    }

    pub fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        object_store: DomRoot<IDBObjectStore>,
        name: DOMString,
        multi_entry: bool,
        unique: bool,
        key_path: KeyPath,
    ) -> DomRoot<IDBIndex> {
        reflect_dom_object_with_cx(
            Box::new(IDBIndex::new_inherited(
                object_store,
                name,
                multi_entry,
                unique,
                key_path,
            )),
            global,
            cx,
        )
    }

    pub(super) fn set_handle_name(&self, name: DOMString) {
        *self.name.borrow_mut() = name;
    }

    pub(super) fn store(&self) -> &IDBObjectStore {
        &self.object_store
    }

    /// Extract from a decoded record. Only pending writes can have a generated inline path.
    pub(crate) fn index_keys(
        &self,
        cx: &mut JSContext,
        value: HandleValue,
        generated_path: Option<&DOMString>,
    ) -> Fallible<Vec<IndexKey>> {
        if let Some(generated) = generated_path {
            match &self.key_path {
                KeyPath::String(path) if path == generated => return Ok(vec![IndexKey::Generated]),
                KeyPath::StringSequence(paths) if paths.contains(generated) => {
                    let mut parts = Vec::with_capacity(paths.len());
                    for path in paths {
                        if path == generated {
                            parts.push(None);
                            continue;
                        }
                        let ExtractionResult::Key(key) =
                            extract_key(cx, value, &KeyPath::String(path.clone()), None)?
                        else {
                            return Ok(Vec::new());
                        };
                        parts.push(Some(key));
                    }
                    return Ok(vec![IndexKey::Compound(parts)]);
                },
                _ => {},
            }
        }
        match extract_key(cx, value, &self.key_path, Some(self.multi_entry))? {
            ExtractionResult::Key(IndexedDBKeyType::Array(keys)) if self.multi_entry => {
                Ok(keys.into_iter().map(IndexKey::Key).collect())
            },
            ExtractionResult::Key(key) => Ok(vec![IndexKey::Key(key)]),
            ExtractionResult::Invalid | ExtractionResult::Failure => Ok(Vec::new()),
        }
    }
}

impl IDBIndexMethods<crate::DomTypeHolder> for IDBIndex {
    fn OpenCursor(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        direction: IDBCursorDirection,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.object_store
            .open_cursor(cx, query, direction, false, Some(self))
    }

    fn OpenKeyCursor(
        &self,
        cx: &mut JSContext,
        query: HandleValue,
        direction: IDBCursorDirection,
    ) -> Fallible<DomRoot<IDBRequest>> {
        self.object_store
            .open_cursor(cx, query, direction, true, Some(self))
    }

    fn Count(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        let name = self.Name();
        self.object_store.verify_index(self, &name)?;
        let range = convert_value_to_key_range(cx, query, None)?;
        let request = IDBRequest::execute_async(
            cx,
            &self.object_store,
            |callback| {
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::IndexCount {
                    callback,
                    name: name.into(),
                    range,
                })
            },
            None,
            None,
        )?;
        request.set_index_source(self);
        Ok(request)
    }

    fn Get(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        let name = self.Name();
        self.object_store.verify_index(self, &name)?;
        let range = convert_value_to_key_range(cx, query, Some(true))?;
        let request = IDBRequest::execute_async(
            cx,
            &self.object_store,
            |callback| {
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::IndexGet {
                    callback,
                    name: name.into(),
                    range,
                })
            },
            None,
            None,
        )?;
        request.set_index_source(self);
        Ok(request)
    }

    fn GetKey(&self, cx: &mut JSContext, query: HandleValue) -> Fallible<DomRoot<IDBRequest>> {
        let name = self.Name();
        self.object_store.verify_index(self, &name)?;
        let range = convert_value_to_key_range(cx, query, Some(true))?;
        let request = IDBRequest::execute_async(
            cx,
            &self.object_store,
            |callback| {
                AsyncOperation::ReadOnly(AsyncReadOnlyOperation::IndexGetKey {
                    callback,
                    name: name.into(),
                    range,
                })
            },
            None,
            None,
        )?;
        request.set_index_source(self);
        Ok(request)
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbindex-name>
    fn Name(&self) -> DOMString {
        self.name.borrow().clone()
    }

    /// <https://w3c.github.io/IndexedDB/#dom-idbindex-name>
    fn SetName(&self, name: DOMString) -> ErrorResult {
        self.object_store.rename_index(self, self.Name(), name)
    }

    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-objectstore>
    fn ObjectStore(&self) -> DomRoot<IDBObjectStore> {
        self.object_store.clone()
    }

    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-multientry>
    fn MultiEntry(&self) -> bool {
        self.multi_entry
    }

    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-unique>
    fn Unique(&self) -> bool {
        self.unique
    }

    /// <https://www.w3.org/TR/IndexedDB/#dom-idbindex-keypath>
    fn KeyPath(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        self.key_path.reflect(cx, &self.key_path_array, retval);
    }
}
