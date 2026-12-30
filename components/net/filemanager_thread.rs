/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use embedder_traits::{
    EmbedderControlId, EmbedderControlResponse, FilePickerRequest, GenericEmbedderProxy,
    SelectedFile,
};
use headers::{ContentLength, ContentRange, HeaderMapExt};
use http::{HeaderValue, header};
use ipc_channel::ipc::IpcSender;
use log::warn;
use net_traits::blob_url_store::{BlobBuf, BlobTokenCommunicator, BlobURLStoreError};
use net_traits::filemanager_thread::{
    FileManagerResult, FileManagerThreadError, FileManagerThreadMsg, FileTokenCheck,
    GetTokenForFileReply, ReadFileProgress, RelativePos,
};
use net_traits::response::{Response, ResponseBody};
use parking_lot::{Mutex, RwLock};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_arc::Arc as ServoArc;
use servo_base::generic_channel::GenericSender;
use servo_url::ImmutableOrigin;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::mpsc::UnboundedSender as TokioSender;
use tokio::task::yield_now;
use uuid::Uuid;

use crate::async_runtime::spawn_task;
use crate::embedder::NetToEmbedderMsg;
use crate::fetch::methods::{CancellationListener, Data};

pub const FILE_CHUNK_SIZE: usize = 32768; // 32 KB

/// FileManagerStore's entry
struct FileStoreEntry {
    /// Origin of the entry's "creator"
    origin: ImmutableOrigin,
    /// Backend implementation
    file_impl: FileImpl,
    script_owned: bool,
    /// UUIDs only become valid blob URIs when explicitly requested
    /// by the user with createObjectURL. Validity can be revoked as well.
    /// (The UUID is the one that maps to this entry in `FileManagerStore`)
    is_valid_url: bool,
    /// UUIDs of fetch instances that acquired an interest in this file,
    /// when the url was still valid.
    outstanding_tokens: FxHashSet<Uuid>,
}

impl FileStoreEntry {
    fn unused(&self) -> bool {
        !self.script_owned && !self.is_valid_url && self.outstanding_tokens.is_empty()
    }
}

/// Each URL owns its interval and MIME type independently of its parent URL.
#[derive(Clone)]
struct FileImpl {
    source: FileSource,
    range: Range<usize>,
    type_string: String,
}

#[derive(Clone)]
enum FileSource {
    Disk(PathBuf),
    Memory(Arc<Vec<u8>>),
}

#[derive(Clone)]
pub struct FileManager {
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    store: Arc<FileManagerStore>,
    blob_token_communicator: Arc<Mutex<BlobTokenCommunicator>>,
}

impl FileManager {
    pub fn new(
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        blob_token_communicator: Arc<Mutex<BlobTokenCommunicator>>,
    ) -> FileManager {
        FileManager {
            embedder_proxy,
            store: Arc::new(FileManagerStore::new()),
            blob_token_communicator,
        }
    }

    fn read_file(
        &self,
        sender: IpcSender<FileManagerResult<ReadFileProgress>>,
        id: Uuid,
        origin: ImmutableOrigin,
    ) {
        let store = self.store.clone();
        spawn_task(async move {
            if let Err(e) = store.try_read_file(&sender, id, origin).await {
                let _ = sender.send(Err(FileManagerThreadError::BlobURLStoreError(e)));
            }
        });
    }

    pub(crate) fn get_token_for_file(&self, file_id: &Uuid, allow_revoked: bool) -> FileTokenCheck {
        self.store.get_token_for_file(file_id, allow_revoked)
    }

    pub(crate) fn invalidate_token(&self, token: &FileTokenCheck, file_id: &Uuid) {
        self.store.invalidate_token(token, file_id);
    }

    pub fn promote_memory(
        &self,
        id: Uuid,
        blob_buf: BlobBuf,
        set_valid: bool,
        origin: ImmutableOrigin,
    ) {
        self.store.promote_memory(id, blob_buf, set_valid, origin);
    }

    /// Message handler
    pub fn handle(&self, msg: FileManagerThreadMsg) {
        match msg {
            FileManagerThreadMsg::SelectFiles(control_id, file_picker_request, response_sender) => {
                let store = self.store.clone();
                let embedder = self.embedder_proxy.clone();
                spawn_task(async move {
                    let embedder_control_msg = store
                        .select_files(control_id, file_picker_request, embedder)
                        .await;
                    response_sender.send(embedder_control_msg).unwrap();
                });
            },
            FileManagerThreadMsg::ReadFile(sender, id, origin) => {
                self.read_file(sender, id, origin);
            },
            FileManagerThreadMsg::PromoteMemory(id, blob_buf, set_valid, origin) => {
                self.promote_memory(id, blob_buf, set_valid, origin);
            },
            FileManagerThreadMsg::AddSlicedURLEntry(id, rel_pos, mime, sender, origin) => {
                self.store
                    .add_sliced_url_entry(id, rel_pos, mime, sender, origin);
            },
            FileManagerThreadMsg::DecRef(id, origin, sender) => {
                let _ = sender.send(self.store.dec_ref(&id, &origin));
            },
            FileManagerThreadMsg::ReleaseBlobResources { files, urls, origin } => {
                for id in urls {
                    let _ = self.store.set_blob_url_validity(false, &id, &origin);
                }
                for id in files {
                    let _ = self.store.dec_ref(&id, &origin);
                }
            },
            FileManagerThreadMsg::RevokeBlobURL(id, origin, sender) => {
                let _ = sender.send(self.store.set_blob_url_validity(false, &id, &origin));
            },
            FileManagerThreadMsg::CreateBlobURL(source, id, origin) => {
                if let Ok(file_impl) =
                    self.store
                        .get_impl(&source, &FileTokenCheck::NotRequired, &origin)
                {
                    self.store.insert(
                        id,
                        FileStoreEntry {
                            origin,
                            file_impl,
                            script_owned: false,
                            is_valid_url: true,
                            outstanding_tokens: Default::default(),
                        },
                    );
                }
            },
            FileManagerThreadMsg::GetTokenForFile(id, _origin, sender) => {
                let token = match self.get_token_for_file(&id, false) {
                    FileTokenCheck::Required(token) => Some(token),
                    _ => None,
                };

                let communicator = self.blob_token_communicator.lock();
                let _ = sender.send(GetTokenForFileReply {
                    token,
                    revoke_sender: communicator.revoke_sender.clone(),
                    refresh_sender: communicator.refresh_token_sender.clone(),
                });
            },
            FileManagerThreadMsg::RevokeTokenForFile(token, id) => {
                self.invalidate_token(&FileTokenCheck::Required(token), &id);
            },
        }
    }

    pub fn fetch_file_in_chunks(
        &self,
        done_sender: &mut TokioSender<Data>,
        mut reader: BufReader<File>,
        res_body: ServoArc<Mutex<ResponseBody>>,
        cancellation_listener: Arc<CancellationListener>,
        range: RelativePos,
    ) {
        let done_sender = done_sender.clone();
        spawn_task(async move {
            loop {
                if cancellation_listener.cancelled() {
                    *res_body.lock() = ResponseBody::Done(vec![]);
                    let _ = done_sender.send(Data::Cancelled);
                    return;
                }
                let length = {
                    let buffer = reader.fill_buf().unwrap().to_vec();
                    let mut buffer_len = buffer.len();
                    if let ResponseBody::Receiving(ref mut body) = *res_body.lock() {
                        let offset = usize::min(
                            {
                                if let Some(end) = range.end {
                                    // HTTP Range requests are specified with closed ranges,
                                    // while Rust uses half-open ranges. We add +1 here so
                                    // we don't skip the last requested byte.
                                    let remaining_bytes =
                                        end as usize - range.start as usize - body.len() + 1;
                                    if remaining_bytes <= FILE_CHUNK_SIZE {
                                        // This is the last chunk so we set buffer
                                        // len to 0 to break the reading loop.
                                        buffer_len = 0;
                                        remaining_bytes
                                    } else {
                                        FILE_CHUNK_SIZE
                                    }
                                } else {
                                    FILE_CHUNK_SIZE
                                }
                            },
                            buffer.len(),
                        );
                        let chunk = &buffer[0..offset];
                        body.extend_from_slice(chunk);
                        let _ = done_sender.send(Data::Payload(chunk.to_vec()));
                    }
                    buffer_len
                };
                if length == 0 {
                    let mut body = res_body.lock();
                    let completed_body = match *body {
                        ResponseBody::Receiving(ref mut body) => std::mem::take(body),
                        _ => vec![],
                    };
                    *body = ResponseBody::Done(completed_body);
                    let _ = done_sender.send(Data::Done);
                    break;
                }
                reader.consume(length);
                yield_now().await
            }
        });
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn fetch_file(
        &self,
        done_sender: &mut TokioSender<Data>,
        cancellation_listener: Arc<CancellationListener>,
        id: Uuid,
        file_token: &FileTokenCheck,
        origin: ImmutableOrigin,
        response: &mut Response,
        range_header: Option<&HeaderValue>,
    ) -> Result<(), BlobURLStoreError> {
        let file_impl = self.store.get_impl(&id, file_token, &origin)?;
        let source = file_impl.range;
        let range = if let Some(header) = range_header {
            let bytes = blob_range(header, source.len()).ok_or(BlobURLStoreError::InvalidRange)?;
            let content_range =
                ContentRange::bytes(bytes.start as u64..bytes.end as u64, source.len() as u64)
                    .map_err(|_| BlobURLStoreError::InvalidRange)?;
            response.headers.typed_insert(content_range);
            source.start + bytes.start..source.start + bytes.end
        } else {
            source
        };
        response
            .headers
            .typed_insert(ContentLength(range.len() as u64));
        let content_type = HeaderValue::from_str(&file_impl.type_string)
            .map_err(|_| BlobURLStoreError::InvalidEntry)?;
        response.headers.insert(header::CONTENT_TYPE, content_type);
        match file_impl.source {
            FileSource::Memory(bytes) => {
                let _ = done_sender.send(Data::Payload(bytes[range].to_vec()));
                let _ = done_sender.send(Data::Done);

                Ok(())
            },
            FileSource::Disk(path) => {
                /* XXX: Snapshot state check (optional) https://w3c.github.io/FileAPI/#snapshot-state.
                        Concretely, here we create another file, and this file might not
                        has the same underlying file state (meta-info plus content) as the time
                        create_entry is called.
                */

                let file =
                    File::open(path).map_err(|e| BlobURLStoreError::External(e.to_string()))?;
                let mut reader = BufReader::with_capacity(FILE_CHUNK_SIZE, file);
                if reader.seek(SeekFrom::Start(range.start as u64)).is_err() {
                    return Err(BlobURLStoreError::External(
                        "Unexpected method for blob".into(),
                    ));
                }

                if range.is_empty() {
                    *response.body.lock() = ResponseBody::Done(Vec::new());
                    let _ = done_sender.send(Data::Done);
                    return Ok(());
                }

                self.fetch_file_in_chunks(
                    &mut done_sender.clone(),
                    reader,
                    response.body.clone(),
                    cancellation_listener,
                    RelativePos::from_opts(Some(range.start as i64), Some((range.end - 1) as i64)),
                );

                Ok(())
            },
        }
    }
}

/// Fetch parses one range, with HTTP whitespace allowed around the separators.
/// Convert the inclusive last byte to a half-open interval exactly once.
fn blob_range(header: &HeaderValue, size: usize) -> Option<Range<usize>> {
    fn number(value: &str) -> Option<usize> {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some(value.parse().unwrap_or(usize::MAX))
    }
    let (unit, bounds) = header.to_str().ok()?.split_once('=')?;
    if !unit
        .trim_end_matches([' ', '\t'])
        .eq_ignore_ascii_case("bytes")
    {
        return None;
    }
    let (start, end) = bounds.split_once('-')?;
    let start = start.trim_matches([' ', '\t']);
    let end = end.trim_start_matches([' ', '\t']);
    let range = if start.is_empty() {
        size.saturating_sub(number(end)?)..size
    } else {
        let start = number(start)?;
        let end = if end.is_empty() {
            size
        } else {
            number(end)?.saturating_add(1).min(size)
        };
        start..end
    };
    (!range.is_empty()).then_some(range)
}

/// File manager's data store. It maintains a thread-safe mapping
/// from FileID to FileStoreEntry which might have different backend implementation.
/// Access to the content is encapsulated as methods of this struct.
struct FileManagerStore {
    entries: RwLock<FxHashMap<Uuid, FileStoreEntry>>,
}

impl FileManagerStore {
    fn new() -> Self {
        FileManagerStore {
            entries: RwLock::new(FxHashMap::default()),
        }
    }

    /// Copy out the file backend implementation content
    fn get_impl(
        &self,
        id: &Uuid,
        file_token: &FileTokenCheck,
        origin_in: &ImmutableOrigin,
    ) -> Result<FileImpl, BlobURLStoreError> {
        match self.entries.read().get(id) {
            Some(entry) => {
                if *origin_in != entry.origin {
                    Err(BlobURLStoreError::InvalidOrigin)
                } else {
                    match file_token {
                        FileTokenCheck::NotRequired => Ok(entry.file_impl.clone()),
                        FileTokenCheck::Required(token) => {
                            if entry.outstanding_tokens.contains(token) {
                                return Ok(entry.file_impl.clone());
                            }
                            Err(BlobURLStoreError::InvalidFileID)
                        },
                        FileTokenCheck::ShouldFail => Err(BlobURLStoreError::InvalidFileID),
                    }
                }
            },
            None => Err(BlobURLStoreError::InvalidFileID),
        }
    }

    fn invalidate_token(&self, token: &FileTokenCheck, file_id: &Uuid) {
        if let FileTokenCheck::Required(token) = token {
            let mut entries = self.entries.write();
            if let Some(entry) = entries.get_mut(file_id) {
                entry.outstanding_tokens.remove(token);

                if entry.unused() {
                    entries.remove(file_id);
                }
            }
        }
    }

    pub(crate) fn get_token_for_file(&self, file_id: &Uuid, allow_revoked: bool) -> FileTokenCheck {
        let mut entries = self.entries.write();
        if let Some(entry) = entries.get_mut(file_id) {
            if !allow_revoked && !entry.is_valid_url {
                log::warn!("Refusing to grant token for revoked blob url: {file_id:?}");
                return FileTokenCheck::ShouldFail;
            }
            let token = Uuid::new_v4();
            entry.outstanding_tokens.insert(token);
            return FileTokenCheck::Required(token);
        }
        FileTokenCheck::ShouldFail
    }

    fn insert(&self, id: Uuid, entry: FileStoreEntry) {
        self.entries.write().insert(id, entry);
    }

    fn remove(&self, id: &Uuid) {
        self.entries.write().remove(id);
    }

    fn add_sliced_url_entry(
        &self,
        parent_id: Uuid,
        rel_pos: RelativePos,
        type_string: String,
        sender: GenericSender<Result<Uuid, BlobURLStoreError>>,
        origin_in: ImmutableOrigin,
    ) {
        match self.get_impl(&parent_id, &FileTokenCheck::NotRequired, &origin_in) {
            Ok(mut file_impl) => {
                let start = file_impl.range.start;
                let child = rel_pos.to_abs_range(file_impl.range.len());
                file_impl.range = start + child.start..start + child.end;
                file_impl.type_string = type_string;
                let new_id = Uuid::new_v4();
                self.insert(
                    new_id,
                    FileStoreEntry {
                        origin: origin_in,
                        file_impl,
                        script_owned: true,
                        is_valid_url: true,
                        outstanding_tokens: Default::default(),
                    },
                );

                // We assume that the returned id will be held by BlobImpl::File
                let _ = sender.send(Ok(new_id));
            },
            Err(e) => {
                let _ = sender.send(Err(e));
            },
        }
    }

    async fn select_files(
        &self,
        control_id: EmbedderControlId,
        file_picker_request: FilePickerRequest,
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    ) -> EmbedderControlResponse {
        let (sender, receiver) = tokio::sync::oneshot::channel();

        let origin = file_picker_request.origin.clone();
        embedder_proxy.send(NetToEmbedderMsg::SelectFiles(
            control_id,
            file_picker_request,
            sender,
        ));

        let paths = match receiver.await {
            Ok(Some(result)) => result,
            Ok(None) => {
                return EmbedderControlResponse::FilePicker(None);
            },
            Err(error) => {
                warn!("Failed to receive files from embedder ({:?}).", error);
                return EmbedderControlResponse::FilePicker(None);
            },
        };

        let mut failed = false;
        let files: Vec<_> = paths
            .into_iter()
            .filter_map(|path| match self.create_entry(&path, origin.clone()) {
                Ok(entry) => Some(entry),
                Err(error) => {
                    failed = true;
                    warn!("Failed to create entry for selected file: {error:?}");
                    None
                },
            })
            .collect();

        // From <https://w3c.github.io/webdriver/#dfn-element-send-keys>:
        //
        // > Step 8.5: Verify that each file given by the user exists. If any do not,
        // > return error with error code invalid argument.
        //
        // WebDriver expects that if any of the files isn't found we don't select any files.
        if failed {
            for file in files.iter() {
                self.remove(&file.id);
            }
            return EmbedderControlResponse::FilePicker(Some(Vec::new()));
        }

        EmbedderControlResponse::FilePicker(Some(files))
    }

    fn create_entry(
        &self,
        file_path: &Path,
        origin: ImmutableOrigin,
    ) -> Result<SelectedFile, FileManagerThreadError> {
        use net_traits::filemanager_thread::FileManagerThreadError::FileSystemError;

        let metadata = file_path
            .metadata()
            .map_err(|e| FileSystemError(e.to_string()))?;
        let modified = metadata
            .modified()
            .map_err(|e| FileSystemError(e.to_string()))?;
        let file_size = metadata.len();
        let file_name = file_path
            .file_name()
            .ok_or(FileSystemError("Invalid filepath".to_string()))?;

        let filename_path = Path::new(file_name);
        let type_string = mime_guess::from_path(filename_path)
            .first_raw()
            .unwrap_or("")
            .to_owned();
        let file_impl = FileImpl {
            source: FileSource::Disk(file_path.to_path_buf()),
            range: 0..usize::try_from(file_size)
                .map_err(|_| FileSystemError("File too large".into()))?,
            type_string: type_string.clone(),
        };

        let id = Uuid::new_v4();

        self.insert(
            id,
            FileStoreEntry {
                origin,
                file_impl,
                script_owned: true,
                // Invalid here since create_entry is called by file selection
                is_valid_url: false,
                outstanding_tokens: Default::default(),
            },
        );

        Ok(SelectedFile {
            id,
            filename: filename_path.to_path_buf(),
            modified,
            size: file_size,
            type_string,
        })
    }

    async fn try_read_file(
        &self,
        sender: &IpcSender<FileManagerResult<ReadFileProgress>>,
        id: Uuid,
        origin_in: ImmutableOrigin,
    ) -> Result<(), BlobURLStoreError> {
        let FileImpl {
            source,
            range,
            type_string,
        } = self.get_impl(&id, &FileTokenCheck::NotRequired, &origin_in)?;
        match source {
            FileSource::Memory(bytes) => {
                let buf = BlobBuf {
                    filename: None,
                    type_string,
                    size: range.len() as u64,
                    bytes: bytes[range].to_vec(),
                };

                let _ = sender.send(Ok(ReadFileProgress::Meta(buf)));
                let _ = sender.send(Ok(ReadFileProgress::EOF));

                Ok(())
            },
            FileSource::Disk(path) => {
                /* XXX: Snapshot state check (optional) https://w3c.github.io/FileAPI/#snapshot-state.
                        Concretely, here we create another file, and this file might not
                        has the same underlying file state (meta-info plus content) as the time
                        create_entry is called.
                */

                let opt_filename = path
                    .file_name()
                    .and_then(|osstr| osstr.to_str())
                    .map(|s| s.to_string());

                let mut file = tokio::fs::File::open(path)
                    .await
                    .map_err(|e| BlobURLStoreError::External(e.to_string()))?;
                let seeked_start = file
                    .seek(SeekFrom::Start(range.start as u64))
                    .await
                    .map_err(|e| BlobURLStoreError::External(e.to_string()))?;

                if seeked_start == (range.start as u64) {
                    read_file_in_chunks(sender, file, range.len(), opt_filename, type_string).await;
                    Ok(())
                } else {
                    Err(BlobURLStoreError::InvalidEntry)
                }
            },
        }
    }

    fn dec_ref(&self, id: &Uuid, origin_in: &ImmutableOrigin) -> Result<(), BlobURLStoreError> {
        self.update_entry(id, origin_in, |entry| entry.script_owned = false)
    }

    fn update_entry(
        &self,
        id: &Uuid,
        origin: &ImmutableOrigin,
        update: impl FnOnce(&mut FileStoreEntry),
    ) -> Result<(), BlobURLStoreError> {
        let mut entries = self.entries.write();
        let entry = entries
            .get_mut(id)
            .ok_or(BlobURLStoreError::InvalidFileID)?;
        if entry.origin != *origin {
            return Err(BlobURLStoreError::InvalidOrigin);
        }
        update(entry);
        if entry.unused() {
            entries.remove(id);
        }

        Ok(())
    }

    fn promote_memory(
        &self,
        id: Uuid,
        blob_buf: BlobBuf,
        set_valid: bool,
        origin: ImmutableOrigin,
    ) {
        self.insert(
            id,
            FileStoreEntry {
                origin,
                file_impl: FileImpl {
                    range: 0..blob_buf.bytes.len(),
                    source: FileSource::Memory(Arc::new(blob_buf.bytes)),
                    type_string: blob_buf.type_string,
                },
                script_owned: true,
                is_valid_url: set_valid,
                outstanding_tokens: Default::default(),
            },
        );
    }

    fn set_blob_url_validity(
        &self,
        validity: bool,
        id: &Uuid,
        origin_in: &ImmutableOrigin,
    ) -> Result<(), BlobURLStoreError> {
        self.update_entry(id, origin_in, |entry| entry.is_valid_url = validity)
    }
}

async fn read_file_in_chunks(
    sender: &IpcSender<FileManagerResult<ReadFileProgress>>,
    file: tokio::fs::File,
    size: usize,
    opt_filename: Option<String>,
    type_string: String,
) {
    let mut file = file.take(size as u64);
    // First chunk
    let mut buf = vec![0; FILE_CHUNK_SIZE.min(size)];
    match file.read(&mut buf).await {
        Ok(n) => {
            buf.truncate(n);
            let blob_buf = BlobBuf {
                filename: opt_filename,
                type_string,
                size: size as u64,
                bytes: buf,
            };
            let _ = sender.send(Ok(ReadFileProgress::Meta(blob_buf)));
        },
        Err(e) => {
            let _ = sender.send(Err(FileManagerThreadError::FileSystemError(e.to_string())));
            return;
        },
    }

    // Send the remaining chunks
    loop {
        let mut buf = vec![0; FILE_CHUNK_SIZE];
        match file.read(&mut buf).await {
            Ok(0) => {
                let _ = sender.send(Ok(ReadFileProgress::EOF));
                return;
            },
            Ok(n) => {
                buf.truncate(n);
                let _ = sender.send(Ok(ReadFileProgress::Partial(buf)));
            },
            Err(e) => {
                let _ = sender.send(Err(FileManagerThreadError::FileSystemError(e.to_string())));
                return;
            },
        }
    }
}
