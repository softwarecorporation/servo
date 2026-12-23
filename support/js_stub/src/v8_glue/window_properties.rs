/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{WindowInterfaces, in_caller_scope, lookup_object, store_object, with_scope};
use crate::{bindings_bridge::jsval_to_v8, jsapi};
use rusty_v8 as v8;
use std::rc::Rc;

pub enum Key {
    Name(String),
    Frame(u32),
    HasFrame(u32),
}

type Lookup = fn(&mut crate::realms::CurrentRealm, Key) -> Option<jsapi::JSVal>;

// V8's immutable global chain is separate from the WebIDL prototypes. Forward
// misses to the live chain so script-defined properties can shadow DOM names.
pub(super) fn install_names(template: v8::Local<v8::ObjectTemplate>) {
    template.set_named_property_handler(
        v8::NamedPropertyHandlerConfiguration::new()
            .flags(v8::PropertyHandlerFlags::NON_MASKING)
            .getter(
                |scope: &mut v8::PinScope,
                 key: v8::Local<v8::Name>,
                 args: v8::PropertyCallbackArguments,
                 rv: v8::ReturnValue| {
                    forward(scope, args.holder(), key.into(), rv)
                },
            )
            .query(
                |scope: &mut v8::PinScope,
                 key: v8::Local<v8::Name>,
                 args: v8::PropertyCallbackArguments,
                 mut rv: v8::ReturnValue<v8::Integer>| {
                    let Some((proto, _)) = window_chain(scope, args.holder()) else {
                        return v8::Intercepted::kNo;
                    };
                    if proto.has(scope, key.into()) != Some(true) {
                        return v8::Intercepted::kNo;
                    }
                    rv.set_int32(v8::PropertyAttribute::DONT_ENUM.as_u32() as i32);
                    v8::Intercepted::kYes
                },
            ),
    );
    template.set_indexed_property_handler(
        v8::IndexedPropertyHandlerConfiguration::new()
            .flags(v8::PropertyHandlerFlags::NON_MASKING)
            .getter(
                |scope: &mut v8::PinScope,
                 index: u32,
                 args: v8::PropertyCallbackArguments,
                 rv: v8::ReturnValue| {
                    let key = v8::Integer::new_from_unsigned(scope, index);
                    forward(scope, args.holder(), key.into(), rv)
                },
            ),
    );
}

fn window_chain<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    holder: v8::Local<v8::Object>,
) -> Option<(v8::Local<'s, v8::Object>, v8::Local<'s, v8::Object>)> {
    let context = accessible_context(scope, holder)?;
    let window = context.get_slot::<WindowInterfaces>()?;
    let proto = super::get_prototype(window.global as *mut jsapi::JSObject);
    Some((
        crate::bindings_bridge::object_local(scope, proto)?,
        context.global(scope),
    ))
}

fn forward(
    scope: &mut v8::PinScope,
    holder: v8::Local<v8::Object>,
    key: v8::Local<v8::Value>,
    mut rv: v8::ReturnValue,
) -> v8::Intercepted {
    let Some((proto, global)) = window_chain(scope, holder) else {
        return v8::Intercepted::kNo;
    };
    let Some(value) = proto.get_with_receiver(scope, key, global) else {
        return v8::Intercepted::kYes;
    };
    if value.is_undefined() && proto.has(scope, key) != Some(true) {
        return v8::Intercepted::kNo;
    }
    rv.set(value);
    v8::Intercepted::kYes
}

fn install_dom_names(template: v8::Local<v8::ObjectTemplate>) {
    template.set_named_property_handler(
        v8::NamedPropertyHandlerConfiguration::new()
            .flags(v8::PropertyHandlerFlags::NON_MASKING)
            .getter(named),
    );
    template.set_indexed_property_handler(
        v8::IndexedPropertyHandlerConfiguration::new()
            .flags(v8::PropertyHandlerFlags::NON_MASKING)
            .getter(numeric_name),
    );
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
            .setter(
                |scope: &mut v8::PinScope,
                 _: u32,
                 _: v8::Local<v8::Value>,
                 args: v8::PropertyCallbackArguments,
                 mut rv: v8::ReturnValue<v8::Boolean>| {
                    if !is_window(scope, args.holder()) {
                        return v8::Intercepted::kNo;
                    }
                    rv.set_bool(false);
                    v8::Intercepted::kYes
                },
            )
            .definer(
                |scope: &mut v8::PinScope,
                 _: u32,
                 _: &v8::PropertyDescriptor,
                 args: v8::PropertyCallbackArguments,
                 mut rv: v8::ReturnValue<v8::Boolean>| {
                    if !is_window(scope, args.holder()) {
                        return v8::Intercepted::kNo;
                    }
                    rv.set_bool(false);
                    v8::Intercepted::kYes
                },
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
    key: Key,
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
    let key = Key::Name(key.to_rust_string_lossy(scope));
    if let Some(value) = lookup(scope, args.holder(), key) {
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

fn reject(_: &mut v8::PinScope, _: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
    rv.set_bool(false);
}

fn same_prototype(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let target = args.get(0).cast::<v8::Object>();
    rv.set_bool(target.get_prototype(scope) == Some(args.get(1)));
}

fn numeric_name(
    scope: &mut v8::PinScope,
    index: u32,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue,
) -> v8::Intercepted {
    if let Some(value) = lookup(scope, args.holder(), Key::Name(index.to_string())) {
        rv.set(value);
        return v8::Intercepted::kYes;
    }
    v8::Intercepted::kNo
}

pub fn create(proto: *mut jsapi::JSObject, get: Lookup) -> *mut jsapi::JSObject {
    with_scope(|scope| {
        let context = scope.get_current_context();
        context.set_slot(Rc::new(get));
        let template = v8::ObjectTemplate::new(scope);
        install_dom_names(template);
        let target = template.new_instance(scope).unwrap();
        let parent = v8::Local::new(scope, lookup_object(proto).unwrap());
        target.set_prototype(scope, parent.into()).unwrap();
        let tag = v8::Symbol::get_to_string_tag(scope);
        let name = v8::String::new(scope, "WindowProperties").unwrap();
        target
            .define_own_property(
                scope,
                tag.into(),
                name.into(),
                v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_ENUM,
            )
            .unwrap();
        let traps = v8::Object::new(scope);
        traps.set_prototype(scope, v8::null(scope).into()).unwrap();
        let deny = v8::Function::new(scope, reject).unwrap();
        for name in ["defineProperty", "deleteProperty", "preventExtensions"] {
            let key = v8::String::new(scope, name).unwrap();
            traps.set(scope, key.into(), deny.into()).unwrap();
        }
        let key = v8::String::new(scope, "setPrototypeOf").unwrap();
        let check = v8::Function::new(scope, same_prototype).unwrap();
        traps.set(scope, key.into(), check.into()).unwrap();
        let proxy = v8::Proxy::new(scope, target, traps).unwrap();
        let handle = store_object(scope, proxy.into());
        super::OBJECT_MAP
            .with_borrow_mut(|map| map.get_mut(&(handle as usize)).unwrap().prototype = proto);
        handle
    })
}
