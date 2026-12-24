/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! This module contains implementations of structured data as described in
//! <https://html.spec.whatwg.org/multipage/#safe-passing-of-structured-data>

mod serializable;
mod transferable;

use log::warn;
use malloc_size_of_derive::MallocSizeOf;
use rustc_hash::{FxBuildHasher, FxHashMap};
use serde::{Deserialize, Serialize};
pub use serializable::*;
use servo_base::id::{
    BlobId, CryptoKeyId, DomExceptionId, DomMatrixId, DomPointId, DomQuadId, DomRectId, FileId,
    FileListId, ImageBitmapId, ImageDataId, MessagePortId, OffscreenCanvasId, QuotaExceededErrorId,
};
use strum::IntoEnumIterator;
pub use transferable::*;

/// A data-holder for serialized data and transferred objects.
/// <https://html.spec.whatwg.org/multipage/#structuredserializewithtransfer>
#[derive(Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct StructuredSerializedData {
    /// Structured clone bytes produced by the JavaScript engine.
    #[serde(with = "serde_bytes")]
    pub serialized: Vec<u8>,
    /// Serialized in a structured callback,
    pub blobs: Option<FxHashMap<BlobId, BlobImpl>>,
    /// Serialized files.
    pub files: Option<FxHashMap<FileId, SerializableFile>>,
    /// Serialized file lists.
    pub file_lists: Option<FxHashMap<FileListId, SerializableFileList>>,
    /// Serialized point objects.
    pub points: Option<FxHashMap<DomPointId, DomPoint>>,
    /// Serialized rect objects.
    pub rects: Option<FxHashMap<DomRectId, DomRect>>,
    /// Serialized quad objects.
    pub quads: Option<FxHashMap<DomQuadId, DomQuad>>,
    /// Serialized matrix objects.
    pub matrices: Option<FxHashMap<DomMatrixId, DomMatrix>>,
    /// Serialized exception objects.
    pub exceptions: Option<FxHashMap<DomExceptionId, DomException>>,
    /// Serialized quota exceeded errors.
    pub quota_exceeded_errors:
        Option<FxHashMap<QuotaExceededErrorId, SerializableQuotaExceededError>>,
    /// Transferred objects.
    pub ports: Option<FxHashMap<MessagePortId, MessagePortImpl>>,
    /// Transform streams transferred objects.
    pub transform_streams: Option<FxHashMap<MessagePortId, TransformStreamData>>,
    /// Serialized image bitmap objects.
    pub image_bitmaps: Option<FxHashMap<ImageBitmapId, SerializableImageBitmap>>,
    /// Transferred image bitmap objects.
    pub transferred_image_bitmaps: Option<FxHashMap<ImageBitmapId, SerializableImageBitmap>>,
    /// Transferred offscreen canvas objects.
    pub offscreen_canvases: Option<FxHashMap<OffscreenCanvasId, TransferableOffscreenCanvas>>,
    /// Serialized image data objects.
    pub image_data: Option<FxHashMap<ImageDataId, SerializableImageData>>,
    /// Serialized crypto key objects.
    pub crypto_keys: Option<FxHashMap<CryptoKeyId, SerializableCryptoKey>>,
}

impl StructuredSerializedData {
    fn is_empty(&self, val: Transferrable) -> bool {
        fn is_field_empty<K, V>(field: &Option<FxHashMap<K, V>>) -> bool {
            field.as_ref().is_none_or(|h| h.is_empty())
        }
        match val {
            Transferrable::ImageBitmap => is_field_empty(&self.transferred_image_bitmaps),
            Transferrable::MessagePort => is_field_empty(&self.ports),
            Transferrable::OffscreenCanvas => is_field_empty(&self.offscreen_canvases),
            Transferrable::ReadableStream => is_field_empty(&self.ports),
            Transferrable::WritableStream => is_field_empty(&self.ports),
            Transferrable::TransformStream => is_field_empty(&self.ports),
        }
    }

    /// Clone all values of the same type stored in this StructuredSerializedData
    /// into another instance.
    fn clone_all_of_type<T: BroadcastClone>(&self, cloned: &mut StructuredSerializedData) {
        let existing = T::source(self);
        let Some(existing) = existing else { return };
        let mut clones = FxHashMap::with_capacity_and_hasher(existing.len(), FxBuildHasher);

        for (original_id, obj) in existing.iter() {
            if let Some(clone) = obj.clone_for_broadcast() {
                clones.insert(*original_id, clone);
            }
        }

        *T::destination(cloned) = Some(clones);
    }

    /// Clone the serialized data for use with broadcast-channels.
    pub fn clone_for_broadcast(&self) -> StructuredSerializedData {
        for transferrable in Transferrable::iter() {
            if !self.is_empty(transferrable) {
                // Not panicking only because this is called from the constellation.
                warn!(
                    "Attempt to broadcast structured serialized data including {:?} (should never happen).",
                    transferrable,
                );
            }
        }

        let serialized = self.serialized.clone();

        let mut cloned = StructuredSerializedData {
            serialized,
            ..Default::default()
        };

        for serializable in Serializable::iter() {
            let clone_impl = serializable.clone_values();
            clone_impl(self, &mut cloned);
        }

        cloned
    }
}

#[test]
fn structured_data_preserves_legacy_postcard_encoding() {
    // Postcard encodes structs and fixed arrays without framing. The legacy
    // Vec<u8> is followed by sixteen absent optional maps in this fixture.
    type Legacy = (Vec<u8>, [Option<()>; 16]);
    const SUFFIX: &[u8] = &[0xa5, 0x00, 0xff];

    for len in [0, 127, 128, 16_383, 16_384] {
        let data = StructuredSerializedData {
            serialized: (0..=u8::MAX).cycle().take(len).collect(),
            ..Default::default()
        };
        let mut current = postcard::to_stdvec(&data).unwrap();
        let legacy: Legacy = (data.serialized, [None; 16]);
        let mut old = postcard::to_stdvec(&legacy).unwrap();
        assert_eq!(current, old, "length {len}");

        old.extend_from_slice(SUFFIX);
        let (decoded, rest) = postcard::take_from_bytes::<StructuredSerializedData>(&old).unwrap();
        assert_eq!(decoded.serialized, legacy.0);
        assert_eq!(rest, SUFFIX);

        current.extend_from_slice(SUFFIX);
        let (decoded, rest) = postcard::take_from_bytes::<Legacy>(&current).unwrap();
        assert_eq!(decoded, legacy);
        assert_eq!(rest, SUFFIX);
    }
}
