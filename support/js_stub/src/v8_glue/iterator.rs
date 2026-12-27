/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Iterator operations for WebIDL and streams. Synchronous results can use
//! the callback slot; stream results have to survive until promise delivery.

use rusty_v8 as v8;

use super::{set_pending_exception, with_scope};
use crate::bindings_bridge::{jsval_to_v8, v8_to_jsval};
use crate::context::JSContext;
use crate::conversions::ToJSValConvertible;
use crate::jsapi::{HandleValueArray, JSObject, JSVal, MutableHandleValue};

fn result_object<'s>(
    scope: &v8::PinScope<'s, '_>,
    fields: [(&str, v8::Local<'s, v8::Value>); 2],
) -> v8::Local<'s, v8::Object> {
    let object = v8::Object::new(scope);
    for (name, field) in fields {
        let key = v8::String::new(scope, name).unwrap();
        object.create_data_property(scope, key.into(), field).unwrap();
    }
    object
}

fn write(cx: &mut JSContext, item: &dyn ToJSValConvertible, out: &mut JSVal) {
    // SAFETY: out is live and exclusively borrowed for this conversion.
    item.safe_to_jsval(cx, unsafe { MutableHandleValue::from_raw(&raw mut *out) });
}

/// Page callbacks consume their arguments synchronously. Only native callbacks
/// still require a JSVal array. WebIDL forEach discards the callback result.
pub fn for_each(
    cx: &mut JSContext,
    this: JSVal,
    fun: JSVal,
    args: [&dyn ToJSValConvertible; 3],
) -> bool {
    let obj = fun.to_object();
    if super::FUNCTION_NATIVES.with_borrow(|map| map.contains_key(&(obj as usize))) {
        let mut values = [JSVal::undefined(); 3];
        for (out, item) in values.iter_mut().zip(args) {
            write(cx, item, out);
        }
        let args = HandleValueArray {
            length_: values.len(),
            elements_: values.as_ptr(),
        };
        return super::call_function(std::ptr::null_mut(), this, fun, args, std::ptr::null_mut());
    }
    super::call_page_function(
        this,
        obj,
        &args,
        |scope, &item| super::local_result(scope, |out| write(cx, item, out)),
        std::ptr::null_mut(),
    )
}

/// Only for synchronous WebIDL next() returns. The result owns the pair;
/// neither needs an identity handle after V8 takes the callback return.
pub fn webidl_result(
    cx: &mut JSContext,
    done: bool,
    key: Option<&dyn ToJSValConvertible>,
    value: &dyn ToJSValConvertible,
) -> *mut JSObject {
    with_scope(|scope| {
        let mut value =
            super::local_result(scope, |out| write(cx, value, out)).expect("rooted iterator value");
        if let Some(key) = key {
            let key =
                super::local_result(scope, |out| write(cx, key, out)).expect("rooted iterator key");
            value = v8::Array::new_with_elements(scope, &[key, value]).into();
        }
        // Preserve the field order of the previous WebIDL dictionaries.
        let done = v8::Boolean::new(scope, done).into();
        let object = result_object(scope, [("done", done), ("value", value)]);
        super::store_return_object(scope, object)
    })
}

/// Read the intrinsic from this realm without consulting the page's globals.
pub fn async_prototype() -> *mut JSObject {
    with_scope(|scope| {
        let template = v8::ObjectTemplate::new(scope);
        let key = v8::String::new(scope, "prototype").unwrap();
        template.set_intrinsic_data_property(
            key.into(),
            v8::Intrinsic::AsyncIteratorPrototype,
            v8::PropertyAttribute::NONE,
        );
        let holder = template.new_instance(scope).unwrap();
        let proto = holder.get(scope, key.into()).unwrap();
        v8_to_jsval(scope, proto).to_object()
    })
}

pub fn result(value: JSVal, done: bool) -> JSVal {
    with_scope(|scope| {
        let chunk = jsval_to_v8(scope, value).expect("rooted iterator result");
        let done = v8::Boolean::new(scope, done).into();
        let object = result_object(scope, [("value", chunk), ("done", done)]);
        v8_to_jsval(scope, object.into())
    })
}

fn checked<R>(message: &str, operation: impl FnOnce(&v8::PinScope) -> Option<R>) -> Result<R, ()> {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let result = operation(scope);
        if let Some(exception) = scope.exception() {
            set_pending_exception(v8_to_jsval(scope, exception));
            return Err(());
        }
        result.ok_or_else(|| {
            let message = v8::String::new(scope, message).unwrap();
            set_pending_exception(v8_to_jsval(
                scope,
                v8::Exception::type_error(scope, message),
            ));
        })
    })
}

fn callable(value: v8::Local<v8::Value>) -> Option<v8::Local<v8::Object>> {
    let object = v8::Local::<v8::Object>::try_from(value).ok()?;
    object.is_callable().then_some(object)
}

pub(super) fn get_v<'s>(
    scope: &v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
    key: v8::Local<'s, v8::Name>,
) -> Option<v8::Local<'s, v8::Value>> {
    let object = value.to_object(scope)?;
    if value.is_object() {
        return object.get(scope, key.into());
    }

    // GetV boxes primitives for lookup, but a strict accessor must receive
    // the primitive itself. V8's get_with_receiver accepts only objects.
    let mut holder = object;
    loop {
        if holder.is_proxy() {
            return holder.get_with_receiver(scope, key.into(), object);
        }
        let descriptor = holder.get_own_property_descriptor(scope, key.into())?;
        if !descriptor.is_undefined() {
            let descriptor = v8::Local::<v8::Object>::try_from(descriptor).ok()?;
            let data = v8::String::new(scope, "value")?;
            if descriptor.has_own_property(scope, data.into())? {
                return descriptor.get(scope, data.into());
            }
            let getter = descriptor.get(scope, v8::String::new(scope, "get")?.into())?;
            if getter.is_undefined() {
                return Some(getter);
            }
            return callable(getter)?.call_as_function(scope, value, &[]);
        }
        let prototype = holder.get_prototype(scope)?;
        if prototype.is_null() {
            return Some(v8::undefined(scope).into());
        }
        holder = v8::Local::<v8::Object>::try_from(prototype).ok()?;
    }
}

/// GetIterator(value, async), leaving async-from-sync adaptation to the caller.
pub fn acquire(value: JSVal) -> Result<(JSVal, JSVal, bool), ()> {
    checked("Expected an iterable with an iterator object", |scope| {
        let value = jsval_to_v8(scope, value)?;
        let mut method = get_v(scope, value, v8::Symbol::get_async_iterator(scope).into())?;
        let is_sync = method.is_null_or_undefined();
        if is_sync {
            method = get_v(scope, value, v8::Symbol::get_iterator(scope).into())?;
        }
        let iterator = callable(method)?.call_as_function(scope, value, &[])?;
        let object = v8::Local::<v8::Object>::try_from(iterator).ok()?;
        // GetIteratorFromMethod caches next but doesn't call or validate it yet.
        let next = object.get(scope, v8::String::new(scope, "next")?.into())?;
        Some((
            v8_to_jsval(scope, iterator),
            v8_to_jsval(scope, next),
            is_sync,
        ))
    })
}

pub fn next(iterator: JSVal, next: JSVal) -> Result<JSVal, ()> {
    checked("Iterator next is not callable", |scope| {
        let method = callable(jsval_to_v8(scope, next)?)?;
        let result = method.call_as_function(scope, jsval_to_v8(scope, iterator)?, &[])?;
        Some(v8_to_jsval(scope, result))
    })
}

pub fn close(iterator: JSVal, reason: JSVal) -> Result<Option<JSVal>, ()> {
    checked("Iterator return is not callable", |scope| {
        let iterator = v8::Local::<v8::Object>::try_from(jsval_to_v8(scope, iterator)?).ok()?;
        let method = iterator.get(scope, v8::String::new(scope, "return")?.into())?;
        if method.is_null_or_undefined() {
            return Some(None);
        }
        let reason = jsval_to_v8(scope, reason)?;
        let result = callable(method)?.call_as_function(scope, iterator.into(), &[reason])?;
        Some(Some(v8_to_jsval(scope, result)))
    })
}

pub fn unpack(result: JSVal, read_done_value: bool) -> Result<(bool, JSVal), ()> {
    checked("Expected an iterator result object", |scope| {
        let object = v8::Local::<v8::Object>::try_from(jsval_to_v8(scope, result)?).ok()?;
        let done = object
            .get(scope, v8::String::new(scope, "done")?.into())?
            .boolean_value(scope);
        if done && !read_done_value {
            return Some((true, JSVal::undefined()));
        }
        let value = object.get(scope, v8::String::new(scope, "value")?.into())?;
        Some((done, v8_to_jsval(scope, value)))
    })
}

pub fn require_object(value: JSVal) -> Result<(), ()> {
    checked("Expected an iterator result object", |_| {
        value.is_object().then_some(())
    })
}

#[cfg(test)]
mod tests {
    use std::ptr::null_mut;

    use super::*;
    use crate::v8_glue::{create_dom_global, evaluate_script_value, take_pending_exception};

    #[test]
    fn prefers_async_caches_next_and_forwards_cancel_reason() {
        create_dom_global(null_mut(), null_mut(), null_mut());
        let source = evaluate_script_value(
            r#"({
            get [Symbol.iterator]() { throw 1 },
            [Symbol.asyncIterator]() { return this },
            count: 0,
            get next() {
                delete this.next;
                return function() { return {value: ++this.count} };
            },
            return(reason) { return this.count + reason }
        })"#,
        )
        .unwrap();
        let (iterator, method, sync) = acquire(source).unwrap();
        assert!(!sync);
        for n in 1..=2 {
            let (done, value) = unpack(next(iterator, method).unwrap(), false).unwrap();
            assert!(!done);
            assert_eq!(value.to_int32(), n);
        }
        let reason = evaluate_script_value("40").unwrap();
        let result = close(iterator, reason).unwrap().unwrap();
        assert_eq!(result.to_int32(), 42);
        assert!(require_object(result).is_err());
        assert!(take_pending_exception().unwrap().is_object());
    }

    #[test]
    fn primitive_getter_and_method_receive_the_unboxed_value() {
        create_dom_global(null_mut(), null_mut(), null_mut());
        let source = evaluate_script_value(
            r#"'use strict';
            Object.defineProperty(Number.prototype, Symbol.asyncIterator, {
                configurable: true,
                get() {
                    delete Number.prototype[Symbol.asyncIterator];
                    if (this !== 42) throw 1;
                    return function() {
                        if (this !== 42) throw 2;
                        return {next() { throw 3 }};
                    };
                }
            });
            42"#,
        )
        .unwrap();
        let (iterator, method, sync) = acquire(source).unwrap();
        assert!(!sync);
        assert!(next(iterator, method).is_err());
        assert_eq!(take_pending_exception().unwrap().to_int32(), 3);
    }

    #[test]
    fn primitive_sync_fallback_and_done_value_access() {
        create_dom_global(null_mut(), null_mut(), null_mut());
        let (iterator, method, sync) = acquire(evaluate_script_value("'a'").unwrap()).unwrap();
        assert!(sync);
        assert!(!unpack(next(iterator, method).unwrap(), true).unwrap().0);
        assert!(unpack(next(iterator, method).unwrap(), true).unwrap().0);
        assert!(close(iterator, JSVal::undefined()).unwrap().is_none());

        let result = evaluate_script_value("({done: 'yes', get value() { throw 42 }})").unwrap();
        let (done, value) = unpack(result, false).unwrap();
        assert!(done && value.is_undefined());
        assert!(unpack(result, true).is_err());
        assert_eq!(take_pending_exception().unwrap().to_int32(), 42);
    }

    #[test]
    fn rejects_non_callable_async_without_fallback_and_defers_next_validation() {
        create_dom_global(null_mut(), null_mut(), null_mut());
        let source = evaluate_script_value(
            "({[Symbol.asyncIterator]: 0, get [Symbol.iterator]() {throw 1}})",
        )
        .unwrap();
        assert!(acquire(source).is_err());
        assert!(take_pending_exception().unwrap().is_object());
        let source = evaluate_script_value("({[Symbol.iterator]() {return {next: 0}}})").unwrap();
        let (iterator, method, _) = acquire(source).unwrap();
        assert!(next(iterator, method).is_err());
        assert!(take_pending_exception().unwrap().is_object());
    }
}
