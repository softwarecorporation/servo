/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::Heap;
use js::jsval::{JSVal, UndefinedValue};
use js::rust::MutableHandleValue;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use storage_traits::indexeddb::IndexedDBRecord;

use crate::dom::bindings::codegen::Bindings::IDBRecordBinding::IDBRecordMethods;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::indexeddb::key_type_to_jsval;
use js::structured_clone::{Destination, ReadTarget};

#[dom_struct]
pub(crate) struct IDBRecord {
    reflector_: Reflector,
    #[ignore_malloc_size_of = "V8"]
    key: Heap<JSVal>,
    #[ignore_malloc_size_of = "V8"]
    primary_key: Heap<JSVal>,
    #[ignore_malloc_size_of = "V8"]
    value: Heap<JSVal>,
}

impl IDBRecord {
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        record: IndexedDBRecord,
    ) -> Fallible<DomRoot<Self>> {
        rooted!(&in(cx) let mut value = UndefinedValue());
        super::idbrequest::read_record(
            cx,
            global,
            &record.value,
            ReadTarget::Value(value.handle_mut(), Destination::Stored),
        )?;
        rooted!(&in(cx) let mut key = UndefinedValue());
        rooted!(&in(cx) let mut primary_key = UndefinedValue());
        key_type_to_jsval(cx, &record.key, key.handle_mut());
        key_type_to_jsval(cx, &record.primary_key, primary_key.handle_mut());
        let result = reflect_dom_object_with_cx(
            Box::new(Self {
                reflector_: Reflector::new(),
                key: Heap::default(),
                primary_key: Heap::default(),
                value: Heap::default(),
            }),
            global,
            cx,
        );
        result.key.set(key.get());
        result.primary_key.set(primary_key.get());
        result.value.set(value.get());
        Ok(result)
    }
}

impl IDBRecordMethods<crate::DomTypeHolder> for IDBRecord {
    fn Key(&self, _cx: &mut JSContext, mut out: MutableHandleValue) {
        out.set(self.key.get());
    }

    fn PrimaryKey(&self, _cx: &mut JSContext, mut out: MutableHandleValue) {
        out.set(self.primary_key.get());
    }

    fn Value(&self, _cx: &mut JSContext, mut out: MutableHandleValue) {
        out.set(self.value.get());
    }
}
