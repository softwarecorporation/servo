/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{ArrayBufferU8, ArrayBufferViewU8, HeapArrayBufferView, HeapUint8Array, TypedArray};
use crate::jsapi::JSObject;
use crate::v8_glue::{object_value, store_return_object, with_scope};
use rusty_v8 as v8;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU8, Ordering};

pub(super) fn new_clamped(len: usize, bytes: Option<&[u8]>) -> Result<*mut JSObject, ()> {
    with_scope(|scope| {
        let buffer = v8::ArrayBuffer::new(scope, len);
        if let Some(bytes) = bytes {
            for (cell, &byte) in buffer.get_backing_store().iter().zip(bytes) {
                cell.set(byte);
            }
        }
        let view = v8::Uint8ClampedArray::new(scope, buffer, 0, len)?;
        Some(crate::v8_glue::store_object(scope, view.into()))
    })
    .ok_or(())
}

pub(super) fn clamped_length(object: *mut JSObject) -> Option<usize> {
    with_scope(|scope| {
        let view =
            v8::Local::<v8::Uint8ClampedArray>::try_from(object_value(scope, object)?).ok()?;
        let store = view.get_backing_store()?;
        (!store.is_shared() && !store.is_resizable_by_user_javascript()).then(|| view.byte_length())
    })
}

impl<O> TypedArray<super::ClampedU8, O> {
    pub fn snapshot(&self) -> Vec<u8> {
        source(self.object, true, false, true).unwrap_or_default()
    }

    /// Copy only the requested rows, relative to the view, without exposing the store.
    pub fn copy_rows<'a>(
        &self,
        start: usize,
        stride: usize,
        rows: impl Iterator<Item = &'a mut [u8]>,
    ) -> Option<()> {
        with_scope(|scope| {
            let view =
                v8::Local::<v8::Uint8ClampedArray>::try_from(object_value(scope, self.object)?)
                    .ok()?;
            let store = view.get_backing_store()?;
            if store.is_shared() || store.is_resizable_by_user_javascript() {
                return None;
            }
            let offset = view.byte_offset();
            let bytes = store.get(offset..offset.checked_add(view.byte_length())?)?;
            for (i, row) in rows.enumerate() {
                let pos = start.checked_add(i.checked_mul(stride)?)?;
                let src = bytes.get(pos..)?.get(..row.len())?;
                for (out, cell) in row.iter_mut().zip(src) {
                    *out = cell.get();
                }
            }
            Some(())
        })
    }
}

impl HeapUint8Array {
    pub fn from_bytes(data: Vec<u8>) -> Self {
        let object = with_scope(|scope| {
            let buffer = v8::ArrayBuffer::new(scope, data.len());
            for (cell, &byte) in buffer.get_backing_store().iter().zip(&data) {
                cell.set(byte);
            }
            let view = v8::Uint8Array::new(scope, buffer, 0, data.len()).unwrap();
            store_return_object(scope, view.into())
        });
        Self {
            object,
            data,
            _phantom: PhantomData,
        }
    }
}

fn source(object: *mut JSObject, is_view: bool, allow_shared: bool, copy: bool) -> Option<Vec<u8>> {
    with_scope(|scope| {
        let value = object_value(scope, object)?;
        let (store, offset, len) = if is_view {
            let view = v8::Local::<v8::ArrayBufferView>::try_from(value).ok()?;
            (
                view.get_backing_store()?,
                view.byte_offset(),
                view.byte_length(),
            )
        } else if let Ok(buffer) = v8::Local::<v8::ArrayBuffer>::try_from(value) {
            (buffer.get_backing_store(), 0, buffer.byte_length())
        } else {
            let buffer = v8::Local::<v8::SharedArrayBuffer>::try_from(value).ok()?;
            (buffer.get_backing_store(), 0, buffer.byte_length())
        };
        if (!allow_shared && store.is_shared()) || store.is_resizable_by_user_javascript() {
            return None;
        }
        let end = offset.checked_add(len)?;
        if end > store.byte_length() {
            return None;
        }
        if !copy || len == 0 {
            return Some(Vec::new());
        }
        if store.is_shared() {
            let start = store.data()?.cast::<u8>().as_ptr();
            Some(
                (offset..end)
                    .map(|i| {
                        // SAFETY: the retained, fixed store covers this entire byte range.
                        unsafe { AtomicU8::from_ptr(start.add(i)) }.load(Ordering::Relaxed)
                    })
                    .collect(),
            )
        } else {
            Some(store[offset..end].iter().map(|cell| cell.get()).collect())
        }
    })
}

macro_rules! buffer_source {
    ($kind:ty, $view:expr) => {
        impl<O> TypedArray<$kind, O> {
            pub fn from_webidl(object: *mut JSObject) -> Result<Self, ()> {
                let data = source(object, $view, false, true).ok_or(())?;
                Ok(Self {
                    object,
                    data,
                    _phantom: PhantomData,
                })
            }

            pub fn from_allow_shared(object: *mut JSObject) -> Result<Self, ()> {
                let data = source(object, $view, true, false).ok_or(())?;
                Ok(Self {
                    object,
                    data,
                    _phantom: PhantomData,
                })
            }

            pub fn snapshot(&self) -> Vec<u8> {
                source(self.object, $view, true, true).unwrap_or_default()
            }

            pub(crate) fn into_bytes(self) -> Vec<u8> {
                self.data
            }
        }
    };
}

buffer_source!(ArrayBufferViewU8, true);
buffer_source!(ArrayBufferU8, false);

impl TypedArray<ArrayBufferViewU8> {
    /// Write the modified snapshot to the original view and return that same
    /// object without taking a second copy of its bytes.
    pub fn commit_view_bytes(&mut self) -> Result<HeapArrayBufferView, ()> {
        with_scope(|scope| {
            let view =
                v8::Local::<v8::ArrayBufferView>::try_from(object_value(scope, self.object)?).ok()?;
            let store = view.get_backing_store()?;
            if store.is_shared() || store.is_resizable_by_user_javascript() {
                return None;
            }
            let buffer = view.buffer(scope)?;
            if buffer.was_detached() || buffer.is_immutable() || view.byte_length() != self.data.len()
            {
                return None;
            }
            let start = view.byte_offset();
            let end = start.checked_add(self.data.len())?;
            for (cell, &byte) in store.get(start..end)?.iter().zip(&self.data) {
                cell.set(byte);
            }
            Some(HeapArrayBufferView {
                object: self.object,
                data: std::mem::take(&mut self.data),
                _phantom: PhantomData,
            })
        })
        .ok_or(())
    }
}

/// A fixed-size WebIDL [AllowShared] Uint8Array. Retain the store, not a
/// mutable slice: a second view or another agent can alias these bytes.
pub struct AllowSharedUint8Array {
    store: v8::SharedRef<v8::BackingStore>,
    offset: usize,
    length: usize,
}

// The shared pointer owns native storage and contains no V8 heap handles.
unsafe impl crate::gc::Traceable for AllowSharedUint8Array {}

impl AllowSharedUint8Array {
    pub fn from(object: *mut JSObject) -> Result<Self, ()> {
        with_scope(|scope| {
            let view = v8::Local::<v8::Uint8Array>::try_from(object_value(scope, object)?).ok()?;
            let store = view.get_backing_store()?;
            if store.is_resizable_by_user_javascript()
                || (!store.is_shared() && view.buffer(scope)?.is_immutable())
            {
                return None;
            }
            let offset = view.byte_offset();
            let length = view.byte_length();
            (offset.checked_add(length)? <= store.byte_length()).then_some(Self {
                store,
                offset,
                length,
            })
        })
        .ok_or(())
    }

    pub fn len(&self) -> usize {
        self.length
    }

    pub fn write_prefix(&self, bytes: &[u8]) {
        assert!(bytes.len() <= self.length);
        if bytes.is_empty() {
            return;
        }
        if self.store.is_shared() {
            let start = self.store.data().unwrap().cast::<u8>().as_ptr();
            for (i, &byte) in bytes.iter().enumerate() {
                // SAFETY: the checked fixed view stays in the retained store.
                // Atomic byte writes need no alignment beyond one byte.
                unsafe { AtomicU8::from_ptr(start.add(self.offset + i)) }
                    .store(byte, Ordering::Relaxed);
            }
        } else {
            for (cell, &byte) in self.store[self.offset..].iter().zip(bytes) {
                cell.set(byte);
            }
        }
    }
}
