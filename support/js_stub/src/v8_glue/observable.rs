/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! ObservableArray<CSSStyleSheet>. The private dense array supplies ordinary
//! Array indexing and enumeration. Servo validates edits before they take effect.

use super::{
    array_index, in_caller_scope, object_handle, object_local, realm_function, reflect_set,
    store_object, thread_js_context, with_scope,
};
use crate::context::JSContext;
use crate::jsapi::{JSObject, JSVal};
use rusty_v8 as v8;

pub enum Edit {
    Set(usize, *mut JSObject),
    Truncate(usize),
}

type Apply = fn(&mut JSContext, *mut JSObject, Edit) -> bool;
struct StylesheetHook {
    apply: Apply,
    handler: v8::Global<v8::Object>,
    owner: v8::Global<v8::Private>,
}

pub fn new(owner: *mut JSObject, items: &[*mut JSObject], apply: Apply) -> JSVal {
    with_scope(|scope| {
        let context = scope.get_current_context();
        let hook = context.get_slot::<StylesheetHook>().unwrap_or_else(|| {
            let handler = v8::Object::new(scope);
            handler
                .set_prototype(scope, v8::null(scope).into())
                .unwrap();
            for (name, function) in [
                ("set", v8::Function::new(scope, set)),
                ("defineProperty", v8::Function::new(scope, define)),
                ("deleteProperty", v8::Function::new(scope, delete)),
                ("preventExtensions", v8::Function::new(scope, reject)),
            ] {
                let key = v8::String::new(scope, name).unwrap();
                handler
                    .set(scope, key.into(), function.unwrap().into())
                    .unwrap();
            }
            let hook = std::rc::Rc::new(StylesheetHook {
                apply,
                handler: v8::Global::new(scope, handler),
                owner: v8::Global::new(scope, v8::Private::new(scope, None)),
            });
            context.set_slot(hook.clone());
            hook
        });
        let values: Vec<_> = items
            .iter()
            .map(|&item| object_local(scope, item).unwrap().into())
            .collect();
        let array = v8::Array::new_with_elements(scope, &values);
        let key = v8::Local::new(scope, &hook.owner);
        array
            .set_private(scope, key, object_local(scope, owner).unwrap().into())
            .unwrap();
        let handler = v8::Local::new(scope, &hook.handler);
        let proxy = v8::Proxy::new(scope, array.into(), handler).unwrap();
        JSVal::from_object(store_object(scope, proxy.into()))
    })
}

pub fn replace(proxy: JSVal, items: &[*mut JSObject]) {
    with_scope(|scope| {
        let proxy =
            v8::Local::<v8::Proxy>::try_from(object_local(scope, proxy.to_object()).unwrap())
                .unwrap();
        let array = v8::Local::<v8::Array>::try_from(proxy.get_target(scope)).unwrap();
        for (i, &item) in items.iter().enumerate() {
            let key = v8::String::new(scope, &i.to_string()).unwrap();
            array
                .create_data_property(scope, key.into(), object_local(scope, item).unwrap().into())
                .unwrap();
        }
        truncate(scope, array, items.len() as u32);
    });
}

fn truncate(scope: &v8::PinScope, array: v8::Local<v8::Array>, len: u32) {
    if len < array.length() {
        let key = v8::String::new(scope, "length").unwrap();
        array
            .set(
                scope,
                key.into(),
                v8::Integer::new_from_unsigned(scope, len).into(),
            )
            .unwrap();
    }
}

fn reject(_: &mut v8::PinScope, _: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
    rv.set_bool(false);
}

fn set(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
    let array = v8::Local::<v8::Array>::try_from(args.get(0)).unwrap();
    let key = args.get(1);
    if array_index(scope, key).is_some()
        || key.strict_equals(v8::String::new(scope, "length").unwrap().into())
    {
        write(scope, &args, array, args.get(2), &mut rv);
    } else if let Some(result) = reflect_set(scope, array.into(), key, args.get(2), args.get(3)) {
        rv.set(result);
    }
}

fn define(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
    let key = args.get(1);
    let length = key.strict_equals(v8::String::new(scope, "length").unwrap().into());
    if !length && array_index(scope, key).is_none() {
        if let Some(result) = realm_function(scope, |r| r.reflect_define)
            .and_then(|f| f.call(scope, args.get(0), &[args.get(0), key, args.get(2)]))
        {
            rv.set(result);
        }
        return;
    }
    let desc = args.get(2).to_object(scope).unwrap();
    let field = |name| {
        let name = v8::String::new(scope, name)?;
        desc.has_own_property(scope, name.into())?
            .then(|| desc.get(scope, name.into()))?
    };
    if field("get").is_some()
        || field("set").is_some()
        || field("writable").is_some_and(|v| v.is_false())
        || ["configurable", "enumerable"]
            .iter()
            .any(|name| field(name).is_some_and(|v| v.is_true() == length))
    {
        rv.set_bool(false);
        return;
    }
    if let Some(value) = field("value") {
        let array = v8::Local::<v8::Array>::try_from(args.get(0)).unwrap();
        write(scope, &args, array, value, &mut rv);
    } else {
        rv.set_bool(true);
    }
}

fn delete(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
    let array = v8::Local::<v8::Array>::try_from(args.get(0)).unwrap();
    if let Some(index) = array_index(scope, args.get(1)) {
        if array.length().checked_sub(1) != Some(index) {
            rv.set_bool(false);
        } else if apply(scope, array, Edit::Truncate(index as usize)) {
            truncate(scope, array, index);
            rv.set_bool(true);
        }
    } else {
        rv.set_bool(array.delete(scope, args.get(1)).unwrap_or(false));
    }
}

fn write(
    scope: &mut v8::PinScope,
    args: &v8::FunctionCallbackArguments,
    array: v8::Local<v8::Array>,
    value: v8::Local<v8::Value>,
    rv: &mut v8::ReturnValue,
) {
    if let Some(index) = array_index(scope, args.get(1)) {
        if index > array.length() {
            rv.set_bool(false);
            return;
        }
        let Some(item) = v8::Local::<v8::Object>::try_from(value)
            .ok()
            .and_then(|obj| object_handle(scope, obj))
        else {
            let message = v8::String::new(scope, "Expected a CSSStyleSheet").unwrap();
            let error = v8::Exception::type_error(scope, message);
            scope.throw_exception(error);
            return;
        };
        if apply(scope, array, Edit::Set(index as usize, item)) {
            let key = v8::Local::<v8::Name>::try_from(args.get(1)).unwrap();
            rv.set_bool(
                array
                    .create_data_property(scope, key, value)
                    .unwrap_or(false),
            );
        }
    } else {
        let Some(n) = value.number_value(scope) else {
            return;
        };
        let len = n as u32;
        if n != f64::from(len) {
            let message = v8::String::new(scope, "Invalid array length").unwrap();
            let error = v8::Exception::range_error(scope, message);
            scope.throw_exception(error);
        } else if len >= array.length() {
            rv.set_bool(len == array.length());
        } else if apply(scope, array, Edit::Truncate(len as usize)) {
            truncate(scope, array, len);
            rv.set_bool(true);
        }
    }
}

fn apply(scope: &mut v8::PinScope, array: v8::Local<v8::Array>, edit: Edit) -> bool {
    let hook = scope
        .get_current_context()
        .get_slot::<StylesheetHook>()
        .unwrap();
    let key = v8::Local::new(scope, &hook.owner);
    let owner = array
        .get_private(scope, key)
        .unwrap()
        .to_object(scope)
        .unwrap();
    let owner = object_handle(scope, owner).unwrap();
    let mut cx = thread_js_context().unwrap();
    let ok = in_caller_scope(scope, || (hook.apply)(&mut cx, owner, edit));
    if !ok {
        crate::bindings_bridge::throw_pending(scope);
    }
    ok
}
