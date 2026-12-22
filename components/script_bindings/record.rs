/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `Record` (open-ended dictionary) type.

use std::cmp::Eq;
use std::hash::Hash;
use std::marker::Sized;
use std::ops::{Deref, DerefMut};

use indexmap::IndexMap;
use js::context::{JSContext, RawJSContext};
use js::conversions::{ConversionResult, FromJSValConvertible, ToJSValConvertible};
use js::jsapi::JSPROP_ENUMERATE;
use js::jsval::{ObjectValue, UndefinedValue};
use js::rust::wrappers2::{JS_DefineUCProperty2, JS_NewPlainObject};
use js::rust::{HandleValue, MutableHandleValue};
use js::v8_glue::record;

use crate::conversions::StringificationBehavior;
use crate::str::{ByteString, DOMString, USVString};

pub trait RecordKey: Eq + Hash + Sized {
    fn to_utf16_vec(&self) -> Vec<u16>;

    /// Convert an enumerable property name to the declared WebIDL key type.
    #[allow(clippy::result_unit_err)]
    fn from_key(cx: &mut JSContext, key: HandleValue) -> Result<ConversionResult<Self>, ()>;
}

impl RecordKey for DOMString {
    fn to_utf16_vec(&self) -> Vec<u16> {
        self.str().encode_utf16().collect::<Vec<_>>()
    }

    fn from_key(cx: &mut JSContext, key: HandleValue) -> Result<ConversionResult<Self>, ()> {
        Self::safe_from_jsval(cx, key, StringificationBehavior::Default)
    }
}

impl RecordKey for USVString {
    fn to_utf16_vec(&self) -> Vec<u16> {
        self.0.encode_utf16().collect::<Vec<_>>()
    }

    fn from_key(cx: &mut JSContext, key: HandleValue) -> Result<ConversionResult<Self>, ()> {
        Self::safe_from_jsval(cx, key, ())
    }
}

impl RecordKey for ByteString {
    fn to_utf16_vec(&self) -> Vec<u16> {
        self.iter().map(|&x| x as u16).collect::<Vec<u16>>()
    }

    fn from_key(cx: &mut JSContext, key: HandleValue) -> Result<ConversionResult<Self>, ()> {
        Self::safe_from_jsval(cx, key, ())
    }
}

/// The `Record` (open-ended dictionary) type.
#[derive(Clone, JSTraceable)]
pub struct Record<K: RecordKey + crate::JSTraceable, V: crate::JSTraceable> {
    #[custom_trace]
    map: IndexMap<K, V>,
}

impl<K: RecordKey + crate::JSTraceable, V: crate::JSTraceable> Record<K, V> {
    /// Create an empty `Record`.
    pub fn new() -> Self {
        Record {
            map: IndexMap::new(),
        }
    }
}

impl<K: RecordKey + crate::JSTraceable, V: crate::JSTraceable> Deref for Record<K, V> {
    type Target = IndexMap<K, V>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl<K: RecordKey + crate::JSTraceable, V: crate::JSTraceable> DerefMut for Record<K, V> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.map
    }
}

impl<K, V, C> FromJSValConvertible for Record<K, V>
where
    K: RecordKey + crate::JSTraceable,
    V: FromJSValConvertible<Config = C> + crate::JSTraceable,
    C: Clone,
{
    type Config = C;
    unsafe fn from_jsval(
        _cx: *mut RawJSContext,
        value: HandleValue,
        config: C,
    ) -> Result<ConversionResult<Self>, ()> {
        // TODO https://github.com/servo/mozjs/issues/749
        let mut cx = unsafe { crate::script_runtime::temp_cx() };
        FromJSValConvertible::safe_from_jsval(&mut cx, value, config)
    }

    fn safe_from_jsval(
        cx: &mut JSContext,
        value: HandleValue,
        config: C,
    ) -> Result<ConversionResult<Self>, ()> {
        if !value.is_object() {
            return Ok(ConversionResult::Failure(
                c"Record value was not an object".into(),
            ));
        }

        // https://webidl.spec.whatwg.org/#es-record
        // Snapshot only the names. A getter or value conversion can change later descriptors.
        let mut map = IndexMap::new();
        for name in record::own_keys(value.get())? {
            if !record::enumerable(value.get(), name)? {
                continue;
            }
            rooted!(&in(cx) let name = name);
            let key = match K::from_key(cx, name.handle())? {
                ConversionResult::Success(key) => key,
                ConversionResult::Failure(message) => {
                    return Ok(ConversionResult::Failure(message));
                },
            };

            rooted!(&in(cx) let property = record::get(value.get(), name.handle().get())?);
            let property = match V::safe_from_jsval(cx, property.handle(), config.clone())? {
                ConversionResult::Success(property) => property,
                ConversionResult::Failure(message) => {
                    return Ok(ConversionResult::Failure(message));
                },
            };
            map.insert(key, property);
        }

        Ok(ConversionResult::Success(Record { map }))
    }
}

impl<K, V> ToJSValConvertible for Record<K, V>
where
    K: RecordKey + crate::JSTraceable,
    V: ToJSValConvertible + crate::JSTraceable,
{
    #[inline]
    unsafe fn to_jsval(&self, _cx: *mut RawJSContext, rval: MutableHandleValue) {
        // TODO: https://github.com/servo/mozjs/issues/764
        // This is needed until the `RawJSContext` version is removed from the trait.
        let mut cx = unsafe { crate::script_runtime::temp_cx() };
        ToJSValConvertible::safe_to_jsval(self, &mut cx, rval);
    }

    fn safe_to_jsval(&self, cx: &mut JSContext, mut rval: MutableHandleValue) {
        rooted!(&in(cx) let js_object = unsafe { JS_NewPlainObject(cx) });
        assert!(!js_object.handle().is_null());

        rooted!(&in(cx) let mut js_value = UndefinedValue());
        for (key, value) in &self.map {
            let key = key.to_utf16_vec();
            value.safe_to_jsval(cx, js_value.handle_mut());

            assert!(unsafe {
                JS_DefineUCProperty2(
                    cx,
                    js_object.handle(),
                    key.as_ptr(),
                    key.len(),
                    js_value.handle(),
                    JSPROP_ENUMERATE as u32,
                )
            });
        }

        rval.set(ObjectValue(js_object.handle().get()));
    }
}

impl<K: RecordKey + crate::JSTraceable, V: crate::JSTraceable> Default for Record<K, V> {
    fn default() -> Self {
        Self::new()
    }
}
