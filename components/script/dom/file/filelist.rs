/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::id::{FileListId, FileListIndex};
use servo_constellation_traits::SerializableFileList;

use crate::dom::bindings::codegen::Bindings::FileListBinding::FileListMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::serializable::Serializable;
use crate::dom::bindings::structuredclone::StructuredData;
use crate::dom::file::File;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;
use crate::drag_data_store::DragDataStore;
use crate::script_runtime::CanGc;

#[derive(JSTraceable, MallocSizeOf)]
enum FileListSource {
    Snapshot(Vec<Dom<File>>),
    DataTransfer(#[conditional_malloc_size_of] Rc<RefCell<Option<DragDataStore>>>),
}

// https://w3c.github.io/FileAPI/#dfn-filelist
#[dom_struct]
pub(crate) struct FileList {
    reflector_: Reflector,
    source: FileListSource,
}

impl FileList {
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    fn new_inherited(files: Vec<Dom<File>>) -> FileList {
        FileList {
            reflector_: Reflector::new(),
            source: FileListSource::Snapshot(files),
        }
    }

    pub(crate) fn new(
        window: &Window,
        files: Vec<DomRoot<File>>,
        can_gc: CanGc,
    ) -> DomRoot<FileList> {
        reflect_dom_object(
            Box::new(FileList::new_inherited(
                files.iter().map(|r| Dom::from_ref(&**r)).collect(),
            )),
            window,
            can_gc,
        )
    }

    pub(crate) fn new_in_global(
        global: &GlobalScope,
        files: Vec<DomRoot<File>>,
        can_gc: CanGc,
    ) -> DomRoot<FileList> {
        reflect_dom_object(
            Box::new(FileList::new_inherited(
                files.iter().map(|r| Dom::from_ref(&**r)).collect(),
            )),
            global,
            can_gc,
        )
    }

    pub(crate) fn from_data_store(
        window: &Window,
        store: Rc<RefCell<Option<DragDataStore>>>,
        can_gc: CanGc,
    ) -> DomRoot<FileList> {
        reflect_dom_object(
            Box::new(FileList {
                reflector_: Reflector::new(),
                source: FileListSource::DataTransfer(store),
            }),
            window,
            can_gc,
        )
    }

    // Keep the store borrow local: callers can retain the files across mutations.
    pub(crate) fn rooted_files(&self) -> Vec<DomRoot<File>> {
        match &self.source {
            FileListSource::Snapshot(files) => files.iter().map(Dom::as_rooted).collect(),
            FileListSource::DataTransfer(store) => store
                .borrow()
                .iter()
                .flat_map(DragDataStore::files)
                .map(Dom::as_rooted)
                .collect(),
        }
    }
}

impl Serializable for FileList {
    type Index = FileListIndex;
    type Data = SerializableFileList;

    /// <https://html.spec.whatwg.org/multipage/#serialization-steps>
    fn serialize(&self) -> Result<(FileListId, SerializableFileList), ()> {
        let files = self
            .rooted_files()
            .into_iter()
            .map(|file| file.serialized_data())
            .collect::<Result<Vec<_>, _>>()?;
        Ok((FileListId::new(), SerializableFileList { files }))
    }

    /// <https://html.spec.whatwg.org/multipage/#deserialization-steps>
    fn deserialize(
        cx: &mut JSContext,
        owner: &GlobalScope,
        serialized: SerializableFileList,
    ) -> Result<DomRoot<Self>, ()> {
        let files = serialized
            .files
            .into_iter()
            .map(|file| File::deserialize(cx, owner, file))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(FileList::new_in_global(owner, files, CanGc::from_cx(cx)))
    }

    fn serialized_storage<'a>(
        reader: StructuredData<'a, '_>,
    ) -> &'a mut Option<rustc_hash::FxHashMap<FileListId, Self::Data>> {
        match reader {
            StructuredData::Reader(r) => &mut r.file_lists,
            StructuredData::Writer(w) => &mut w.file_lists,
        }
    }
}

impl FileListMethods<crate::DomTypeHolder> for FileList {
    /// <https://w3c.github.io/FileAPI/#dfn-length>
    fn Length(&self) -> u32 {
        match &self.source {
            FileListSource::Snapshot(files) => files.len() as u32,
            FileListSource::DataTransfer(store) => store
                .borrow()
                .as_ref()
                .map_or(0, |store| store.files().count() as u32),
        }
    }

    /// <https://w3c.github.io/FileAPI/#dfn-item>
    fn Item(&self, index: u32) -> Option<DomRoot<File>> {
        let index = index as usize;
        match &self.source {
            FileListSource::Snapshot(files) => files.get(index).map(Dom::as_rooted),
            FileListSource::DataTransfer(store) => store
                .borrow()
                .as_ref()?
                .files()
                .nth(index)
                .map(Dom::as_rooted),
        }
    }

    // check-tidy: no specs after this line
    fn IndexedGetter(&self, index: u32) -> Option<DomRoot<File>> {
        self.Item(index)
    }
}
