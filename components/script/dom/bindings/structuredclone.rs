/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! This module implements structured cloning, as defined by [HTML](https://html.spec.whatwg.org/multipage/#safe-passing-of-structured-data).

use js::context::JSContext;
use js::gc::RootedVec;
use js::jsapi::{Heap, JSObject};
use js::realm::CurrentRealm;
use js::rust::wrappers2::JS_IsExceptionPending;
use js::rust::{CustomAutoRooterGuard, HandleValue, MutableHandleValue};
use js::structured_clone::{self, Destination, HostReader, HostWriter, ReadTarget};
use rustc_hash::FxHashMap;
use script_bindings::conversions::IDLInterface;
use servo_base::id::{
    BlobId, CryptoKeyId, DomExceptionId, DomMatrixId, DomPointId, DomQuadId, DomRectId, FileId,
    FileListId, ImageBitmapId, ImageDataId, Index, MessagePortId, NamespaceIndex,
    OffscreenCanvasId, PipelineNamespaceId, QuotaExceededErrorId,
};
use servo_constellation_traits::{
    BlobImpl, DomException, DomMatrix, DomPoint, DomQuad, DomRect, MessagePortImpl,
    Serializable as SerializableInterface, SerializableCryptoKey, SerializableFile,
    SerializableFileList, SerializableImageBitmap, SerializableImageData,
    SerializableQuotaExceededError, StructuredSerializedData, TransferableOffscreenCanvas,
    Transferrable as TransferrableInterface, TransformStreamData,
};
use strum::IntoEnumIterator;

use crate::dom::bindings::conversions::root_from_object;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::serializable::{Serializable, StorageKey};
use crate::dom::bindings::transferable::Transferable;
use crate::dom::blob::Blob;
use crate::dom::cryptokey::CryptoKey;
use crate::dom::dompoint::DOMPoint;
use crate::dom::dompointreadonly::DOMPointReadOnly;
use crate::dom::file::File;
use crate::dom::filelist::FileList;
use crate::dom::globalscope::GlobalScope;
use crate::dom::imagebitmap::ImageBitmap;
use crate::dom::imagedata::ImageData;
use crate::dom::messageport::MessagePort;
use crate::dom::offscreencanvas::OffscreenCanvas;
use crate::dom::stream::readablestream::ReadableStream;
use crate::dom::stream::writablestream::WritableStream;
use crate::dom::types::{
    DOMException, DOMMatrix, DOMMatrixReadOnly, DOMQuad, DOMRect, DOMRectReadOnly,
    QuotaExceededError, TransformStream,
};
use crate::realms::enter_auto_realm;

#[repr(u32)]
pub(super) enum StructuredCloneTags {
    DomBlob = 0xFFFF8001,
    DomFile = 0xFFFF8002,
    DomFileList = 0xFFFF8003,
    MessagePort = 0xFFFF8004,
    Principals = 0xFFFF8005,
    DomPointReadOnly = 0xFFFF8006,
    DomPoint = 0xFFFF8007,
    ReadableStream = 0xFFFF8008,
    DomException = 0xFFFF8009,
    WritableStream = 0xFFFF800A,
    TransformStream = 0xFFFF800B,
    ImageBitmap = 0xFFFF800C,
    OffscreenCanvas = 0xFFFF800D,
    QuotaExceededError = 0xFFFF800E,
    DomRect = 0xFFFF800F,
    DomRectReadOnly = 0xFFFF8010,
    DomQuad = 0xFFFF8011,
    DomMatrix = 0xFFFF8012,
    DomMatrixReadOnly = 0xFFFF8013,
    ImageData = 0xFFFF8014,
    CryptoKey = 0xFFFF8015,
}

impl From<SerializableInterface> for StructuredCloneTags {
    fn from(v: SerializableInterface) -> Self {
        match v {
            SerializableInterface::File => StructuredCloneTags::DomFile,
            SerializableInterface::FileList => StructuredCloneTags::DomFileList,
            SerializableInterface::Blob => StructuredCloneTags::DomBlob,
            SerializableInterface::DomPoint => StructuredCloneTags::DomPoint,
            SerializableInterface::DomPointReadOnly => StructuredCloneTags::DomPointReadOnly,
            SerializableInterface::DomRect => StructuredCloneTags::DomRect,
            SerializableInterface::DomRectReadOnly => StructuredCloneTags::DomRectReadOnly,
            SerializableInterface::DomQuad => StructuredCloneTags::DomQuad,
            SerializableInterface::DomMatrix => StructuredCloneTags::DomMatrix,
            SerializableInterface::DomMatrixReadOnly => StructuredCloneTags::DomMatrixReadOnly,
            SerializableInterface::DomException => StructuredCloneTags::DomException,
            SerializableInterface::ImageBitmap => StructuredCloneTags::ImageBitmap,
            SerializableInterface::QuotaExceededError => StructuredCloneTags::QuotaExceededError,
            SerializableInterface::ImageData => StructuredCloneTags::ImageData,
            SerializableInterface::CryptoKey => StructuredCloneTags::CryptoKey,
        }
    }
}

impl From<TransferrableInterface> for StructuredCloneTags {
    fn from(v: TransferrableInterface) -> Self {
        match v {
            TransferrableInterface::ImageBitmap => StructuredCloneTags::ImageBitmap,
            TransferrableInterface::MessagePort => StructuredCloneTags::MessagePort,
            TransferrableInterface::OffscreenCanvas => StructuredCloneTags::OffscreenCanvas,
            TransferrableInterface::ReadableStream => StructuredCloneTags::ReadableStream,
            TransferrableInterface::WritableStream => StructuredCloneTags::WritableStream,
            TransferrableInterface::TransformStream => StructuredCloneTags::TransformStream,
        }
    }
}

struct Reader<'a, 'b> {
    cx: &'a mut JSContext,
    global: &'a GlobalScope,
    data: &'a mut StructuredDataReader<'b>,
    ports: Vec<DomRoot<MessagePort>>,
}

impl HostReader for Reader<'_, '_> {
    fn receive(&mut self, tag: u32, extra_data: u64) -> Option<*mut JSObject> {
        let interface = TransferrableInterface::iter()
            .find(|&interface| StructuredCloneTags::from(interface) as u32 == tag)?;
        let receive = receiver_for_type(interface);
        let object = receive(self.cx, self.global, self.data, extra_data)?;
        if matches!(interface, TransferrableInterface::MessagePort) {
            // The receiver rooted this reflector. Keep ports in transfer-list order.
            let port = unsafe { root_from_object::<MessagePort>(object, self.cx.raw_cx()) }.ok()?;
            self.ports.push(port);
        }
        Some(object)
    }

    fn deserialize(&mut self, tag: u32, namespace: u32, index: u32) -> Option<*mut JSObject> {
        let interface = SerializableInterface::iter()
            .find(|&interface| StructuredCloneTags::from(interface) as u32 == tag)?;
        let key = StorageKey {
            name_space: namespace,
            index,
        };
        reader_for_type(interface)(self.cx, self.global, key, self.data)
    }
}

fn take_stored<K: Eq + std::hash::Hash, V>(
    storage: &mut Option<FxHashMap<K, V>>,
    id: &K,
) -> Option<V> {
    let objects = storage.as_mut()?;
    let serialized = objects.remove(id)?;
    if objects.is_empty() {
        *storage = None;
    }
    Some(serialized)
}

fn read_object<T: Serializable>(
    cx: &mut JSContext,
    owner: &GlobalScope,
    key: StorageKey,
    reader: &mut StructuredDataReader<'_>,
) -> Option<*mut JSObject> {
    let id = NamespaceIndex {
        namespace_id: PipelineNamespaceId(key.name_space),
        index: Index::new(key.index).ok()?,
    };
    let serialized = take_stored(T::serialized_storage(StructuredData::Reader(reader)), &id)?;
    let Ok(obj) = T::deserialize(cx, owner, serialized) else {
        warn!("Reading structured data failed in {:?}.", owner.get_url());
        return None;
    };
    let reflector = obj.reflector().get_jsobject().get();
    reader.roots.push(Heap::boxed(reflector));
    Some(reflector)
}

fn reader_for_type(
    val: SerializableInterface,
) -> fn(
    cx: &mut JSContext,
    &GlobalScope,
    StorageKey,
    &mut StructuredDataReader<'_>,
) -> Option<*mut JSObject> {
    match val {
        SerializableInterface::File => read_object::<File>,
        SerializableInterface::FileList => read_object::<FileList>,
        SerializableInterface::Blob => read_object::<Blob>,
        SerializableInterface::DomPoint => read_object::<DOMPoint>,
        SerializableInterface::DomPointReadOnly => read_object::<DOMPointReadOnly>,
        SerializableInterface::DomRect => read_object::<DOMRect>,
        SerializableInterface::DomRectReadOnly => read_object::<DOMRectReadOnly>,
        SerializableInterface::DomQuad => read_object::<DOMQuad>,
        SerializableInterface::DomMatrix => read_object::<DOMMatrix>,
        SerializableInterface::DomMatrixReadOnly => read_object::<DOMMatrixReadOnly>,
        SerializableInterface::DomException => read_object::<DOMException>,
        SerializableInterface::ImageBitmap => read_object::<ImageBitmap>,
        SerializableInterface::QuotaExceededError => read_object::<QuotaExceededError>,
        SerializableInterface::ImageData => read_object::<ImageData>,
        SerializableInterface::CryptoKey => read_object::<CryptoKey>,
    }
}

struct Writer<'a> {
    cx: &'a mut JSContext,
    data: &'a mut StructuredDataWriter,
}

// The engine calls these methods synchronously with validated, live DOM handles.
impl HostWriter for Writer<'_> {
    fn can_transfer(&self, object: *mut JSObject) -> bool {
        TransferrableInterface::iter()
            .find_map(|interface| unsafe { can_transfer_for_type(self.cx, interface, object).ok() })
            .unwrap_or(false)
    }

    fn transfer(&mut self, object: *mut JSObject) -> Option<(u32, u64)> {
        for interface in TransferrableInterface::iter() {
            let transfer = transfer_for_type(interface);
            match unsafe { transfer(self.cx, object, self.data) } {
                None => continue,
                Some(Ok(key)) => return Some((StructuredCloneTags::from(interface) as u32, key)),
                Some(Err(error)) => {
                    self.data.error = Some(error);
                    return None;
                },
            }
        }
        None
    }

    fn serialize(&mut self, object: *mut JSObject) -> Option<(u32, u32, u32)> {
        for interface in SerializableInterface::iter() {
            let serialize = serialize_for_type(interface);
            let Some(result) = (unsafe { serialize(self.cx, object, self.data) }) else {
                continue;
            };
            let Ok(key) = result else {
                let global = GlobalScope::from_current_realm(&CurrentRealm::assert(&mut *self.cx));
                warn!("Writing structured data failed in {:?}.", global.get_url());
                return None;
            };
            return Some((
                StructuredCloneTags::from(interface) as u32,
                key.name_space,
                key.index,
            ));
        }
        None
    }
}

// Only an interface mismatch permits trying the next (possibly parent) interface.
type SerializeOperation = unsafe fn(
    &mut JSContext,
    *mut JSObject,
    &mut StructuredDataWriter,
) -> Option<Result<StorageKey, ()>>;

unsafe fn try_serialize<T: Serializable + IDLInterface>(
    cx: &mut JSContext,
    object: *mut JSObject,
    writer: &mut StructuredDataWriter,
) -> Option<Result<StorageKey, ()>> {
    let object = unsafe { root_from_object::<T>(object, cx.raw_cx()) }.ok()?;
    Some(object.serialize().map(|(id, serialized)| {
        T::serialized_storage(StructuredData::Writer(writer))
            .get_or_insert_with(FxHashMap::default)
            .insert(id, serialized);
        StorageKey::new(id)
    }))
}

fn serialize_for_type(val: SerializableInterface) -> SerializeOperation {
    match val {
        SerializableInterface::File => try_serialize::<File>,
        SerializableInterface::FileList => try_serialize::<FileList>,
        SerializableInterface::Blob => try_serialize::<Blob>,
        SerializableInterface::DomPoint => try_serialize::<DOMPoint>,
        SerializableInterface::DomPointReadOnly => try_serialize::<DOMPointReadOnly>,
        SerializableInterface::DomRect => try_serialize::<DOMRect>,
        SerializableInterface::DomRectReadOnly => try_serialize::<DOMRectReadOnly>,
        SerializableInterface::DomQuad => try_serialize::<DOMQuad>,
        SerializableInterface::DomMatrix => try_serialize::<DOMMatrix>,
        SerializableInterface::DomMatrixReadOnly => try_serialize::<DOMMatrixReadOnly>,
        SerializableInterface::DomException => try_serialize::<DOMException>,
        SerializableInterface::ImageBitmap => try_serialize::<ImageBitmap>,
        SerializableInterface::QuotaExceededError => try_serialize::<QuotaExceededError>,
        SerializableInterface::ImageData => try_serialize::<ImageData>,
        SerializableInterface::CryptoKey => try_serialize::<CryptoKey>,
    }
}

fn receive_object<T: Transferable>(
    cx: &mut JSContext,
    owner: &GlobalScope,
    reader: &mut StructuredDataReader<'_>,
    extra_data: u64,
) -> Option<*mut JSObject> {
    let bytes = extra_data.to_ne_bytes();
    let (namespace, index) = bytes.split_at(4);
    let id = NamespaceIndex {
        namespace_id: PipelineNamespaceId(u32::from_ne_bytes(namespace.try_into().ok()?)),
        index: Index::new(u32::from_ne_bytes(index.try_into().ok()?)).ok()?,
    };
    let serialized = take_stored(T::serialized_storage(StructuredData::Reader(reader)), &id)?;
    let received = T::transfer_receive(cx, owner, id, serialized).ok()?;
    let reflector = received.reflector().rootable().get();
    reader.roots.push(Heap::boxed(reflector));
    Some(reflector)
}

fn receiver_for_type(
    val: TransferrableInterface,
) -> fn(&mut JSContext, &GlobalScope, &mut StructuredDataReader<'_>, u64) -> Option<*mut JSObject> {
    match val {
        TransferrableInterface::ImageBitmap => receive_object::<ImageBitmap>,
        TransferrableInterface::MessagePort => receive_object::<MessagePort>,
        TransferrableInterface::OffscreenCanvas => receive_object::<OffscreenCanvas>,
        TransferrableInterface::ReadableStream => receive_object::<ReadableStream>,
        TransferrableInterface::WritableStream => receive_object::<WritableStream>,
        TransferrableInterface::TransformStream => receive_object::<TransformStream>,
    }
}

type TransferOperation =
    unsafe fn(&mut JSContext, *mut JSObject, &mut StructuredDataWriter) -> Option<Fallible<u64>>;

unsafe fn try_transfer<T: Transferable + IDLInterface>(
    cx: &mut JSContext,
    object: *mut JSObject,
    writer: &mut StructuredDataWriter,
) -> Option<Fallible<u64>> {
    let object = unsafe { root_from_object::<T>(object, cx.raw_cx()) }.ok()?;
    Some(object.transfer(cx).map(|(id, serialized)| {
        T::serialized_storage(StructuredData::Writer(writer))
            .get_or_insert_with(FxHashMap::default)
            .insert(id, serialized);
        let mut bytes = [0; 8];
        bytes[..4].copy_from_slice(&id.namespace_id.0.to_ne_bytes());
        bytes[4..].copy_from_slice(&id.index.0.get().to_ne_bytes());
        u64::from_ne_bytes(bytes)
    }))
}

fn transfer_for_type(val: TransferrableInterface) -> TransferOperation {
    match val {
        TransferrableInterface::ImageBitmap => try_transfer::<ImageBitmap>,
        TransferrableInterface::MessagePort => try_transfer::<MessagePort>,
        TransferrableInterface::OffscreenCanvas => try_transfer::<OffscreenCanvas>,
        TransferrableInterface::ReadableStream => try_transfer::<ReadableStream>,
        TransferrableInterface::WritableStream => try_transfer::<WritableStream>,
        TransferrableInterface::TransformStream => try_transfer::<TransformStream>,
    }
}

unsafe fn can_transfer_for_type(
    cx: &JSContext,
    transferable: TransferrableInterface,
    obj: *mut JSObject,
) -> Result<bool, ()> {
    unsafe fn can_transfer<T: Transferable + IDLInterface>(
        cx: &JSContext,
        obj: *mut JSObject,
    ) -> Result<bool, ()> {
        unsafe {
            root_from_object::<T>(obj, cx.raw_cx_no_gc()).map(|o| Transferable::can_transfer(&*o))
        }
    }

    unsafe {
        match transferable {
            TransferrableInterface::ImageBitmap => can_transfer::<ImageBitmap>(cx, obj),
            TransferrableInterface::MessagePort => can_transfer::<MessagePort>(cx, obj),
            TransferrableInterface::OffscreenCanvas => can_transfer::<OffscreenCanvas>(cx, obj),
            TransferrableInterface::ReadableStream => can_transfer::<ReadableStream>(cx, obj),
            TransferrableInterface::WritableStream => can_transfer::<WritableStream>(cx, obj),
            TransferrableInterface::TransformStream => can_transfer::<TransformStream>(cx, obj),
        }
    }
}

pub(crate) enum StructuredData<'a, 'b> {
    Reader(&'a mut StructuredDataReader<'b>),
    Writer(&'a mut StructuredDataWriter),
}

/// Reader and writer structs for results from, and inputs to, structured-data read/write operations.
/// <https://html.spec.whatwg.org/multipage/#safe-passing-of-structured-data>
pub(crate) struct StructuredDataReader<'a> {
    /// Rooted copies of every deserialized object to ensure they are not garbage collected.
    roots: RootedVec<'a, Box<Heap<*mut JSObject>>>,
    /// A map of port implementations,
    /// used as part of the "transfer-receiving" steps of ports,
    /// to produce the DOM ports stored in `message_ports` above.
    pub(crate) port_impls: Option<FxHashMap<MessagePortId, MessagePortImpl>>,
    /// A map of transform stream implementations,
    pub(crate) transform_streams_port_impls: Option<FxHashMap<MessagePortId, TransformStreamData>>,
    /// A map of blob implementations,
    /// used as part of the "deserialize" steps of blobs,
    /// to produce the DOM blobs stored in `blobs` above.
    pub(crate) blob_impls: Option<FxHashMap<BlobId, BlobImpl>>,
    /// A map of serialized files.
    pub(crate) files: Option<FxHashMap<FileId, SerializableFile>>,
    /// A map of serialized file lists.
    pub(crate) file_lists: Option<FxHashMap<FileListId, SerializableFileList>>,
    /// A map of serialized points.
    pub(crate) points: Option<FxHashMap<DomPointId, DomPoint>>,
    /// A map of serialized rects.
    pub(crate) rects: Option<FxHashMap<DomRectId, DomRect>>,
    /// A map of serialized quads.
    pub(crate) quads: Option<FxHashMap<DomQuadId, DomQuad>>,
    /// A map of serialized matrices.
    pub(crate) matrices: Option<FxHashMap<DomMatrixId, DomMatrix>>,
    /// A map of serialized exceptions.
    pub(crate) exceptions: Option<FxHashMap<DomExceptionId, DomException>>,
    /// A map of serialized quota exceeded errors.
    pub(crate) quota_exceeded_errors:
        Option<FxHashMap<QuotaExceededErrorId, SerializableQuotaExceededError>>,
    // A map of serialized image bitmaps.
    pub(crate) image_bitmaps: Option<FxHashMap<ImageBitmapId, SerializableImageBitmap>>,
    /// A map of transferred image bitmaps.
    pub(crate) transferred_image_bitmaps: Option<FxHashMap<ImageBitmapId, SerializableImageBitmap>>,
    /// A map of transferred offscreen canvases.
    pub(crate) offscreen_canvases:
        Option<FxHashMap<OffscreenCanvasId, TransferableOffscreenCanvas>>,
    // A map of serialized image data.
    pub(crate) image_data: Option<FxHashMap<ImageDataId, SerializableImageData>>,
    // A map of serialized crypto keys.
    pub(crate) crypto_keys: Option<FxHashMap<CryptoKeyId, SerializableCryptoKey>>,
}

/// A data holder for transferred and serialized objects.
#[derive(Default)]
pub(crate) struct StructuredDataWriter {
    /// Error record.
    pub(crate) error: Option<Error>,
    /// Transferred ports.
    pub(crate) ports: Option<FxHashMap<MessagePortId, MessagePortImpl>>,
    /// Transferred transform streams.
    pub(crate) transform_streams_port: Option<FxHashMap<MessagePortId, TransformStreamData>>,
    /// Serialized points.
    pub(crate) points: Option<FxHashMap<DomPointId, DomPoint>>,
    /// Serialized rects.
    pub(crate) rects: Option<FxHashMap<DomRectId, DomRect>>,
    /// Serialized quads.
    pub(crate) quads: Option<FxHashMap<DomQuadId, DomQuad>>,
    /// Serialized matrices.
    pub(crate) matrices: Option<FxHashMap<DomMatrixId, DomMatrix>>,
    /// Serialized exceptions.
    pub(crate) exceptions: Option<FxHashMap<DomExceptionId, DomException>>,
    /// Serialized quota exceeded errors.
    pub(crate) quota_exceeded_errors:
        Option<FxHashMap<QuotaExceededErrorId, SerializableQuotaExceededError>>,
    /// Serialized blobs.
    pub(crate) blobs: Option<FxHashMap<BlobId, BlobImpl>>,
    /// Serialized files.
    pub(crate) files: Option<FxHashMap<FileId, SerializableFile>>,
    /// Serialized file lists.
    pub(crate) file_lists: Option<FxHashMap<FileListId, SerializableFileList>>,
    /// Serialized image bitmaps.
    pub(crate) image_bitmaps: Option<FxHashMap<ImageBitmapId, SerializableImageBitmap>>,
    /// Transferred image bitmaps.
    pub(crate) transferred_image_bitmaps: Option<FxHashMap<ImageBitmapId, SerializableImageBitmap>>,
    /// Transferred offscreen canvases.
    pub(crate) offscreen_canvases:
        Option<FxHashMap<OffscreenCanvasId, TransferableOffscreenCanvas>>,
    // A map of serialized image data.
    pub(crate) image_data: Option<FxHashMap<ImageDataId, SerializableImageData>>,
    // A map of serialized crypto keys.
    pub(crate) crypto_keys: Option<FxHashMap<CryptoKeyId, SerializableCryptoKey>>,
}

/// Writes a structured clone. Returns a `DataClone` error if that fails.
pub(crate) fn write(
    cx: &mut JSContext,
    message: HandleValue,
    transfer: Option<CustomAutoRooterGuard<Vec<*mut JSObject>>>,
) -> Fallible<StructuredSerializedData> {
    write_with_transfers(cx, message, transfer, &mut Destination::Stored)
}

#[derive(MallocSizeOf)]
pub(crate) struct WorkerData {
    pub(crate) data: StructuredSerializedData,
    pub(crate) buffers: Vec<Vec<u8>>,
}

pub(crate) fn write_worker(
    cx: &mut JSContext,
    message: HandleValue,
    transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
) -> Fallible<WorkerData> {
    let mut destination = Destination::Worker(Vec::new());
    let data = write_with_transfers(cx, message, Some(transfer), &mut destination)?;
    let Destination::Worker(buffers) = destination else {
        unreachable!()
    };
    Ok(WorkerData { data, buffers })
}

pub(crate) fn read_worker(
    cx: &mut JSContext,
    global: &GlobalScope,
    message: WorkerData,
    rval: MutableHandleValue,
) -> Fallible<Vec<DomRoot<MessagePort>>> {
    read_into(
        cx,
        global,
        message.data,
        ReadTarget::Value(rval, Destination::Worker(message.buffers)),
        None,
    )
}

pub(crate) fn clone_into(
    cx: &mut JSContext,
    global: &GlobalScope,
    message: HandleValue,
    transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    rval: MutableHandleValue,
) -> Fallible<()> {
    let mut destination = Destination::NativeReturn(Vec::new());
    let data = write_with_transfers(cx, message, Some(transfer), &mut destination)?;
    read_into(cx, global, data, ReadTarget::Value(rval, destination), None)?;
    Ok(())
}

fn write_with_transfers(
    cx: &mut JSContext,
    message: HandleValue,
    transfer: Option<CustomAutoRooterGuard<Vec<*mut JSObject>>>,
    destination: &mut Destination,
) -> Fallible<StructuredSerializedData> {
    let mut sc_writer = StructuredDataWriter::default();
    let transfers = transfer.as_deref().map(Vec::as_slice).unwrap_or_default();
    let mut host = Writer {
        cx,
        data: &mut sc_writer,
    };
    let Some(data) = structured_clone::write(message.get(), transfers, &mut host, destination)
    else {
        return Err(if unsafe { JS_IsExceptionPending(cx) } {
            Error::JSFailed
        } else {
            sc_writer.error.unwrap_or(Error::DataClone(None))
        });
    };
    let data = StructuredSerializedData {
        serialized: data,
        ports: sc_writer.ports.take(),
        transform_streams: sc_writer.transform_streams_port.take(),
        points: sc_writer.points.take(),
        rects: sc_writer.rects.take(),
        quads: sc_writer.quads.take(),
        matrices: sc_writer.matrices.take(),
        exceptions: sc_writer.exceptions.take(),
        quota_exceeded_errors: sc_writer.quota_exceeded_errors.take(),
        blobs: sc_writer.blobs.take(),
        files: sc_writer.files.take(),
        file_lists: sc_writer.file_lists.take(),
        image_bitmaps: sc_writer.image_bitmaps.take(),
        transferred_image_bitmaps: sc_writer.transferred_image_bitmaps.take(),
        offscreen_canvases: sc_writer.offscreen_canvases.take(),
        image_data: sc_writer.image_data.take(),
        crypto_keys: sc_writer.crypto_keys.take(),
    };

    Ok(data)
}

/// Read structured serialized data, possibly containing transferred objects.
/// Returns a vec of rooted transfer-received ports, or an error.
pub(crate) fn read(
    cx: &mut JSContext,
    global: &GlobalScope,
    data: StructuredSerializedData,
    rval: MutableHandleValue,
) -> Fallible<Vec<DomRoot<MessagePort>>> {
    read_into(
        cx,
        global,
        data,
        ReadTarget::Value(rval, Destination::Stored),
        None,
    )
}

pub(crate) fn read_into(
    cx: &mut JSContext,
    global: &GlobalScope,
    mut data: StructuredSerializedData,
    target: ReadTarget<'_>,
    inline_key: Option<(&str, f64)>,
) -> Fallible<Vec<DomRoot<MessagePort>>> {
    // AutoRealm switches globals, but its context token is not the caller's context.
    let mut context = *cx;
    let _realm = enter_auto_realm(cx, global);

    rooted_vec!(let mut roots);
    let mut sc_reader = StructuredDataReader {
        roots,
        port_impls: data.ports.take(),
        transform_streams_port_impls: data.transform_streams.take(),
        blob_impls: data.blobs.take(),
        files: data.files.take(),
        file_lists: data.file_lists.take(),
        points: data.points.take(),
        rects: data.rects.take(),
        quads: data.quads.take(),
        matrices: data.matrices.take(),
        exceptions: data.exceptions.take(),
        quota_exceeded_errors: data.quota_exceeded_errors.take(),
        image_bitmaps: data.image_bitmaps.take(),
        transferred_image_bitmaps: data.transferred_image_bitmaps.take(),
        offscreen_canvases: data.offscreen_canvases.take(),
        image_data: data.image_data.take(),
        crypto_keys: data.crypto_keys.take(),
    };
    let mut host = Reader {
        cx: &mut context,
        global,
        data: &mut sc_reader,
        ports: Vec::new(),
    };
    let Some(()) = structured_clone::read(&data.serialized, &mut host, target, inline_key) else {
        return Err(if unsafe { JS_IsExceptionPending(host.cx) } {
            Error::JSFailed
        } else {
            Error::DataClone(None)
        });
    };
    if host.data.port_impls.is_some() {
        return Err(Error::DataClone(None));
    }
    Ok(host.ports)
}
