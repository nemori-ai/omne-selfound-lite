//! The content role on files: bytes under their digest, and uploads in
//! parts beside them until the whole has been checked.

use std::fs::{self, File};
use std::io::{Read, Seek, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use engram_contract::{Digest, TenantId};
use engram_data::offset;
use engram_data::ports::{Begun, ContentError, ContentStore, Upload, UploadId, UploadLimits};
use engram_data::record::Sha256Hex;
use serde::{Deserialize, Serialize};

use crate::{off_thread, tenant_dir_name};

#[derive(Clone, Debug)]
pub struct FileContent {
    files: Arc<ContentFiles>,
}

#[derive(Debug)]
struct ContentFiles {
    root: PathBuf,
    limits: UploadLimits,
}

impl FileContent {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_limits(root, UploadLimits::default())
    }

    /// A content store that keeps these bounds on uploads in parts.
    pub fn with_limits(root: impl Into<PathBuf>, limits: UploadLimits) -> Self {
        Self {
            files: Arc::new(ContentFiles {
                root: root.into(),
                limits,
            }),
        }
    }

    /// Run upload work, which is addressed by tenant alone, off the
    /// runtime's threads.
    async fn uploading<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        work: impl FnOnce(&ContentFiles, &TenantId) -> Result<T, ContentError> + Send + 'static,
    ) -> Result<T, ContentError> {
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        off_thread(ContentError::Io, move || work(&files, &tenant)).await
    }

    async fn run<T: Send + 'static>(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        work: impl FnOnce(&ContentFiles, &TenantId, &Digest) -> Result<T, ContentError> + Send + 'static,
    ) -> Result<T, ContentError> {
        let files = Arc::clone(&self.files);
        let tenant = tenant.clone();
        let digest = digest.clone();
        off_thread(ContentError::Io, move || work(&files, &tenant, &digest)).await
    }
}

#[async_trait]
impl ContentStore for FileContent {
    async fn has(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        size: u64,
    ) -> Result<bool, ContentError> {
        self.run(tenant, digest, move |files, tenant, digest| {
            files.has(tenant, digest, size)
        })
        .await
    }

    async fn put(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        bytes: &[u8],
    ) -> Result<(), ContentError> {
        let bytes = bytes.to_vec();
        self.run(tenant, digest, move |files, tenant, digest| {
            files.put(tenant, digest, &bytes)
        })
        .await
    }

    async fn size(&self, tenant: &TenantId, digest: &Digest) -> Result<Option<u64>, ContentError> {
        self.run(tenant, digest, ContentFiles::size).await
    }

    async fn verify(&self, tenant: &TenantId, digest: &Digest) -> Result<(), ContentError> {
        self.run(tenant, digest, ContentFiles::verify).await
    }

    async fn read_range(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, ContentError> {
        self.run(tenant, digest, move |files, tenant, digest| {
            files.read_range(tenant, digest, start, end)
        })
        .await
    }

    async fn begin_upload(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        size: u64,
    ) -> Result<Begun, ContentError> {
        self.run(tenant, digest, move |files, tenant, digest| {
            files.begin_upload(tenant, digest, size)
        })
        .await
    }

    async fn upload(&self, tenant: &TenantId, upload: &UploadId) -> Result<Upload, ContentError> {
        let upload = upload.clone();
        self.uploading(tenant, move |files, tenant| files.upload(tenant, &upload))
            .await
    }

    async fn put_part(
        &self,
        tenant: &TenantId,
        upload: &UploadId,
        part: u64,
        bytes: &[u8],
    ) -> Result<(), ContentError> {
        let upload = upload.clone();
        let bytes = bytes.to_vec();
        self.uploading(tenant, move |files, tenant| {
            files.put_part(tenant, &upload, part, &bytes)
        })
        .await
    }

    async fn complete_upload(
        &self,
        tenant: &TenantId,
        upload: &UploadId,
    ) -> Result<(), ContentError> {
        let upload = upload.clone();
        self.uploading(tenant, move |files, tenant| {
            files.complete_upload(tenant, &upload)
        })
        .await
    }

    async fn abort_upload(&self, tenant: &TenantId, upload: &UploadId) -> Result<(), ContentError> {
        let upload = upload.clone();
        self.uploading(tenant, move |files, tenant| {
            files.abort_upload(tenant, &upload)
        })
        .await
    }

    async fn expire_uploads(
        &self,
        tenant: &TenantId,
        now: SystemTime,
    ) -> Result<u64, ContentError> {
        self.uploading(tenant, move |files, tenant| {
            files.expire_uploads(tenant, now)
        })
        .await
    }
}

/// How many bytes of a file are held at a time while it is hashed or
/// copied.
const COPY_BUFFER_BYTES: usize = 1 << 20;

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn content_io(error: std::io::Error) -> ContentError {
    ContentError::Io(error.to_string())
}

/// The digest of a file's bytes, read a buffer at a time. `None` when the
/// file is not there.
fn digest_of_file(path: &std::path::Path) -> Result<Option<String>, ContentError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(content_io(error)),
    };
    let mut hasher = Sha256Hex::default();
    let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        let read = file.read(&mut buffer).map_err(content_io)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(Some(format!("sha256:{}", hasher.finish())))
}

/// Write `bytes` to `target` so that the name appears only with all of
/// them behind it: a temporary file beside it, synced, renamed.
fn write_whole(target: &std::path::Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    let dir = target
        .parent()
        .ok_or_else(|| std::io::Error::other("the path has no directory"))?;
    let staging = dir.join(format!("tmp-{}", uuid::Uuid::new_v4()));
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

/// What an upload directory records beside its parts.
#[derive(Debug, Serialize, Deserialize)]
struct UploadFile {
    /// The size of every part but the last, as it was when the upload was
    /// begun: an upload keeps its cut when the store's bound changes.
    part_bytes: u64,
}

/// An upload in progress, as its directory describes it.
#[derive(Debug)]
struct Open {
    dir: PathBuf,
    digest: Digest,
    size: u64,
    part_bytes: u64,
}

impl Open {
    /// How many parts the bytes are cut into.
    fn parts(&self) -> u64 {
        self.size.div_ceil(self.part_bytes)
    }

    /// How long part `part` is: full, or for the last one what remains.
    fn part_len(&self, part: u64) -> u64 {
        (self.size - part * self.part_bytes).min(self.part_bytes)
    }

    fn part_path(&self, part: u64) -> PathBuf {
        self.dir.join(format!("part-{part}"))
    }

    /// The numbers of the parts received, in order.
    fn received(&self) -> Result<Vec<u64>, ContentError> {
        let mut received = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(content_io)? {
            let name = entry.map_err(content_io)?.file_name();
            if let Some(part) = name
                .to_str()
                .and_then(|name| name.strip_prefix("part-"))
                .and_then(|number| number.parse::<u64>().ok())
            {
                received.push(part);
            }
        }
        received.sort_unstable();
        Ok(received)
    }
}

/// Where the upload an id names stands.
#[derive(Debug)]
enum UploadStanding {
    /// Nothing in progress goes by the id.
    Absent,
    InProgress(Open),
    /// The bytes the id is for are stored.
    Completed,
}

/// The id of the upload of `size` bytes that hash to `digest`. One digest
/// and size have one upload, so a sender that begins again finds the one
/// it left.
fn upload_id(hex: &str, size: u64) -> UploadId {
    UploadId::new(format!("{hex}-{size}"))
}

/// The digest and size an id was made from; `None` for a name this store
/// did not make.
fn upload_of(id: &UploadId) -> Option<(Digest, u64)> {
    let (hex, size) = id.as_str().split_once('-')?;
    let lowercase_hex = hex.len() == 64
        && hex
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    let parsed = size.parse::<u64>().ok()?;
    if !lowercase_hex || parsed.to_string() != size {
        return None;
    }
    let digest = Digest::try_from(format!("sha256:{hex}")).ok()?;
    Some((digest, parsed))
}

impl ContentFiles {
    fn uploads_dir(&self, tenant: &TenantId) -> Result<PathBuf, ContentError> {
        let name = tenant_dir_name(tenant).map_err(ContentError::Io)?;
        Ok(self.root.join(name).join("content").join("uploads"))
    }

    fn standing(&self, tenant: &TenantId, id: &UploadId) -> Result<UploadStanding, ContentError> {
        let Some((digest, size)) = upload_of(id) else {
            return Ok(UploadStanding::Absent);
        };
        if self.has(tenant, &digest, size)? {
            return Ok(UploadStanding::Completed);
        }
        let dir = self.uploads_dir(tenant)?.join(id.as_str());
        let recorded = match fs::read(dir.join("upload.json")) {
            Ok(bytes) => serde_json::from_slice::<UploadFile>(&bytes).ok(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(content_io(error)),
        };
        Ok(match recorded {
            Some(file) if file.part_bytes > 0 => UploadStanding::InProgress(Open {
                dir,
                digest,
                size,
                part_bytes: file.part_bytes,
            }),
            // A directory without a record of its cut is not an upload.
            _ => UploadStanding::Absent,
        })
    }

    fn begin_upload(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        size: u64,
    ) -> Result<Begun, ContentError> {
        let target = self.path_for(tenant, digest)?;
        if size > self.limits.total_bytes {
            return Err(ContentError::TooLarge {
                limit: self.limits.total_bytes,
            });
        }
        match self.size(tenant, digest)? {
            Some(stored) if stored == size => return Ok(Begun::Exists),
            Some(stored) => {
                return Err(ContentError::Corrupt(format!(
                    "the digest has {stored} bytes stored, not {size}"
                )));
            }
            None => {}
        }
        let hex = target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| ContentError::Io("the content path has no name".to_owned()))?;
        let id = upload_id(hex, size);
        let part_bytes = match self.standing(tenant, &id)? {
            UploadStanding::InProgress(open) => open.part_bytes,
            UploadStanding::Absent | UploadStanding::Completed => self.limits.part_bytes.max(1),
        };
        // Written on every begin: it makes the directory an upload, and it
        // counts as the sender touching it.
        let dir = self.uploads_dir(tenant)?.join(id.as_str());
        fs::create_dir_all(&dir).map_err(content_io)?;
        let record = serde_json::to_vec(&UploadFile { part_bytes })
            .expect("an upload record is serializable");
        write_whole(&dir.join("upload.json"), &record).map_err(content_io)?;
        let open = Open {
            dir,
            digest: digest.clone(),
            size,
            part_bytes,
        };
        Ok(Begun::InProgress(Upload {
            id,
            part_bytes,
            received: open.received()?,
        }))
    }

    fn upload(&self, tenant: &TenantId, id: &UploadId) -> Result<Upload, ContentError> {
        match self.standing(tenant, id)? {
            UploadStanding::Absent => Err(ContentError::UploadNotFound),
            UploadStanding::Completed => Err(ContentError::UploadCompleted),
            UploadStanding::InProgress(open) => Ok(Upload {
                id: id.clone(),
                part_bytes: open.part_bytes,
                received: open.received()?,
            }),
        }
    }

    fn put_part(
        &self,
        tenant: &TenantId,
        id: &UploadId,
        part: u64,
        bytes: &[u8],
    ) -> Result<(), ContentError> {
        let open = match self.standing(tenant, id)? {
            UploadStanding::Absent => return Err(ContentError::UploadNotFound),
            UploadStanding::Completed => return Err(ContentError::UploadCompleted),
            UploadStanding::InProgress(open) => open,
        };
        if part >= open.parts() {
            return Err(ContentError::PartRefused(format!(
                "part {part} is past the last part, {}",
                open.parts().saturating_sub(1)
            )));
        }
        let sent = offset::wire(bytes.len());
        if sent != open.part_len(part) {
            return Err(ContentError::PartRefused(format!(
                "part {part} is {} bytes, and {sent} were sent",
                open.part_len(part)
            )));
        }
        let target = open.part_path(part);
        match fs::read(&target) {
            Ok(held) if held == bytes => return Ok(()),
            Ok(_) => {
                return Err(ContentError::PartRefused(format!(
                    "part {part} was received with other bytes"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(content_io(error)),
        }
        write_whole(&target, bytes).map_err(content_io)
    }

    fn complete_upload(&self, tenant: &TenantId, id: &UploadId) -> Result<(), ContentError> {
        let open = match self.standing(tenant, id)? {
            UploadStanding::Absent => return Err(ContentError::UploadNotFound),
            UploadStanding::Completed => {
                // Parts left behind by a sender whose bytes arrived another
                // way have nothing more to wait for.
                let _ = fs::remove_dir_all(self.uploads_dir(tenant)?.join(id.as_str()));
                return Ok(());
            }
            UploadStanding::InProgress(open) => open,
        };
        let received = open.received()?;
        let missing: Vec<u64> = (0..open.parts())
            .filter(|part| received.binary_search(part).is_err())
            .collect();
        if !missing.is_empty() {
            return Err(ContentError::UploadIncomplete { missing });
        }
        let target = self.path_for(tenant, &open.digest)?;
        let content_dir = target
            .parent()
            .ok_or_else(|| ContentError::Io("the content path has no directory".to_owned()))?;
        fs::create_dir_all(content_dir).map_err(content_io)?;
        let staging = content_dir.join(format!("tmp-{}", uuid::Uuid::new_v4()));
        let joined = Self::join_parts(&open, &staging);
        let stored = match joined {
            // The whole is what the digest says: it gets the digest's name.
            Ok(()) => fs::rename(&staging, &target).map_err(content_io),
            Err(error) => Err(error),
        };
        if stored.is_err() {
            let _ = fs::remove_file(&staging);
        }
        // Stored, or not what it claimed to be: either way the upload is
        // over. Any other failure leaves it in progress, to be tried again.
        if matches!(stored, Ok(()) | Err(ContentError::Corrupt(_))) {
            fs::remove_dir_all(&open.dir).map_err(content_io)?;
        }
        stored
    }

    /// Put an upload's parts together in `staging`, synced, and check that
    /// the whole is the declared size and hashes to the declared digest.
    fn join_parts(open: &Open, staging: &std::path::Path) -> Result<(), ContentError> {
        let mut whole = File::create(staging).map_err(content_io)?;
        let mut hasher = Sha256Hex::default();
        let mut total = 0_u64;
        let mut buffer = vec![0u8; COPY_BUFFER_BYTES];
        for part in 0..open.parts() {
            let mut file = File::open(open.part_path(part)).map_err(content_io)?;
            loop {
                let read = file.read(&mut buffer).map_err(content_io)?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                whole.write_all(&buffer[..read]).map_err(content_io)?;
                total += offset::wire(read);
            }
        }
        let computed = format!("sha256:{}", hasher.finish());
        if total != open.size || computed != open.digest.to_string() {
            return Err(ContentError::Corrupt(format!(
                "the parts are {total} bytes that digest to {computed}, not {} bytes of {}",
                open.size,
                String::from(open.digest.clone())
            )));
        }
        whole.sync_all().map_err(content_io)
    }

    fn abort_upload(&self, tenant: &TenantId, id: &UploadId) -> Result<(), ContentError> {
        match self.standing(tenant, id)? {
            UploadStanding::Completed => Err(ContentError::UploadCompleted),
            UploadStanding::Absent => Ok(()),
            UploadStanding::InProgress(open) => fs::remove_dir_all(&open.dir).map_err(content_io),
        }
    }

    fn expire_uploads(&self, tenant: &TenantId, now: SystemTime) -> Result<u64, ContentError> {
        let uploads = self.uploads_dir(tenant)?;
        let entries = match fs::read_dir(&uploads) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(content_io(error)),
        };
        let mut dropped = 0;
        for entry in entries {
            let entry = entry.map_err(content_io)?;
            if !entry.file_type().map_err(content_io)?.is_dir() {
                continue;
            }
            let dir = entry.path();
            // A time to keep them that runs past what a clock can say is
            // for ever.
            let kept_until = last_touched(&dir)?.checked_add(self.limits.kept_for);
            if kept_until.is_none_or(|until| until >= now) {
                continue;
            }
            // Only an upload that was in progress is one that ran out.
            let id = dir
                .file_name()
                .and_then(|name| name.to_str())
                .map(UploadId::new);
            let in_progress = match &id {
                Some(id) => matches!(self.standing(tenant, id)?, UploadStanding::InProgress(_)),
                None => false,
            };
            fs::remove_dir_all(&dir).map_err(content_io)?;
            dropped += u64::from(in_progress);
        }
        Ok(dropped)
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

impl ContentFiles {
    fn tenant_dir(&self, tenant: &TenantId) -> Result<PathBuf, ContentError> {
        let name = tenant_dir_name(tenant).map_err(ContentError::Io)?;
        Ok(self.root.join(name).join("content").join("sha256"))
    }

    fn path_for(&self, tenant: &TenantId, digest: &Digest) -> Result<PathBuf, ContentError> {
        let hex = digest.to_string();
        let hex = hex
            .strip_prefix("sha256:")
            .filter(|rest| rest.len() == 64 && rest.chars().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| {
                ContentError::Corrupt(format!(
                    "`{}` is not sha256:<hex>",
                    String::from(digest.clone())
                ))
            })?;
        Ok(self.tenant_dir(tenant)?.join(hex))
    }

    fn has(&self, tenant: &TenantId, digest: &Digest, size: u64) -> Result<bool, ContentError> {
        Ok(self
            .size(tenant, digest)?
            .is_some_and(|stored| stored == size))
    }

    fn put(&self, tenant: &TenantId, digest: &Digest, bytes: &[u8]) -> Result<(), ContentError> {
        let target = self.path_for(tenant, digest)?;
        let computed = format!("sha256:{}", engram_data::record::sha256_hex(bytes));
        if computed != digest.to_string() {
            return Err(ContentError::Corrupt(format!(
                "the bytes digest to {computed}, not {}",
                String::from(digest.clone())
            )));
        }
        if let Some(stored_digest) = digest_of_file(&target)? {
            return if stored_digest == digest.to_string() {
                Ok(())
            } else {
                Err(ContentError::Corrupt(
                    "the stored bytes disagree with the digest".to_owned(),
                ))
            };
        }
        let dir = target
            .parent()
            .ok_or_else(|| ContentError::Io("the content path has no directory".to_owned()))?;
        fs::create_dir_all(dir).map_err(|error| ContentError::Io(error.to_string()))?;
        let staging = dir.join(format!("tmp-{}", uuid::Uuid::new_v4()));
        {
            let mut file =
                File::create(&staging).map_err(|error| ContentError::Io(error.to_string()))?;
            file.write_all(bytes)
                .map_err(|error| ContentError::Io(error.to_string()))?;
            file.sync_all()
                .map_err(|error| ContentError::Io(error.to_string()))?;
        }
        fs::rename(&staging, &target).map_err(|error| ContentError::Io(error.to_string()))?;
        Ok(())
    }

    fn size(&self, tenant: &TenantId, digest: &Digest) -> Result<Option<u64>, ContentError> {
        let path = self.path_for(tenant, digest)?;
        match fs::metadata(&path) {
            Ok(metadata) => Ok(Some(metadata.len())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ContentError::Io(error.to_string())),
        }
    }

    fn verify(&self, tenant: &TenantId, digest: &Digest) -> Result<(), ContentError> {
        let path = self.path_for(tenant, digest)?;
        let computed = digest_of_file(&path)?.ok_or(ContentError::Missing)?;
        if computed == digest.to_string() {
            Ok(())
        } else {
            Err(ContentError::Corrupt(format!(
                "the bytes digest to {computed}, not {}",
                String::from(digest.clone())
            )))
        }
    }

    fn read_range(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, ContentError> {
        if start > end {
            return Err(ContentError::InvalidRange(format!(
                "start {start} is after end {end}"
            )));
        }
        let path = self.path_for(tenant, digest)?;
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ContentError::Missing);
            }
            Err(error) => return Err(ContentError::Io(error.to_string())),
        };
        let length = end - start + 1;
        let mut buffer = vec![0u8; usize::try_from(length).unwrap_or(0)];
        file.seek(std::io::SeekFrom::Start(start))
            .map_err(|error| ContentError::Io(error.to_string()))?;
        file.read_exact(&mut buffer)
            .map_err(|error| ContentError::Io(error.to_string()))?;
        Ok(buffer)
    }
}
