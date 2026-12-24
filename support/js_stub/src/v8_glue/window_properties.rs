/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{WindowInterfaces, in_caller_scope, store_object, with_scope};
use crate::{bindings_bridge::jsval_to_v8, jsapi};
use rusty_v8 as v8;
use std::rc::Rc;

pub enum Key<'a> {
    Name(&'a str),
    Frame(u32),
    HasFrame(u32),
}

type Lookup = fn(&mut crate::realms::CurrentRealm, Key<'_>) -> Option<jsapi::JSVal>;

// Definitions and deletions must fail even for the existing Symbol.toStringTag.
pub(super) fn install_names(template: v8::Local<v8::ObjectTemplate>) {
    template.set_named_property_handler(
        v8::NamedPropertyHandlerConfiguration::new()
            .getter(named)
            .setter(set_name)
            .definer(
                |scope: &mut v8::PinScope,
                 _: v8::Local<v8::Name>,
                 _: &v8::PropertyDescriptor,
                 args: v8::PropertyCallbackArguments,
                 rv: v8::ReturnValue<v8::Boolean>| reject(scope, args, rv),
            )
            .deleter(
                |scope: &mut v8::PinScope,
                 _: v8::Local<v8::Name>,
                 args: v8::PropertyCallbackArguments,
                 rv: v8::ReturnValue<v8::Boolean>| reject(scope, args, rv),
            ),
    );
    template.set_indexed_property_handler(
        v8::IndexedPropertyHandlerConfiguration::new()
            .getter(numeric_name)
            .setter(
                |scope: &mut v8::PinScope,
                 index: u32,
                 value: v8::Local<v8::Value>,
                 args: v8::PropertyCallbackArguments,
                 rv: v8::ReturnValue<v8::Boolean>| {
                    let key = v8::Integer::new_from_unsigned(scope, index)
                        .to_string(scope)
                        .unwrap();
                    set_name(scope, key.into(), value, args, rv)
                },
            )
            .definer(
                |scope: &mut v8::PinScope,
                 _: u32,
                 _: &v8::PropertyDescriptor,
                 args: v8::PropertyCallbackArguments,
                 rv: v8::ReturnValue<v8::Boolean>| reject(scope, args, rv),
            )
            .deleter(
                |scope: &mut v8::PinScope,
                 _: u32,
                 args: v8::PropertyCallbackArguments,
                 rv: v8::ReturnValue<v8::Boolean>| reject(scope, args, rv),
            ),
    );
}

fn set_name(
    scope: &mut v8::PinScope,
    key: v8::Local<v8::Name>,
    _: v8::Local<v8::Value>,
    args: v8::PropertyCallbackArguments,
    rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    // OrdinarySet can call an inherited setter without defining an own
    // property. Let V8 invoke it in its original realm with the real receiver.
    let mut object = args.holder();
    while let Some(parent) = object
        .get_prototype(scope)
        .and_then(|p| p.try_cast::<v8::Object>().ok())
    {
        object = parent;
        if let Some(desc) = object
            .get_own_property_descriptor(scope, key)
            .and_then(|d| d.try_cast::<v8::Object>().ok())
        {
            let setter = v8::String::new(scope, "set").unwrap();
            if desc.has_own_property(scope, setter.into()) == Some(true) {
                return v8::Intercepted::kNo;
            }
            break;
        }
    }
    reject(scope, args, rv)
}

fn reject(
    scope: &mut v8::PinScope,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    if !is_window(scope, args.holder()) {
        return v8::Intercepted::kNo;
    }
    rv.set_bool(false);
    v8::Intercepted::kYes
}

fn reject_index_write(
    scope: &mut v8::PinScope,
    _: u32,
    _: v8::Local<v8::Value>,
    args: v8::PropertyCallbackArguments,
    rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    reject(scope, args, rv)
}

pub(super) fn install_frames(template: v8::Local<v8::ObjectTemplate>) {
    template.set_indexed_property_handler(
        v8::IndexedPropertyHandlerConfiguration::new()
            .getter(indexed)
            .query(
                |scope: &mut v8::PinScope,
                 index: u32,
                 args: v8::PropertyCallbackArguments,
                 mut rv: v8::ReturnValue<v8::Integer>| {
                    if lookup(scope, args.holder(), Key::HasFrame(index)).is_none() {
                        return v8::Intercepted::kNo;
                    }
                    rv.set_int32(v8::PropertyAttribute::READ_ONLY.as_u32() as i32);
                    v8::Intercepted::kYes
                },
            )
            .setter(reject_index_write)
            .definer(
                |scope: &mut v8::PinScope,
                 _: u32,
                 _: &v8::PropertyDescriptor,
                 args: v8::PropertyCallbackArguments,
                 rv: v8::ReturnValue<v8::Boolean>| reject(scope, args, rv),
            )
            .deleter(
                |scope: &mut v8::PinScope,
                 index: u32,
                 args: v8::PropertyCallbackArguments,
                 mut rv: v8::ReturnValue<v8::Boolean>| {
                    if !is_window(scope, args.holder()) {
                        return v8::Intercepted::kNo;
                    }
                    rv.set_bool(lookup(scope, args.holder(), Key::HasFrame(index)).is_none());
                    v8::Intercepted::kYes
                },
            ),
    );
}

fn is_window(scope: &mut v8::PinScope, holder: v8::Local<v8::Object>) -> bool {
    holder
        .get_creation_context(scope)
        .is_some_and(|context| context.get_slot::<Lookup>().is_some())
}

fn accessible_context<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    holder: v8::Local<v8::Object>,
) -> Option<v8::Local<'s, v8::Context>> {
    let context = holder.get_creation_context(scope)?;
    let caller = scope.get_current_context();
    if context != caller && context.get_security_token(scope) != caller.get_security_token(scope) {
        return None;
    }
    Some(context)
}

fn lookup<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    holder: v8::Local<v8::Object>,
    key: Key<'_>,
) -> Option<v8::Local<'s, v8::Value>> {
    let context = accessible_context(scope, holder)?;
    let window = context.get_slot::<WindowInterfaces>()?;
    let get = context.get_slot::<Lookup>()?;
    let value = in_caller_scope(scope, || {
        let global = window.global as *mut jsapi::JSObject;
        let _realm = (global != super::current_global_object())
            .then(|| crate::realm::AutoRealm::new((), global));
        get(&mut crate::realms::CurrentRealm::assert(()), key)
    })?;
    jsval_to_v8(scope, value)
}

fn named(
    scope: &mut v8::PinScope,
    key: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue,
) -> v8::Intercepted {
    if key.is_symbol() {
        return v8::Intercepted::kNo;
    }
    let parent = args
        .holder()
        .get_prototype(scope)
        .unwrap()
        .cast::<v8::Object>();
    if parent.has(scope, key.into()) != Some(false) {
        return v8::Intercepted::kNo;
    }
    let mut buffer = [std::mem::MaybeUninit::uninit(); 128];
    let name = key
        .cast::<v8::String>()
        .to_rust_cow_lossy(scope, &mut buffer);
    if let Some(value) = lookup(scope, args.holder(), Key::Name(&name)) {
        rv.set(value);
        return v8::Intercepted::kYes;
    }
    v8::Intercepted::kNo
}

fn indexed(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue,
) -> v8::Intercepted {
    if let Some(value) = lookup(scope, args.holder(), Key::Frame(index)) {
        rv.set(value);
        return v8::Intercepted::kYes;
    }
    v8::Intercepted::kNo
}

fn numeric_name(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue,
) -> v8::Intercepted {
    let parent = args
        .holder()
        .get_prototype(scope)
        .unwrap()
        .cast::<v8::Object>();
    if parent.has_index(scope, index) != Some(false) {
        return v8::Intercepted::kNo;
    }
    if let Some(value) = lookup(scope, args.holder(), Key::Name(&index.to_string())) {
        rv.set(value);
        return v8::Intercepted::kYes;
    }
    v8::Intercepted::kNo
}

fn prototype(
    scope: &v8::PinScope,
    depth: usize,
    proto: *mut jsapi::JSObject,
) -> *mut jsapi::JSObject {
    let mut object = scope.get_current_context().global(scope);
    for _ in 0..depth {
        object = object.get_prototype(scope).unwrap().cast::<v8::Object>();
    }
    let handle = store_object(scope, object);
    super::OBJECT_MAP
        .with_borrow_mut(|map| map.get_mut(&(handle as usize)).unwrap().prototype = proto);
    handle
}

pub fn worker_prototype(
    class: &'static jsapi::JSClass,
    proto: *mut jsapi::JSObject,
) -> *mut jsapi::JSObject {
    // The global is immutable. Populate its V8-created prototype and connect
    // that ordinary object to the worker's generated WebIDL parent.
    let handle = with_scope(|scope| prototype(scope, 1, proto));
    super::object_classes()
        .lock()
        .unwrap()
        .insert(handle as usize, std::ptr::from_ref(class) as usize);
    super::set_prototype(handle, proto)
}

pub fn interface_prototype(
    class: &'static jsapi::JSClass,
    proto: *mut jsapi::JSObject,
    window: bool,
) -> *mut jsapi::JSObject {
    let handle = with_scope(|scope| {
        let handle = prototype(scope, if window { 1 } else { 3 }, proto);
        if window {
            set_tag(scope, handle, "Window");
        }
        handle
    });
    super::object_classes()
        .lock()
        .unwrap()
        .insert(handle as usize, std::ptr::from_ref(class) as usize);
    handle
}

fn set_tag(scope: &v8::PinScope, handle: *mut jsapi::JSObject, tag_name: &str) {
    let target = crate::bindings_bridge::object_local(scope, handle).unwrap();
    let tag = v8::Symbol::get_to_string_tag(scope);
    let name = v8::String::new(scope, tag_name).unwrap();
    target
        .define_own_property(
            scope,
            tag.into(),
            name.into(),
            v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_ENUM,
        )
        .unwrap();
}

pub fn create(proto: *mut jsapi::JSObject, get: Lookup) -> *mut jsapi::JSObject {
    with_scope(|scope| {
        let context = scope.get_current_context();
        let handle = prototype(scope, 2, proto);
        set_tag(scope, handle, "WindowProperties");
        context.set_slot(Rc::new(get));
        handle
    })
}
