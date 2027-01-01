/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! V8 owns the object graph. Servo owns the platform objects and their IPC storage.

use crate::bindings_bridge::{jsval_to_v8, v8_to_jsval};
use crate::jsapi::{JSObject, JSVal};
use crate::v8_glue::{object_handle, object_value, set_pending_exception, with_scope};
use rusty_v8::{self as v8, ValueDeserializerHelper, ValueSerializerHelper};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

pub trait HostWriter {
    fn can_transfer(&self, object: *mut JSObject) -> bool;
    fn transfer(&mut self, object: *mut JSObject) -> Option<(u32, u64)>;
    fn serialize(&mut self, object: *mut JSObject) -> Option<(u32, u32, u32)>;
}

pub trait HostReader {
    fn receive(&mut self, tag: u32, extra_data: u64) -> Option<*mut JSObject>;
    fn deserialize(&mut self, tag: u32, namespace: u32, index: u32) -> Option<*mut JSObject>;
}

struct Writer<'a> {
    host: RefCell<&'a mut dyn HostWriter>,
    transferred: &'a HashMap<*mut JSObject, u32>,
    records: &'a RefCell<Vec<(u32, u32, u32)>>,
    clone_error: &'a Cell<bool>,
}

impl Writer<'_> {
    fn reject(&self, scope: &mut v8::PinScope) {
        self.clone_error.set(true);
        scope.throw_exception(v8::undefined(scope).into());
    }
}

impl v8::ValueSerializerImpl for Writer<'_> {
    fn throw_data_clone_error<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        _: v8::Local<'s, v8::String>,
    ) {
        self.reject(scope);
    }

    fn has_custom_host_object(&self, _: &v8::Isolate) -> bool {
        true
    }

    fn is_host_object<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<'s, v8::Object>,
    ) -> Option<bool> {
        // Indexed V8 objects still use Servo's proxy class for native unwrapping.
        Some(object_handle(scope, object).is_some_and(|handle| {
            crate::rust::is_dom_object(handle)
                || !crate::v8_glue::get_proxy_handler_extra(handle).is_null()
        }))
    }

    fn write_host_object<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<'s, v8::Object>,
        out: &dyn ValueSerializerHelper,
    ) -> Option<bool> {
        let handle = object_handle(scope, object)?;
        if let Some(&id) = self.transferred.get(&handle) {
            out.write_uint32(id);
        } else if let Some((tag, namespace, index)) = self.host.borrow_mut().serialize(handle) {
            let mut records = self.records.borrow_mut();
            out.write_uint32(u32::try_from(self.transferred.len() + records.len()).ok()?);
            records.push((tag, namespace, index));
        } else {
            self.reject(scope);
            return None;
        }
        Some(true)
    }

    fn get_shared_array_buffer_id<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        _: v8::Local<'s, v8::SharedArrayBuffer>,
    ) -> Option<u32> {
        self.reject(scope);
        None
    }
}

/// Only synchronous structuredClone can retain a non-Send backing store.
/// Dedicated workers move owned bytes. IPC and storage remain self-contained.
pub enum Destination {
    Stored,
    NativeReturn(Vec<v8::SharedRef<v8::BackingStore>>),
    Worker(Vec<Vec<u8>>),
}

/// Serialize getters before transferring anything. The graph holds transfer IDs.
pub fn write(
    value: JSVal,
    transfers: &[*mut JSObject],
    host: &mut impl HostWriter,
    destination: &mut Destination,
) -> Option<Vec<u8>> {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let context = scope.get_current_context();
        let value = jsval_to_v8(scope, value)?;
        let mut ids = HashMap::new();
        let mut buffers = Vec::with_capacity(transfers.len());
        for (id, &handle) in transfers.iter().enumerate() {
            if ids.insert(handle, u32::try_from(id).ok()?).is_some() {
                return None;
            }
            let buffer = v8::Local::<v8::ArrayBuffer>::try_from(object_value(scope, handle)?).ok();
            if buffer.is_none()
                && !(crate::rust::is_dom_object(handle) && host.can_transfer(handle))
            {
                return None;
            }
            buffers.push(buffer);
        }
        let clone_error = Cell::new(false);
        let records = RefCell::new(Vec::new());
        let graph = v8::ValueSerializer::new(
            scope,
            Box::new(Writer {
                host: RefCell::new(host),
                transferred: &ids,
                records: &records,
                clone_error: &clone_error,
            }),
        );
        graph.write_header();
        for (id, buffer) in buffers.iter().enumerate() {
            if let Some(buffer) = buffer {
                graph.transfer_array_buffer(id as u32, *buffer);
            }
        }
        if graph.write_value(context, value) != Some(true) {
            if !clone_error.get()
                && let Some(error) = scope.exception()
            {
                set_pending_exception(v8_to_jsval(scope, error));
            }
            return None;
        }
        let mut bytes = graph.release();
        drop(graph);
        let graph_len = bytes.len() as u64;
        for (&handle, buffer) in transfers.iter().zip(buffers) {
            if let Some(buffer) = buffer {
                if buffer.was_detached() || !buffer.is_detachable() || buffer.is_immutable() {
                    return None;
                }
                // V8 retains the resize limit in the backing store and view flags in
                // the graph. Worker byte chunks cannot preserve the resize limit.
                let resizable = buffer.is_resizable_by_user_javascript();
                let out_of_line = match destination {
                    // Preserve the wire serializer's length check for resizable buffers.
                    Destination::NativeReturn(_) => {
                        !resizable || u32::try_from(buffer.byte_length()).is_ok()
                    },
                    Destination::Worker(_) => !resizable,
                    Destination::Stored => false,
                };
                if out_of_line {
                    match destination {
                        Destination::NativeReturn(stores) => stores.push(buffer.get_backing_store()),
                        Destination::Worker(chunks) => {
                            let len = buffer.byte_length();
                            let view = v8::Uint8Array::new(scope, buffer, 0, len)?;
                            let mut chunk = Vec::with_capacity(len);
                            if view.copy_contents_uninit(chunk.spare_capacity_mut()) != len {
                                return None;
                            }
                            // SAFETY: V8 initialized exactly len bytes in the reserved allocation.
                            unsafe { chunk.set_len(len) };
                            chunks.push(chunk);
                        },
                        Destination::Stored => unreachable!(),
                    }
                    if buffer.detach(None) != Some(true) {
                        return None;
                    }
                    // A V8 stream always has a header, even for a zero-byte buffer.
                    bytes.extend_from_slice(&[0; 12]);
                    continue;
                }
                let stream = v8::ValueSerializer::new(
                    scope,
                    Box::new(Writer {
                        host: RefCell::new(host),
                        transferred: &ids,
                        records: &records,
                        clone_error: &clone_error,
                    }),
                );
                stream.write_header();
                if stream.write_value(context, buffer.into()) != Some(true)
                    || buffer.detach(None) != Some(true)
                {
                    return None;
                }
                let data = stream.release();
                bytes.extend_from_slice(&0u32.to_le_bytes());
                bytes.extend_from_slice(&(data.len() as u64).to_le_bytes());
                bytes.extend_from_slice(&data);
            } else {
                let (tag, key) = host.transfer(handle)?;
                bytes.extend_from_slice(&tag.to_le_bytes());
                bytes.extend_from_slice(&key.to_le_bytes());
            }
        }
        for (tag, namespace, index) in records.into_inner() {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&namespace.to_le_bytes());
            bytes.extend_from_slice(&index.to_le_bytes());
        }
        bytes.extend_from_slice(&u32::try_from(transfers.len()).ok()?.to_le_bytes());
        bytes.extend_from_slice(&graph_len.to_le_bytes());
        Some(bytes)
    })
}

struct Reader(Vec<*mut JSObject>);

impl v8::ValueDeserializerImpl for Reader {
    fn read_host_object<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
        input: &dyn ValueDeserializerHelper,
    ) -> Option<v8::Local<'s, v8::Object>> {
        let mut id = 0;
        if !input.read_uint32(&mut id) {
            return None;
        }
        v8::Local::try_from(object_value(scope, *self.0.get(id as usize)?)?).ok()
    }
}

struct BufferReader;
impl v8::ValueDeserializerImpl for BufferReader {}

/// Hold decoded rows only until the result array owns them. Registering every
/// row as a JSVal would keep each object alive independently of that array.
#[derive(Default)]
pub struct StoredArray(Vec<v8::Global<v8::Value>>);

impl StoredArray {
    pub fn finish(self) -> JSVal {
        with_scope(|scope| {
            let values: Vec<_> = self.0.iter().map(|v| v8::Local::new(scope, v)).collect();
            let array = v8::Array::new_with_elements(scope, &values);
            v8_to_jsval(scope, array.into())
        })
    }
}

pub enum ReadTarget<'a> {
    Value(crate::rust::MutableHandleValue<'a>, Destination),
    Array(&'a mut StoredArray),
    Snapshot(&'a mut StoredSnapshot),
}

/// A private clone for extracting storage keys. Only the extracted keys escape
/// inspection; the record itself never becomes a script-visible request result.
#[derive(Default)]
pub struct StoredSnapshot(Option<v8::Global<v8::Value>>);

fn scoped_value(scope: &mut v8::PinScope, value: v8::Local<v8::Value>) -> JSVal {
    if let Ok(object) = v8::Local::<v8::Object>::try_from(value)
        && object_handle(scope, object).is_none()
    {
        return JSVal::from_object(crate::v8_glue::store_return_object(scope, object));
    }
    v8_to_jsval(scope, value)
}

impl StoredSnapshot {
    pub fn inspect<R>(self, inspect: impl FnOnce(crate::rust::HandleValue<'_>) -> R) -> R {
        let mut slot = JSVal::undefined();
        crate::v8_glue::with_return_slot(&mut slot, || {
            if let Some(value) = self.0 {
                slot = with_scope(|scope| {
                    let value = v8::Local::new(scope, value);
                    scoped_value(scope, value)
                });
            }
            // The slot and its V8 root remain live for the entire callback.
            inspect(unsafe { crate::rust::HandleValue::from_raw(&slot as *const _) })
        })
    }
}

pub fn read(
    data: &[u8],
    host: &mut impl HostReader,
    mut target: ReadTarget<'_>,
    inline_key: Option<(&str, f64)>,
) -> Option<()> {
    // V8 forbids even Map builtins during ReadHostObject. Construct reflectors
    // before borrowing the isolate, including for asynchronous message delivery.
    let (body, len) = data.split_last_chunk::<8>()?;
    let (body, count) = body.split_last_chunk::<4>()?;
    let count = u32::from_le_bytes(*count);
    let (graph_bytes, mut extra) =
        body.split_at_checked(usize::try_from(u64::from_le_bytes(*len)).ok()?)?;
    let mut objects = Vec::new();
    let mut buffers = Vec::new();
    for id in 0..count {
        let (tag, rest) = extra.split_first_chunk::<4>()?;
        let (key, rest) = rest.split_first_chunk::<8>()?;
        let tag = u32::from_le_bytes(*tag);
        let key = u64::from_le_bytes(*key);
        extra = rest;
        if tag == 0 {
            let (bytes, rest) = extra.split_at_checked(usize::try_from(key).ok()?)?;
            extra = rest;
            buffers.push((id, bytes));
            objects.push(std::ptr::null_mut());
        } else {
            objects.push(host.receive(tag, key)?);
        }
    }
    while !extra.is_empty() {
        let (tag, rest) = extra.split_first_chunk::<4>()?;
        let (namespace, rest) = rest.split_first_chunk::<4>()?;
        let (index, rest) = rest.split_first_chunk::<4>()?;
        objects.push(host.deserialize(
            u32::from_le_bytes(*tag),
            u32::from_le_bytes(*namespace),
            u32::from_le_bytes(*index),
        )?);
        extra = rest;
    }
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let context = scope.get_current_context();
        let graph = v8::ValueDeserializer::new(scope, Box::new(Reader(objects)), graph_bytes);
        if graph.read_header(context) != Some(true) {
            return None;
        }
        let (stores, chunks) = match &mut target {
            ReadTarget::Value(_, Destination::NativeReturn(stores)) => {
                (std::mem::take(stores), Vec::new())
            },
            ReadTarget::Value(_, Destination::Worker(chunks)) => {
                (Vec::new(), std::mem::take(chunks))
            },
            ReadTarget::Value(_, Destination::Stored) |
            ReadTarget::Array(_) |
            ReadTarget::Snapshot(_) => (Vec::new(), Vec::new()),
        };
        let mut stores = stores.into_iter();
        let mut chunks = chunks.into_iter();
        for (id, bytes) in buffers {
            if bytes.is_empty() {
                let buffer = if let Some(store) = stores.next() {
                    v8::ArrayBuffer::with_backing_store(scope, &store)
                } else {
                    crate::v8_glue::stream_buffers::owned_buffer(scope, chunks.next()?)
                };
                graph.transfer_array_buffer(id, buffer);
                continue;
            }
            let stream = v8::ValueDeserializer::new(scope, Box::new(BufferReader), bytes);
            if stream.read_header(context) != Some(true) {
                return None;
            }
            let buffer =
                v8::Local::<v8::ArrayBuffer>::try_from(stream.read_value(context)?).ok()?;
            graph.transfer_array_buffer(id, buffer);
        }
        let value = graph.read_value(context)?;
        // Inject a generated IndexedDB key before the clone leaves its V8 scope.
        // Only follow own properties: inherited setters must never run here.
        if let Some((path, number)) = inline_key {
            let mut object = v8::Local::<v8::Object>::try_from(value).ok()?;
            let mut parts = path.split('.');
            let last = parts.next_back()?;
            for part in parts {
                let name = v8::String::new(scope, part)?;
                object = if object.has_own_property(scope, name.into())? {
                    v8::Local::<v8::Object>::try_from(object.get(scope, name.into())?).ok()?
                } else {
                    let child = v8::Object::new(scope);
                    object
                        .create_data_property(scope, name.into(), child.into())?
                        .then_some(child)?
                };
            }
            let key = v8::Number::new(scope, number);
            let name = v8::String::new(scope, last)?;
            object
                .create_data_property(scope, name.into(), key.into())?
                .then_some(())?;
        }
        let (mut out, destination) = match target {
            ReadTarget::Value(out, destination) => (out, destination),
            ReadTarget::Snapshot(snapshot) => {
                snapshot.0 = Some(v8::Global::new(scope, value));
                return Some(());
            },
            ReadTarget::Array(array) => {
                array.0.push(v8::Global::new(scope, value));
                return Some(());
            },
        };
        if matches!(destination, Destination::NativeReturn(_)) {
            out.set(scoped_value(scope, value));
        } else {
            out.set(v8_to_jsval(scope, value));
        }
        Some(())
    })
}
