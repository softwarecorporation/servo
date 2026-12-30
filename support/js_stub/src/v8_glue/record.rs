/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! WebIDL record operations. Release the V8 scope between operations so that
//! key and value conversions can themselves enter V8.

use rusty_v8 as v8;

use super::{set_pending_exception, with_scope};
use crate::bindings_bridge::{jsval_to_v8, v8_to_jsval};
use crate::jsapi::JSVal;

fn checked<R>(operation: impl FnOnce(&v8::PinScope) -> Option<R>) -> Result<R, ()> {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let result = operation(scope);
        if let Some(exception) = scope.exception() {
            set_pending_exception(v8_to_jsval(scope, exception));
            return Err(());
        }
        result.ok_or(())
    })
}

pub enum Key<'a> {
    Member(&'static str),
    Entry(&'a [u16]),
}

/// The property owns its value once CreateDataProperty returns. Keep temporary
/// strings and nested dictionaries alive only through that handoff to V8.
pub fn define(
    cx: &mut crate::context::JSContext,
    object: *mut crate::jsapi::JSObject,
    key: Key<'_>,
    value: &dyn crate::conversions::ToJSValConvertible,
) -> Result<(), ()> {
    let mut member = JSVal::undefined();
    super::with_return_slot(&raw mut member, || {
        // SAFETY: this conversion has exclusive access to the local member slot.
        value.safe_to_jsval(cx, unsafe { crate::jsapi::MutableHandle::from_raw(&raw mut member) });
        checked(|scope| {
            let object = super::object_local(scope, object)?;
            let key = match key {
                Key::Member(name) => v8::String::new(scope, name)?,
                Key::Entry(units) => v8::String::new_from_two_byte(scope, units, v8::NewStringType::Normal)?,
            };
            let value = crate::bindings_bridge::callback_value(scope, member)?;
            object.create_data_property(scope, key.into(), value)?.then_some(())
        })
    })
}

pub fn own_keys(value: JSVal) -> Result<Vec<JSVal>, ()> {
    checked(|scope| {
        let object = v8::Local::<v8::Object>::try_from(jsval_to_v8(scope, value)?).ok()?;
        let keys = object.get_own_property_names(
            scope,
            v8::GetPropertyNamesArgs {
                property_filter: v8::PropertyFilter::ALL_PROPERTIES,
                key_conversion: v8::KeyConversionMode::ConvertToString,
                ..Default::default()
            },
        )?;
        (0..keys.length())
            .map(|i| Some(v8_to_jsval(scope, keys.get_index(scope, i)?)))
            .collect()
    })
}

pub fn enumerable(value: JSVal, key: JSVal) -> Result<bool, ()> {
    checked(|scope| {
        let object = v8::Local::<v8::Object>::try_from(jsval_to_v8(scope, value)?).ok()?;
        let name = v8::Local::<v8::Name>::try_from(jsval_to_v8(scope, key)?).ok()?;
        let descriptor = object.get_own_property_descriptor(scope, name)?;
        if descriptor.is_undefined() {
            return Some(false);
        }
        let descriptor = v8::Local::<v8::Object>::try_from(descriptor).ok()?;
        let enumerable = v8::String::new(scope, "enumerable")?;
        if !descriptor.get(scope, enumerable.into())?.is_true() {
            return Some(false);
        }
        // All WebIDL key types require ToString. An enumerable symbol throws
        // before its getter runs; a non-enumerable one never reaches this step.
        if name.is_symbol() {
            name.to_string(scope)?;
        }
        Some(true)
    })
}

pub fn get(value: JSVal, key: JSVal) -> Result<JSVal, ()> {
    checked(|scope| {
        let object = v8::Local::<v8::Object>::try_from(jsval_to_v8(scope, value)?).ok()?;
        let property = object.get(scope, jsval_to_v8(scope, key)?)?;
        Some(v8_to_jsval(scope, property))
    })
}

#[cfg(test)]
mod tests {
    use std::ptr::null_mut;

    use super::*;
    use crate::v8_glue::{create_dom_global, evaluate_script_value, take_pending_exception};

    fn values(source: &str) -> Result<Vec<i32>, ()> {
        let object = evaluate_script_value(source).unwrap();
        let mut result = Vec::new();
        for key in own_keys(object)? {
            if enumerable(object, key)? {
                result.push(get(object, key)?.to_int32());
            }
        }
        Ok(result)
    }

    #[test]
    fn snapshots_names_but_checks_each_descriptor_after_prior_getters() {
        create_dom_global(null_mut(), null_mut(), null_mut());
        let source = r#"Object.defineProperties({
            __proto__: { inherited: 0 },
            get first() {
                delete this.removed;
                this.added = 5;
                Object.defineProperty(this, 'hidden', {enumerable: true});
                return 3;
            },
            removed: 0, 10: 2, 2: 1
        }, {
            hidden: {value: 4, configurable: true},
            [Symbol()]: {get() {throw 42}}
        })"#;
        assert_eq!(values(source).unwrap(), [1, 2, 3, 4]);
    }

    #[test]
    fn rejects_enumerable_symbols_before_get_and_preserves_trap_exceptions() {
        create_dom_global(null_mut(), null_mut(), null_mut());
        assert!(values("({get [Symbol()]() {throw 42}})").is_err());
        assert!(take_pending_exception().unwrap().is_object());
        for source in [
            "new Proxy({}, {ownKeys() {throw 42}})",
            "new Proxy({x: 1}, {getOwnPropertyDescriptor() {throw 42}})",
            "({get x() {throw 42}, get y() {throw 43}})",
        ] {
            assert!(values(source).is_err());
            assert_eq!(take_pending_exception().unwrap().to_int32(), 42);
        }
    }
}
