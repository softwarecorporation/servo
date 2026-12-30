/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native indexed collections preserve FileList serialization and the V8
//! undetectable bit on document.all, both of which a Proxy would hide.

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
    let cache = if handler.traps.call.is_some() {
        &proxies.all
    } else {
        &proxies.indexed
    };
    let template = cache.get_or_init(|| {
        let template = v8::ObjectTemplate::new(scope);
        assert!(template.set_internal_field_count(2));
        if handler.traps.call.is_some() {
            template.set_call_as_function_handler(call, None);
            template.set_named_property_handler(
                v8::NamedPropertyHandlerConfiguration::new()
                    .flags(
                        v8::PropertyHandlerFlags::NON_MASKING
                            | v8::PropertyHandlerFlags::ONLY_INTERCEPT_STRINGS,
                    )
                    .getter(named_get)
                    .query(named_query)
                    .deleter(reject_named_change)
                    .definer(
                        |scope: &mut v8::PinScope,
                         key: v8::Local<v8::Name>,
                         _: &v8::PropertyDescriptor,
                         args: v8::PropertyCallbackArguments,
                         rv: v8::ReturnValue<v8::Boolean>| {
                            reject_named_change(scope, key, args, rv)
                        },
                    )
                    .enumerator(names),
            );
            unsafe extern "C" {
                fn rv8_mark_undetectable(template: *const v8::ObjectTemplate);
            }
            // SAFETY: the template is live and no instances have been created yet.
            unsafe { rv8_mark_undetectable(&*template) };
        }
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
    fields(args.holder())
}

fn fields(holder: v8::Local<v8::Object>) -> (*mut jsapi::JSObject, &'static ProxyTraps) {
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

fn call(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
    use crate::bindings_bridge::{dummy_cx, finish_native, v8_to_jsval};
    // V8 supplies the callable object as This even for Reflect.apply.
    let holder = args.this();
    if holder.boolean_value(scope) || holder.internal_field_count() != 2 {
        return;
    }
    let (handle, traps) = fields(holder);
    let Some(item) = traps.call else { return };
    in_caller_scope(scope, || {
        let mut vp = [
            jsapi::JSVal::undefined(),
            jsapi::JSVal::from_object(handle),
            v8_to_jsval(scope, args.get(0)),
        ];
        let argv = jsapi::JSJitMethodCallArgs {
            _base: vp.as_mut_ptr(),
            argc_: u32::from(args.length() != 0),
        };
        let this = super::get_reserved_slot(handle, 0).to_private();
        // SAFETY: the reflected collection and argument slots live through item().
        let ok = unsafe {
            item(
                dummy_cx(),
                jsapi::Handle::from_raw(&raw const handle),
                this,
                &argv,
            )
        };
        finish_native(scope, ok, &vp, &mut rv);
    });
}

fn named_get(
    scope: &mut v8::PinScope,
    key: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue,
) -> v8::Intercepted {
    let (handle, traps) = binding(&args);
    let Some(id) = super::property_id(scope, key.into()) else {
        return v8::Intercepted::kNo;
    };
    let Some(desc) = in_caller_scope(scope, || binding_descriptor(scope, handle, traps, id)) else {
        return v8::Intercepted::kNo;
    };
    if let Some(value) = jsval_to_v8(scope, desc.value()) {
        rv.set(value);
    }
    v8::Intercepted::kYes
}

fn named_supported(
    scope: &mut v8::PinScope,
    key: v8::Local<v8::Name>,
    args: &v8::PropertyCallbackArguments,
) -> bool {
    let (handle, traps) = binding(args);
    let Some(id) = super::property_id(scope, key.into()) else {
        return false;
    };
    in_caller_scope(scope, || binding_has(scope, traps, handle, id)) == Some(true)
}

fn reject_named_change(
    scope: &mut v8::PinScope,
    key: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    if !named_supported(scope, key, &args) {
        return v8::Intercepted::kNo;
    }
    rv.set_bool(false);
    v8::Intercepted::kYes
}

fn named_query(
    scope: &mut v8::PinScope,
    key: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Integer>,
) -> v8::Intercepted {
    if !named_supported(scope, key, &args) {
        return v8::Intercepted::kNo;
    }
    rv.set_int32(
        (v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_ENUM).as_u32() as i32,
    );
    v8::Intercepted::kYes
}

fn names(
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
        .filter(|id| id.is_string())
        .filter_map(|id| jsval_to_v8(scope, jsapi::JSVal::from_string(id.to_string())))
        .collect();
    rv.set(v8::Array::new_with_elements(scope, &keys));
}

fn get(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue,
) -> v8::Intercepted {
    let (handle, traps) = binding(&args);
    let id = jsapi::jsid::from_int(index as i32);
    let mut desc = jsapi::PropertyDescriptor::default();
    super::with_return_slot(&raw mut desc.value_, || {
        let found = in_caller_scope(scope, || {
            super::fill_binding_descriptor(scope, handle, traps, id, &mut desc)
        });
        if found.is_none() {
            return v8::Intercepted::kNo;
        }
        if let Some(value) = crate::bindings_bridge::callback_value(scope, desc.value()) {
            rv.set(value);
        }
        v8::Intercepted::kYes
    })
}

fn supported_binding(
    scope: &mut v8::PinScope,
    index: u32,
    args: &v8::PropertyCallbackArguments,
) -> Option<&'static ProxyTraps> {
    let (handle, traps) = binding(args);
    in_caller_scope(scope, || {
        binding_has(scope, traps, handle, jsapi::jsid::from_int(index as i32))
    })?
    .then_some(traps)
}

fn query(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Integer>,
) -> v8::Intercepted {
    let Some(traps) = supported_binding(scope, index, &args) else {
        return v8::Intercepted::kNo;
    };
    rv.set_int32(if traps.indexed == Some(true) {
        0
    } else {
        v8::PropertyAttribute::READ_ONLY.as_u32() as i32
    });
    v8::Intercepted::kYes
}

fn delete(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    rv.set_bool(supported_binding(scope, index, &args).is_none());
    v8::Intercepted::kYes
}

// V8 otherwise creates an ordinary element for a missing index, shadowing
// a future item if the collection grows.
fn set(
    scope: &mut v8::PinScope,
    index: u32,
    value: v8::Local<v8::Value>,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    let (handle, traps) = binding(&args);
    let id = jsapi::jsid::from_int(index as i32);
    rv.set_bool(
        traps.indexed == Some(true)
            && in_caller_scope(scope, || {
                super::binding_set(scope, traps, handle, id, value)
            }) == Some(true),
    );
    v8::Intercepted::kYes
}

fn define(
    scope: &mut v8::PinScope,
    index: u32,
    desc: &v8::PropertyDescriptor,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    // An indexed setter accepts only data descriptors and ignores their flags.
    if desc.has_value() {
        return set(scope, index, desc.value(), args, rv);
    }
    if desc.has_writable() {
        return set(scope, index, v8::undefined(scope).into(), args, rv);
    }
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
