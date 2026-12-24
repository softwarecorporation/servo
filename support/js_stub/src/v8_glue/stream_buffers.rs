/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{object_value, store_object, with_scope};
use crate::jsapi::JSObject;
use rusty_v8 as v8;

pub(super) fn owned_buffer<'s>(
    scope: &v8::PinScope<'s, '_>,
    bytes: Vec<u8>,
) -> v8::Local<'s, v8::ArrayBuffer> {
    if bytes.is_empty() {
        return v8::ArrayBuffer::new(scope, 0);
    }
    let store = v8::ArrayBuffer::new_backing_store_from_vec(bytes).make_shared();
    v8::ArrayBuffer::with_backing_store(scope, &store)
}

pub fn native_chunk(bytes: Vec<u8>) -> *mut JSObject {
    with_scope(|scope| store_object(scope, owned_buffer(scope, bytes).into()))
}

pub enum QueuingStrategy {
    Count,
    ByteLength,
}

pub fn size_function(strategy: QueuingStrategy) -> *mut JSObject {
    fn count(_: &mut v8::PinScope, _: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
        rv.set_int32(1);
    }

    fn byte_length(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, mut rv: v8::ReturnValue) {
        let key = v8::String::new(scope, "byteLength").unwrap();
        if let Some(value) = super::iterator::get_v(scope, args.get(0), key.into()) {
            rv.set(value);
        }
    }

    with_scope(|scope| {
        let function = match strategy {
            QueuingStrategy::Count => v8::Function::builder(count).length(0),
            QueuingStrategy::ByteLength => v8::Function::builder(byte_length).length(1),
        }
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .build(scope)
        .expect("create queuing strategy function");
        function.set_name(v8::String::new(scope, "size").unwrap());
        store_object(scope, function.into())
    })
}

pub fn append_chunk(value: crate::jsapi::JSVal, bytes: &mut Vec<u8>) -> Option<()> {
    with_scope(|scope| {
        let value = crate::bindings_bridge::jsval_to_v8(scope, value)?;
        let view = v8::Local::<v8::Uint8Array>::try_from(value).ok()?;
        let len = view.byte_length();
        bytes.try_reserve(len).ok()?;
        if view.copy_contents_uninit(&mut bytes.spare_capacity_mut()[..len]) != len {
            return None;
        }
        // SAFETY: V8 initialized exactly len bytes in the reserved tail.
        unsafe { bytes.set_len(bytes.len() + len) };
        Some(())
    })
}

fn fixed<'s>(
    scope: &v8::PinScope<'s, '_>,
    object: *mut JSObject,
) -> Option<v8::Local<'s, v8::ArrayBuffer>> {
    let buffer = v8::Local::<v8::ArrayBuffer>::try_from(object_value(scope, object)?).ok()?;
    (!buffer.was_detached() && !buffer.is_resizable_by_user_javascript()).then_some(buffer)
}

pub fn transferable(object: *mut JSObject) -> bool {
    with_scope(|scope| fixed(scope, object).is_some_and(|b| b.is_detachable() && !b.is_immutable()))
}

pub fn transfer(object: *mut JSObject) -> Option<*mut JSObject> {
    with_scope(|scope| {
        let buffer = fixed(scope, object)?;
        if !buffer.is_detachable() || buffer.is_immutable() {
            return None;
        }
        // Retain the allocation until the receiving realm owns it, without copying the bytes.
        let store = buffer.get_backing_store();
        if buffer.detach(None) != Some(true) {
            return None;
        }
        let result = v8::ArrayBuffer::with_backing_store(scope, &store);
        Some(store_object(scope, result.into()))
    })
}

pub fn copy(
    to: *mut JSObject,
    start: usize,
    from: *mut JSObject,
    offset: usize,
    len: usize,
) -> bool {
    with_scope(|scope| {
        let dest = fixed(scope, to)?;
        let source = fixed(scope, from)?;
        if dest == source || dest.is_immutable() {
            return None;
        }
        let dest = dest.get_backing_store();
        let source = source.get_backing_store();
        let output = dest.get(start..start.checked_add(len)?)?;
        let input = source.get(offset..offset.checked_add(len)?)?;
        for (out, byte) in output.iter().zip(input) {
            out.set(byte.get());
        }
        Some(())
    })
    .is_some()
}
