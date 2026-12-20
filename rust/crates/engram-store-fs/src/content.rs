//! The content role on files: runs of sealed bytes under names minted by
//! the data plane, the slots of uploads in progress beside them, and the
//! clear bytes an earlier program kept under their digest, read only.
//!
//! A run is written to a temporary file in the directory of runs and
//! renamed into place when it is finished, so its name appears only with
//! all of it behind it. An upload's slot is a directory holding its note
//! and its parts; a part is written under a temporary name and linked to
//! its own, so a part that is there is whole and a second writer never
//! replaces one.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write as _};
use std::path::PathBuf;
use std::time::SystemTime;

use async_trait::async_trait;
use engram_contract::{Digest, TenantId};
use engram_data::ports::{BlobId, BlobSink, BlobStore, ContentError, UploadSlot};

use crate::{off_thread, tenant_dir_name};

#[derive(Clone, Debug)]
pub struct FileContent {
    root: PathBuf,
}

impl FileContent {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Run work on the tenant's content directory, off the runtime's
    /// threads.
    async fn run<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(PathBuf) -> Result<T, ContentError> + Send + 'static,
    ) -> Result<T, ContentError> {
        let name = tenant_dir_name(tenant).map_err(ContentError::Io)?;
        let content = self.root.join(name).join("content");
        off_thread(ContentError::Io, move || work(content)).await
    }
}

/// The directory of runs under a tenant's content directory.
fn blobs_dir(content: &std::path::Path) -> PathBuf {
    content.join("blobs")
}

/// The directory of upload slots under a tenant's content directory.
fn uploads_dir(content: &std::path::Path) -> PathBuf {
    content.join("uploads")
}

/// The directory where an earlier program kept bytes under their digest.
fn legacy_dir(content: &std::path::Path) -> PathBuf {
    content.join("sha256")
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn content_io(error: std::io::Error) -> ContentError {
    ContentError::Io(error.to_string())
}

/// The hex name an earlier program gave the bytes of `digest`, when the
/// digest is one it could have named.
fn legacy_hex(digest: &Digest) -> Result<String, ContentError> {
    let text = digest.as_str();
    let hex = text
        .strip_prefix("sha256:")
        .filter(|rest| rest.len() == 64 && rest.chars().all(|c| c.is_ascii_hexdigit()))
        .ok_or_else(|| ContentError::Corrupt(format!("`{text}` is not sha256:<hex>")))?;
    Ok(hex.to_owned())
}

/// Write `bytes` to `target` so that the name appears only with all of
/// them behind it: a temporary file beside it, synced, renamed.
fn write_whole(target: &std::path::Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    let dir = target
        .parent()
        .ok_or_else(|| std::io::Error::other("the path has no directory"))?;
    let staging = dir.join(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    let written = (|| {
        let mut file = File::create(&staging)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&staging, target)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&staging);
    }
    written
}

/// A run of bytes being written: a temporary file beside the runs, renamed
/// to its own name when it is finished. Dropped unfinished, it is removed.
struct FileSink {
    file: Option<File>,
    temp: PathBuf,
    target: PathBuf,
    finished: bool,
}

impl Drop for FileSink {
    fn drop(&mut self) {
        self.file.take();
        if !self.finished {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

#[async_trait]
impl BlobSink for FileSink {
    async fn append(&mut self, bytes: &[u8]) -> Result<(), ContentError> {
        let mut file = self
            .file
            .take()
            .ok_or_else(|| ContentError::Io("the run was already finished".to_owned()))?;
        let bytes = bytes.to_vec();
        let returned = off_thread(ContentError::Io, move || {
            file.write_all(&bytes).map_err(content_io)?;
            Ok(file)
        })
        .await;
        match returned {
            Ok(file) => {
                self.file = Some(file);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn finish(mut self: Box<Self>) -> Result<(), ContentError> {
        let file = self
            .file
            .take()
            .ok_or_else(|| ContentError::Io("the run was already finished".to_owned()))?;
        let (temp, target) = (self.temp.clone(), self.target.clone());
        off_thread(ContentError::Io, move || {
            file.sync_all().map_err(content_io)?;
            drop(file);
            fs::rename(&temp, &target).map_err(content_io)
        })
        .await?;
        self.finished = true;
        Ok(())
    }
}

#[async_trait]
impl BlobStore for FileContent {
    async fn create(
        &self,
        tenant: &TenantId,
        blob: &BlobId,
    ) -> Result<Box<dyn BlobSink>, ContentError> {
        let blob = blob.clone();
        self.run(tenant, move |content| {
            let dir = blobs_dir(&content);
            fs::create_dir_all(&dir).map_err(content_io)?;
            let temp = dir.join(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
            let target = dir.join(blob.as_str());
            let file = File::create(&temp).map_err(content_io)?;
            let sink: Box<dyn BlobSink> = Box::new(FileSink {
                file: Some(file),
                temp,
                target,
                finished: false,
            });
            Ok(sink)
        })
        .await
    }

    async fn stored_len(
        &self,
        tenant: &TenantId,
        blob: &BlobId,
    ) -> Result<Option<u64>, ContentError> {
        let blob = blob.clone();
        self.run(tenant, move |content| {
            match fs::metadata(blobs_dir(&content).join(blob.as_str())) {
                Ok(metadata) => Ok(Some(metadata.len())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(content_io(error)),
            }
        })
        .await
    }

    async fn read_at(
        &self,
        tenant: &TenantId,
        blob: &BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ContentError> {
        let blob = blob.clone();
        self.run(tenant, move |content| {
            let path = blobs_dir(&content).join(blob.as_str());
            let mut file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ContentError::Missing);
                }
                Err(error) => return Err(content_io(error)),
            };
            file.seek(std::io::SeekFrom::Start(offset))
                .map_err(content_io)?;
            let mut buffer = Vec::new();
            file.take(len)
                .read_to_end(&mut buffer)
                .map_err(content_io)?;
            Ok(buffer)
        })
        .await
    }

    async fn remove(&self, tenant: &TenantId, blob: &BlobId) -> Result<(), ContentError> {
        let blob = blob.clone();
        self.run(tenant, move |content| {
            match fs::remove_file(blobs_dir(&content).join(blob.as_str())) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(content_io(error)),
            }
        })
        .await
    }

    async fn list_blobs(
        &self,
        tenant: &TenantId,
    ) -> Result<Vec<(BlobId, SystemTime)>, ContentError> {
        self.run(tenant, move |content| {
            let dir = blobs_dir(&content);
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(content_io(error)),
            };
            let mut found = Vec::new();
            for entry in entries {
                let entry = entry.map_err(content_io)?;
                if !entry.file_type().map_err(content_io)?.is_file() {
                    continue;
                }
                let Some(blob) = entry.file_name().to_str().and_then(BlobId::new) else {
                    continue;
                };
                let modified = match entry.metadata().and_then(|metadata| metadata.modified()) {
                    Ok(modified) => modified,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(content_io(error)),
                };
                found.push((blob, modified));
            }
            found.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
            Ok(found)
        })
        .await
    }

    async fn note_upload(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
        note: &[u8],
    ) -> Result<(), ContentError> {
        let (slot, note) = (slot.clone(), note.to_vec());
        self.run(tenant, move |content| {
            let dir = uploads_dir(&content).join(slot.as_str());
            fs::create_dir_all(&dir).map_err(content_io)?;
            write_whole(&dir.join("note"), &note).map_err(content_io)
        })
        .await
    }

    async fn upload_note(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
    ) -> Result<Option<Vec<u8>>, ContentError> {
        let slot = slot.clone();
        self.run(tenant, move |content| {
            let path = uploads_dir(&content).join(slot.as_str()).join("note");
            match fs::read(&path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(content_io(error)),
            }
        })
        .await
    }

    async fn parts(&self, tenant: &TenantId, slot: &UploadSlot) -> Result<Vec<u64>, ContentError> {
        let slot = slot.clone();
        self.run(tenant, move |content| {
            let dir = uploads_dir(&content).join(slot.as_str());
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(content_io(error)),
            };
            let mut parts = Vec::new();
            for entry in entries {
                let entry = entry.map_err(content_io)?;
                let name = entry.file_name();
                if let Some(part) = name
                    .to_str()
                    .and_then(|name| name.strip_prefix("part-"))
                    .and_then(|number| number.parse::<u64>().ok())
                {
                    parts.push(part);
                }
            }
            parts.sort_unstable();
            Ok(parts)
        })
        .await
    }

    async fn put_part(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
        part: u64,
        bytes: &[u8],
    ) -> Result<bool, ContentError> {
        let (slot, bytes) = (slot.clone(), bytes.to_vec());
        self.run(tenant, move |content| {
            let dir = uploads_dir(&content).join(slot.as_str());
            fs::create_dir_all(&dir).map_err(content_io)?;
            let target = dir.join(format!("part-{part}"));
            if target.exists() {
                return Ok(false);
            }
            let staging = dir.join(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
            let written = (|| -> Result<(), std::io::Error> {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&staging)?;
                file.write_all(&bytes)?;
                file.sync_all()?;
                fs::hard_link(&staging, &target)
            })();
            let _ = fs::remove_file(&staging);
            match written {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                Err(error) => Err(content_io(error)),
            }
        })
        .await
    }

    async fn read_part(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
        part: u64,
    ) -> Result<Option<Vec<u8>>, ContentError> {
        let slot = slot.clone();
        self.run(tenant, move |content| {
            let path = uploads_dir(&content)
                .join(slot.as_str())
                .join(format!("part-{part}"));
            match fs::read(&path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(content_io(error)),
            }
        })
        .await
    }

    async fn drop_parts(&self, tenant: &TenantId, slot: &UploadSlot) -> Result<(), ContentError> {
        let slot = slot.clone();
        self.run(tenant, move |content| {
            let dir = uploads_dir(&content).join(slot.as_str());
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(content_io(error)),
            };
            for entry in entries {
                let entry = entry.map_err(content_io)?;
                let name = entry.file_name();
                if name.to_str().is_some_and(|name| name.starts_with("part-")) {
                    fs::remove_file(entry.path()).map_err(content_io)?;
                }
            }
            Ok(())
        })
        .await
    }

    async fn drop_upload(&self, tenant: &TenantId, slot: &UploadSlot) -> Result<(), ContentError> {
        let slot = slot.clone();
        self.run(tenant, move |content| {
            let dir = uploads_dir(&content).join(slot.as_str());
            match fs::remove_dir_all(&dir) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(content_io(error)),
            }
        })
        .await
    }

    async fn untouched(
        &self,
        tenant: &TenantId,
        before: SystemTime,
    ) -> Result<Vec<UploadSlot>, ContentError> {
        self.run(tenant, move |content| {
            let uploads = uploads_dir(&content);
            let entries = match fs::read_dir(&uploads) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(content_io(error)),
            };
            let mut stale = Vec::new();
            for entry in entries {
                let entry = entry.map_err(content_io)?;
                if !entry.file_type().map_err(content_io)?.is_dir() {
                    continue;
                }
                let dir = entry.path();
                let Some(slot) = entry.file_name().to_str().and_then(UploadSlot::new) else {
                    continue;
                };
                if last_touched(&dir)? < before {
                    stale.push(slot);
                }
            }
            Ok(stale)
        })
        .await
    }

    async fn legacy_len(
        &self,
        tenant: &TenantId,
        digest: &Digest,
    ) -> Result<Option<u64>, ContentError> {
        let name = tenant_dir_name(tenant).map_err(ContentError::Io)?;
        let path = legacy_dir(&self.root.join(name).join("content")).join(legacy_hex(digest)?);
        off_thread(ContentError::Io, move || match fs::metadata(&path) {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(content_io(error)),
        })
        .await
    }

    async fn legacy_read(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ContentError> {
        let name = tenant_dir_name(tenant).map_err(ContentError::Io)?;
        let path = legacy_dir(&self.root.join(name).join("content")).join(legacy_hex(digest)?);
        off_thread(ContentError::Io, move || {
            let mut file = match File::open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ContentError::Missing);
                }
                Err(error) => return Err(content_io(error)),
            };
            file.seek(std::io::SeekFrom::Start(offset))
                .map_err(content_io)?;
            let mut buffer = Vec::new();
            file.take(len)
                .read_to_end(&mut buffer)
                .map_err(content_io)?;
            Ok(buffer)
        })
        .await
    }
}

/// When anything in an upload's directory was last written.
fn last_touched(dir: &std::path::Path) -> Result<SystemTime, ContentError> {
    let mut latest = fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .map_err(content_io)?;
    for entry in fs::read_dir(dir).map_err(content_io)? {
        let modified = entry
            .and_then(|entry| entry.metadata())
            .and_then(|metadata| metadata.modified())
            .map_err(content_io)?;
        latest = latest.max(modified);
    }
    Ok(latest)
}
