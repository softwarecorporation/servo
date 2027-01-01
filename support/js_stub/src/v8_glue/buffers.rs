/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{isolate_ready, object_handle, object_value, store_object, with_scope};
use crate::jsapi::{JSObject, Type};
use crate::typedarray::{ArrayBuffer, ArrayBufferView};
use rusty_v8 as v8;
use std::ptr;

fn allocate<'s>(
    scope: &v8::PinScope<'s, '_>,
    len: usize,
) -> Option<v8::Local<'s, v8::ArrayBuffer>> {
    if len > v8::ArrayBuffer::MAX_BYTE_LENGTH {
        return None;
    }
    v8::ArrayBuffer::maybe_new(scope, len)
}

fn copy_bytes<'s>(
    scope: &v8::PinScope<'s, '_>,
    bytes: &[u8],
) -> Option<v8::Local<'s, v8::ArrayBuffer>> {
    let buffer = allocate(scope, bytes.len())?;
    for (cell, &byte) in buffer.get_backing_store().iter().zip(bytes) {
        cell.set(byte);
    }
    Some(buffer)
}

pub fn new_array_buffer(len: usize) -> *mut JSObject {
    with_scope(|scope| Some(store_object(scope, allocate(scope, len)?.into()))).unwrap_or_default()
}

pub fn new_array_buffer_with_bytes(bytes: &[u8]) -> *mut JSObject {
    with_scope(|scope| Some(store_object(scope, copy_bytes(scope, bytes)?.into())))
        .unwrap_or_default()
}

/// # Safety
/// A non-null `data` must point to `len` readable bytes until this call returns.
pub(crate) unsafe fn new_array_buffer_with_contents(len: usize, data: *const u8) -> *mut JSObject {
    if data.is_null() || len == 0 {
        return new_array_buffer(len);
    }
    if len > v8::ArrayBuffer::MAX_BYTE_LENGTH || len > isize::MAX as usize {
        return ptr::null_mut();
    }
    // SAFETY: The JSAPI caller supplies len readable bytes for a non-null pointer.
    new_array_buffer_with_bytes(unsafe { std::slice::from_raw_parts(data, len) })
}

fn buffer<'s>(
    scope: &v8::PinScope<'s, '_>,
    obj: *mut JSObject,
) -> Option<v8::Local<'s, v8::ArrayBuffer>> {
    v8::Local::<v8::ArrayBuffer>::try_from(object_value(scope, obj)?).ok()
}

pub fn array_buffer_len(obj: *mut JSObject) -> usize {
    with_scope(|scope| buffer(scope, obj).map_or(0, |b| b.byte_length()))
}

pub fn is_array_buffer(obj: *mut JSObject) -> bool {
    isolate_ready() && with_scope(|scope| buffer(scope, obj).is_some())
}

pub fn is_detached_array_buffer(obj: *mut JSObject) -> bool {
    isolate_ready() && with_scope(|scope| buffer(scope, obj).is_some_and(|b| b.was_detached()))
}

pub fn detach_array_buffer(obj: *mut JSObject) -> bool {
    with_scope(|scope| {
        buffer(scope, obj)
            .is_some_and(|b| b.is_detachable() && !b.is_immutable() && b.detach(None) == Some(true))
    })
}

pub fn clone_array_buffer(
    obj: *mut JSObject,
    byte_offset: usize,
    byte_length: usize,
) -> *mut JSObject {
    with_scope(|scope| {
        let source = buffer(scope, obj)?;
        let end = byte_offset.checked_add(byte_length)?;
        if source.was_detached()
            || source.is_resizable_by_user_javascript()
            || end > source.byte_length()
        {
            return None;
        }
        let target = allocate(scope, byte_length)?;
        let store = source.get_backing_store();
        for (dst, src) in target
            .get_backing_store()
            .iter()
            .zip(store.get(byte_offset..end)?)
        {
            dst.set(src.get());
        }
        Some(store_object(scope, target.into()))
    })
    .unwrap_or_default()
}

fn new_view(
    scope: &v8::PinScope,
    buffer: v8::Local<v8::ArrayBuffer>,
    offset: usize,
    len: i64,
    ty: Type,
) -> Option<*mut JSObject> {
    let size = ty.byte_size()?;
    if buffer.was_detached() || buffer.is_resizable_by_user_javascript() || offset % size != 0 {
        return None;
    }
    let remaining = buffer.byte_length().checked_sub(offset)?;
    let count = match len {
        -1 if remaining % size == 0 => remaining / size,
        _ => usize::try_from(len).ok()?,
    };
    if count > remaining / size || count > v8::TypedArray::MAX_BYTE_LENGTH / size {
        return None;
    }
    let view: v8::Local<v8::Object> = match ty {
        Type::Int8 => v8::Int8Array::new(scope, buffer, offset, count)?.into(),
        Type::Uint8 => v8::Uint8Array::new(scope, buffer, offset, count)?.into(),
        Type::Uint8Clamped => v8::Uint8ClampedArray::new(scope, buffer, offset, count)?.into(),
        Type::Int16 => v8::Int16Array::new(scope, buffer, offset, count)?.into(),
        Type::Uint16 => v8::Uint16Array::new(scope, buffer, offset, count)?.into(),
        Type::Int32 => v8::Int32Array::new(scope, buffer, offset, count)?.into(),
        Type::Uint32 => v8::Uint32Array::new(scope, buffer, offset, count)?.into(),
        // SAFETY: Float16Array is an Object, but v8 158 lacks its From upcast.
        Type::Float16 => unsafe {
            v8::Local::cast_unchecked(v8::Float16Array::new(scope, buffer, offset, count)?)
        },
        Type::Float32 => v8::Float32Array::new(scope, buffer, offset, count)?.into(),
        Type::Float64 => v8::Float64Array::new(scope, buffer, offset, count)?.into(),
        Type::BigInt64 => v8::BigInt64Array::new(scope, buffer, offset, count)?.into(),
        Type::BigUint64 => v8::BigUint64Array::new(scope, buffer, offset, count)?.into(),
        _ => return None,
    };
    Some(store_object(scope, view))
}

pub fn new_typed_array_with_buffer(
    obj: *mut JSObject,
    offset: usize,
    len: i64,
    ty: Type,
) -> *mut JSObject {
    with_scope(|scope| new_view(scope, buffer(scope, obj)?, offset, len, ty)).unwrap_or_default()
}

pub fn new_typed_array_from_bytes(bytes: &[u8], ty: Type) -> *mut JSObject {
    with_scope(|scope| new_view(scope, copy_bytes(scope, bytes)?, 0, -1, ty)).unwrap_or_default()
}

pub fn new_data_view(obj: *mut JSObject, offset: usize, len: usize) -> *mut JSObject {
    with_scope(|scope| {
        let buffer = buffer(scope, obj)?;
        if buffer.was_detached()
            || buffer.is_resizable_by_user_javascript()
            || offset.checked_add(len)? > buffer.byte_length()
        {
            return None;
        }
        Some(store_object(
            scope,
            v8::DataView::new(scope, buffer, offset, len).into(),
        ))
    })
    .unwrap_or_default()
}

fn view<'s>(
    scope: &v8::PinScope<'s, '_>,
    obj: *mut JSObject,
) -> Option<v8::Local<'s, v8::ArrayBufferView>> {
    v8::Local::<v8::ArrayBufferView>::try_from(object_value(scope, obj)?).ok()
}

pub fn is_array_buffer_view(obj: *mut JSObject) -> bool {
    isolate_ready() && with_scope(|scope| view(scope, obj).is_some())
}

pub fn is_typed_array(obj: *mut JSObject) -> bool {
    isolate_ready()
        && with_scope(|scope| object_value(scope, obj).is_some_and(|v| v.is_typed_array()))
}

pub fn array_view_buffer(obj: *mut JSObject) -> *mut JSObject {
    with_scope(|scope| {
        let buffer = view(scope, obj)?.buffer(scope)?;
        // V8 also returns shared buffers here. JS_GetArrayBufferViewBuffer only
        // advertises unshared storage, so never hand it a shared handle.
        if buffer.is_shared_array_buffer() {
            return None;
        }
        Some(
            object_handle(scope, buffer.into())
                .unwrap_or_else(|| store_object(scope, buffer.into())),
        )
    })
    .unwrap_or_default()
}

pub fn array_view_byte_length(obj: *mut JSObject) -> usize {
    with_scope(|scope| view(scope, obj).map_or(0, |v| v.byte_length()))
}

pub fn array_view_byte_offset(obj: *mut JSObject) -> usize {
    with_scope(|scope| view(scope, obj).map_or(0, |v| v.byte_offset()))
}

pub fn array_view_type(obj: *mut JSObject) -> Type {
    with_scope(|scope| {
        let Some(v) = view(scope, obj) else {
            return Type::MaxTypedArrayViewType;
        };
        if v.is_int8_array() {
            Type::Int8
        } else if v.is_uint8_array() {
            Type::Uint8
        } else if v.is_uint8_clamped_array() {
            Type::Uint8Clamped
        } else if v.is_int16_array() {
            Type::Int16
        } else if v.is_uint16_array() {
            Type::Uint16
        } else if v.is_int32_array() {
            Type::Int32
        } else if v.is_uint32_array() {
            Type::Uint32
        } else if v.is_float16_array() {
            Type::Float16
        } else if v.is_float32_array() {
            Type::Float32
        } else if v.is_float64_array() {
            Type::Float64
        } else if v.is_big_int64_array() {
            Type::BigInt64
        } else if v.is_big_uint64_array() {
            Type::BigUint64
        } else {
            Type::MaxTypedArrayViewType
        }
    })
}

pub fn typed_array_length(obj: *mut JSObject) -> usize {
    with_scope(|scope| {
        let array = v8::Local::<v8::TypedArray>::try_from(object_value(scope, obj)?).ok()?;
        Some(array.length())
    })
    .unwrap_or_default()
}

pub fn array_view_bytes(obj: *mut JSObject) -> Vec<u8> {
    if is_array_buffer_view(obj) {
        ArrayBufferView::from_webidl(obj)
            .map(|v| v.into_bytes())
            .unwrap_or_default()
    } else if is_array_buffer(obj) {
        ArrayBuffer::from_webidl(obj)
            .map(|b| b.into_bytes())
            .unwrap_or_default()
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{jsapi, v8_glue};

    #[test]
    fn offset_views_alias_until_detached_but_clones_are_independent() {
        let page = v8_glue::create_dom_global(ptr::null_mut(), &jsapi::ProxyClass, ptr::null_mut());
        let buf = new_array_buffer_with_bytes(&[0, 1, 2, 3, 4, 5]);
        let words = new_typed_array_with_buffer(buf, 2, -1, Type::Uint16);
        let bytes = new_typed_array_with_buffer(buf, 3, 2, Type::Uint8);
        assert_eq!(array_view_buffer(words), buf);
        assert_eq!(array_view_byte_offset(words), 2);
        assert_eq!(array_view_byte_length(words), 4);
        assert_eq!(typed_array_length(words), 2);
        assert!(array_view_type(words) == Type::Uint16);
        let copy = clone_array_buffer(buf, 3, 2);
        assert!(v8_glue::set_property(
            page,
            "bytes",
            jsapi::JSVal::from_object(bytes)
        ));
        assert!(v8_glue::evaluate_script("bytes[0] = 99"));
        assert_eq!(array_view_bytes(words), [2, 99, 4, 5]);
        assert_eq!(array_view_bytes(copy), [3, 4]);
        assert!(detach_array_buffer(buf));
        assert!(is_detached_array_buffer(buf));
        assert_eq!(array_buffer_len(buf), 0);
        assert_eq!(array_view_byte_offset(words), 0);
        assert_eq!(typed_array_length(words), 0);
        assert_eq!(
            v8_glue::evaluate_to_string("bytes.length").as_deref(),
            Some("0")
        );
        assert!(array_view_bytes(words).is_empty());
        assert!(clone_array_buffer(buf, 0, 0).is_null());
        assert!(new_typed_array_with_buffer(buf, 0, 0, Type::Uint8).is_null());
        assert_eq!(array_view_bytes(copy), [3, 4]);
    }

    #[test]
    fn rejects_misaligned_overflowing_and_shared_ranges() {
        v8_glue::create_dom_global(ptr::null_mut(), &jsapi::ProxyClass, ptr::null_mut());
        let buf = new_array_buffer(5);
        for (offset, len) in [(1, 1), (2, -1), (4, 1), (6, 0), (0, i64::MAX), (0, -2)] {
            assert!(new_typed_array_with_buffer(buf, offset, len, Type::Uint16).is_null());
        }
        assert!(clone_array_buffer(buf, 1, usize::MAX).is_null());
        let data = new_data_view(buf, 1, 4);
        assert!(is_array_buffer_view(data) && !is_typed_array(data));
        assert_eq!(array_view_bytes(data), [0; 4]);
        let (shared, shared_view) = with_scope(|scope| {
            let shared = v8::SharedArrayBuffer::new(scope, 8).unwrap();
            let view = v8::Uint8Array::new_with_shared_buffer(scope, shared, 0, 8).unwrap();
            (
                store_object(scope, shared.into()),
                store_object(scope, view.into()),
            )
        });
        assert!(array_view_buffer(shared_view).is_null());
        assert!(array_view_bytes(shared_view).is_empty());
        assert!(!is_array_buffer(shared));
        assert!(!detach_array_buffer(shared));
        assert!(new_typed_array_with_buffer(shared, 0, -1, Type::Uint8).is_null());
    }
}
