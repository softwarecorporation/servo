/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Read-only indexed collections need no named traps. A native V8 object also
//! lets the serializer ask Servo about FileList instead of rejecting a Proxy.

use super::{
    DomProxies, DomProxyHandler, binding_descriptor, binding_has, binding_keys, in_caller_scope,
    store_object,
};
use crate::{bindings_bridge::jsval_to_v8, glue::ProxyTraps, jsapi};
use rusty_v8 as v8;

pub(super) fn create(
    scope: &v8::PinScope,
    proxies: &DomProxies,
    handler: &'static DomProxyHandler,
) -> *mut jsapi::JSObject {
    let template = proxies.indexed.get_or_init(|| {
        let template = v8::ObjectTemplate::new(scope);
        assert!(template.set_internal_field_count(2));
        template.set_indexed_property_handler(
            v8::IndexedPropertyHandlerConfiguration::new()
                .getter(get)
                .setter(set)
                .query(query)
                .deleter(delete)
                .definer(define)
                .enumerator(enumerate),
        );
        v8::Global::new(scope, template)
    });
    let object = v8::Local::new(scope, template)
        .new_instance(scope)
        .expect("create indexed DOM object");
    let handle = store_object(scope, object);
    object.set_aligned_pointer_in_internal_field(0, handle.cast(), 0);
    object.set_aligned_pointer_in_internal_field(1, std::ptr::from_ref(handler).cast(), 0);
    handle
}

fn binding(args: &v8::PropertyCallbackArguments) -> (*mut jsapi::JSObject, &'static ProxyTraps) {
    let holder = args.holder();
    // SAFETY: Only create installs these interceptors. It initializes both
    // aligned fields before exposing the holder, even for inherited reads.
    unsafe {
        let handle = holder.get_aligned_pointer_from_internal_field(0, 0);
        let handler = holder.get_aligned_pointer_from_internal_field(1, 0);
        (
            handle.cast_mut().cast(),
            &(*handler.cast::<DomProxyHandler>()).traps,
        )
    }
}

fn get(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue,
) -> v8::Intercepted {
    let (handle, traps) = binding(&args);
    let id = jsapi::jsid::from_int(index as i32);
    let desc = in_caller_scope(scope, || binding_descriptor(scope, handle, traps, id));
    let Some(desc) = desc else {
        return v8::Intercepted::kNo;
    };
    if let Some(value) = jsval_to_v8(scope, desc.value()) {
        rv.set(value);
    }
    v8::Intercepted::kYes
}

fn supported(scope: &mut v8::PinScope, index: u32, args: &v8::PropertyCallbackArguments) -> bool {
    let (handle, traps) = binding(args);
    in_caller_scope(scope, || {
        binding_has(scope, traps, handle, jsapi::jsid::from_int(index as i32))
    }) == Some(true)
}

fn query(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Integer>,
) -> v8::Intercepted {
    if !supported(scope, index, &args) {
        return v8::Intercepted::kNo;
    }
    rv.set_int32(v8::PropertyAttribute::READ_ONLY.as_u32() as i32);
    v8::Intercepted::kYes
}

fn delete(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    rv.set_bool(!supported(scope, index, &args));
    v8::Intercepted::kYes
}

// V8 otherwise creates an ordinary element for a missing index, shadowing
// a future item if the collection grows.
fn set(
    _: &mut v8::PinScope,
    _: u32,
    _: v8::Local<v8::Value>,
    _: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    rv.set_bool(false);
    v8::Intercepted::kYes
}

fn define(
    _: &mut v8::PinScope,
    _: u32,
    _: &v8::PropertyDescriptor,
    _: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    rv.set_bool(false);
    v8::Intercepted::kYes
}

fn enumerate(
    scope: &mut v8::PinScope,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Array>,
) {
    let (handle, traps) = binding(&args);
    let Some(ids) = in_caller_scope(scope, || binding_keys(scope, handle, traps)) else {
        return;
    };
    let keys: Vec<_> = ids
        .into_iter()
        .filter(|id| id.is_int())
        .map(|id| v8::Integer::new_from_unsigned(scope, id.to_int() as u32).into())
        .collect();
    rv.set(v8::Array::new_with_elements(scope, &keys));
}
