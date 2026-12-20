//! Media bytes by digest: the data plane's way to the content role.
//!
//! The content role keeps runs of sealed bytes under names that are minted
//! at random and says nothing else about them. Here a digest is resolved to
//! the run that holds its bytes: the one an earlier record put in current
//! state, the one an upload has finished and no record cites yet (the
//! pending table of the upload area), or the clear bytes an earlier program
//! kept under the digest. Sealing a run, opening a range of it and checking
//! all of it happen here, with the digest bound into every chunk.
//!
//! An upload in parts is kept in one slot of the content role, named by a
//! keyed digest of the digest so the slot's name says nothing of the bytes.
//! Every part is sealed under the run's key as it arrives; completing the
//! upload opens the parts in order, hashes the whole, seals it again in
//! chunks and keeps the finished run, and the slot's note says the upload
//! is done and which run it made. A note and a part are sealed with the
//! tenant's key and the run's key.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use engram_contract::{Digest, TenantId};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::chunks::{self, Binding, CHUNK_BYTES, HEADER_BYTES, Sealer};
use crate::cipher::ContentKey;
use crate::composition::{BackendDeclaration, Role};
use crate::keyring::Keyring;
use crate::keys;
use crate::ports::{
    Begun, BlobId, BlobStore, ContentError, ContentStore, KeySubject, StateStore, Upload, UploadId,
    UploadLimits, UploadSlot,
};
use crate::record::{Sha256Hex, sha256_hex};
use crate::state::{RawMedia, decode};

/// Media bytes by digest over a content role, a keyring and the current
/// state that maps a digest to its run.
#[derive(Clone)]
pub struct Media {
    blobs: Arc<dyn BlobStore>,
    keyring: Arc<Keyring>,
    states: Arc<dyn StateStore>,
    limits: UploadLimits,
    /// One lock per upload slot: the slot's note and parts are changed by
    /// one operation at a time, so two uploads of the same bytes share a
    /// slot without overwriting each other.
    slots: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
}

/// Where the bytes of a digest are.
#[derive(Clone, Debug)]
enum Located {
    /// In a sealed run of the content role.
    Sealed { blob: BlobId, size: u64 },
    /// In the clear, as an earlier program kept them.
    Legacy { size: u64 },
}

/// What an upload's slot keeps about it, sealed.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Standing {
    Open,
    Complete,
}

#[derive(Debug, Serialize, Deserialize)]
struct UploadNote {
    digest: String,
    size: u64,
    part_bytes: u64,
    blob: String,
    standing: Standing,
}

impl Media {
    /// Media over `blobs`, sealed with `keyring`, resolved through `states`,
    /// keeping uploads within `limits`.
    pub fn new(
        blobs: Arc<dyn BlobStore>,
        keyring: Arc<Keyring>,
        states: Arc<dyn StateStore>,
        limits: UploadLimits,
    ) -> Self {
        Self {
            blobs,
            keyring,
            states,
            limits,
            slots: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The sealed bytes of `digest` as the state names them, if a record
    /// has made them current.
    async fn committed(
        &self,
        tenant: &TenantId,
        digest: &Digest,
    ) -> Result<Option<RawMedia>, ContentError> {
        let view = self.states.view(tenant).await.map_err(|error| {
            ContentError::Io(format!("the current state cannot be read: {error:?}"))
        })?;
        let stored = view
            .get(&keys::raw(digest.as_str()))
            .await
            .map_err(|error| {
                ContentError::Io(format!("the current state cannot be read: {error:?}"))
            })?;
        stored
            .map(|bytes| {
                decode::<RawMedia>("original bytes", &bytes)
                    .map_err(|error| ContentError::Io(format!("{error:?}")))
            })
            .transpose()
    }

    /// The slot an upload of `digest` is kept in: a keyed digest of the
    /// digest under the tenant's key.
    async fn slot(&self, tenant: &TenantId, digest: &Digest) -> Result<UploadSlot, ContentError> {
        let key = self
            .keyring
            .ensure_tenant_key(tenant)
            .await
            .map_err(keyring)?;
        Self::named_slot(&key, digest)
    }

    /// The slot of an upload that may exist already: a read or a lookup of an
    /// upload never makes the tenant's key, and without it no note exists.
    async fn existing_slot(
        &self,
        tenant: &TenantId,
        digest: &Digest,
    ) -> Result<Option<UploadSlot>, ContentError> {
        let key = match self.keyring.content_key(tenant, &KeySubject::Tenant).await {
            Ok(key) => key,
            Err(crate::keyring::KeyringError::Missing(_)) => return Ok(None),
            Err(error) => return Err(keyring(error)),
        };
        Self::named_slot(&key, digest).map(Some)
    }

    fn named_slot(key: &ContentKey, digest: &Digest) -> Result<UploadSlot, ContentError> {
        let name = key.tag(format!("upload|{}", digest.as_str()).as_bytes());
        UploadSlot::new(&name).ok_or_else(|| ContentError::Io("a slot has no name".to_owned()))
    }

    /// Hold the slot's lock until the returned guard is dropped. Slots
    /// nobody else holds are forgotten as the map is looked at.
    async fn hold(&self, slot: &UploadSlot) -> OwnedMutexGuard<()> {
        let lock = {
            let mut held = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            held.retain(|_, lock| Arc::strong_count(lock) > 1);
            Arc::clone(
                held.entry(slot.as_str().to_owned())
                    .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
            )
        };
        lock.lock_owned().await
    }

    fn note_bound(tenant: &TenantId, slot: &UploadSlot) -> Vec<u8> {
        format!("upload-note|{}|{}", tenant.as_str(), slot.as_str()).into_bytes()
    }

    async fn write_note(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
        note: &UploadNote,
    ) -> Result<(), ContentError> {
        let key = self.tenant_key(tenant).await?;
        let plain = serde_json::to_vec(note).expect("an upload note is serializable");
        let (nonce, sealed) = key.seal(&plain, &Self::note_bound(tenant, slot));
        let mut kept = nonce.to_vec();
        kept.extend_from_slice(&sealed);
        self.blobs.note_upload(tenant, slot, &kept).await
    }

    async fn read_note(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
    ) -> Result<Option<UploadNote>, ContentError> {
        let Some(kept) = self.blobs.upload_note(tenant, slot).await? else {
            return Ok(None);
        };
        let key = match self.keyring.content_key(tenant, &KeySubject::Tenant).await {
            Ok(key) => key,
            Err(crate::keyring::KeyringError::Missing(_)) => return Ok(None),
            Err(error) => return Err(keyring(error)),
        };
        let Some((nonce, sealed)) = kept.split_first_chunk::<12>() else {
            return Err(ContentError::Corrupt(
                "an upload's note is cut short".to_owned(),
            ));
        };
        let plain = key
            .open(nonce, sealed, &Self::note_bound(tenant, slot))
            .map_err(|_| ContentError::Corrupt("an upload's note does not open".to_owned()))?;
        serde_json::from_slice(&plain).map(Some).map_err(|error| {
            ContentError::Corrupt(format!("an upload's note does not read: {error}"))
        })
    }

    async fn tenant_key(&self, tenant: &TenantId) -> Result<ContentKey, ContentError> {
        self.keyring
            .ensure_tenant_key(tenant)
            .await
            .map_err(keyring)
    }

    async fn blob_key(&self, tenant: &TenantId, blob: &BlobId) -> Result<ContentKey, ContentError> {
        match self
            .keyring
            .content_key(tenant, &KeySubject::Blob(blob.clone()))
            .await
        {
            Ok(key) => Ok(key),
            Err(crate::keyring::KeyringError::Destroyed { .. }) => Err(ContentError::Missing),
            Err(error) => Err(keyring(error)),
        }
    }

    /// Where the bytes of `digest` are: in a sealed run a record has made
    /// current, in an upload that finished and no record cites yet, or in
    /// the clear as an earlier program kept them.
    async fn locate(
        &self,
        tenant: &TenantId,
        digest: &Digest,
    ) -> Result<Option<Located>, ContentError> {
        if let Some(raw) = self.committed(tenant, digest).await? {
            let blob = BlobId::new(&raw.blob)
                .ok_or_else(|| ContentError::Corrupt(format!("`{}` names no run", raw.blob)))?;
            return Ok(Some(Located::Sealed {
                blob,
                size: raw.size,
            }));
        }
        if let Some(slot) = self.existing_slot(tenant, digest).await?
            && let Some(note) = self.read_note(tenant, &slot).await?
            && matches!(note.standing, Standing::Complete)
        {
            let blob = BlobId::new(&note.blob)
                .ok_or_else(|| ContentError::Corrupt(format!("`{}` names no run", note.blob)))?;
            // A run whose key was destroyed by an erasure has no bytes any
            // reader may have: the note left behind is not an answer.
            let alive = !matches!(
                self.keyring
                    .content_key(tenant, &KeySubject::Blob(blob.clone()))
                    .await,
                Err(crate::keyring::KeyringError::Destroyed { .. })
            );
            if alive {
                return Ok(Some(Located::Sealed {
                    blob,
                    size: note.size,
                }));
            }
        }
        match self.blobs.legacy_len(tenant, digest).await? {
            Some(size) => Ok(Some(Located::Legacy { size })),
            None => Ok(None),
        }
    }

    fn part_bound(tenant: &TenantId, blob: &BlobId, part: u64, len: u64) -> Vec<u8> {
        format!(
            "{}|part|{}|{}|{part}|{len}",
            String::from_utf8_lossy(&chunks::FORMAT),
            tenant.as_str(),
            blob.as_str()
        )
        .into_bytes()
    }

    /// The upload a sender's id names: its slot, its note and the slot's
    /// lock held. A name this data plane did not make, or one of another
    /// size than the note says, names no upload.
    async fn held_upload(
        &self,
        tenant: &TenantId,
        id: &UploadId,
    ) -> Result<Option<(UploadSlot, UploadNote, OwnedMutexGuard<()>)>, ContentError> {
        let Some((digest, size)) = parsed_id(id) else {
            return Ok(None);
        };
        let Some(slot) = self.existing_slot(tenant, &digest).await? else {
            return Ok(None);
        };
        let held = self.hold(&slot).await;
        let Some(note) = self.read_note(tenant, &slot).await? else {
            return Ok(None);
        };
        if note.digest != digest.as_str() || note.size != size {
            return Ok(None);
        }
        Ok(Some((slot, note, held)))
    }

    /// Read `len` bytes at `offset` of the stored run, which must hold them.
    async fn stored(
        &self,
        tenant: &TenantId,
        blob: &BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, ContentError> {
        stored(self.blobs.as_ref(), tenant, blob, offset, len).await
    }

    async fn verify_sealed(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        blob: &BlobId,
        size: u64,
    ) -> Result<(), ContentError> {
        let key = self.blob_key(tenant, blob).await?;
        check_sealed(self.blobs.as_ref(), tenant, digest, blob, size, &key).await
    }

    async fn verify_legacy(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        size: u64,
    ) -> Result<(), ContentError> {
        check_clear(self.blobs.as_ref(), tenant, digest, size).await
    }

    /// Seal `bytes` as the run `blob` under its key.
    async fn seal_whole(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        blob: &BlobId,
        key: &ContentKey,
        bytes: &[u8],
    ) -> Result<(), ContentError> {
        let size = crate::offset::wire(bytes.len());
        let binding = Binding {
            tenant,
            blob,
            digest,
            size,
        };
        let (mut sealer, header) = Sealer::new(key, binding);
        let mut sink = self.blobs.create(tenant, blob).await?;
        sink.append(&header).await?;
        let chunks = sealer.push(bytes).map_err(corrupt)?;
        if !chunks.is_empty() {
            sink.append(&chunks).await?;
        }
        let tail = sealer.finish().map_err(corrupt)?;
        if !tail.is_empty() {
            sink.append(&tail).await?;
        }
        sink.finish().await
    }

    /// Note `digest` as a finished upload that made `blob`, so a record may
    /// cite it before any record does.
    async fn note_complete(
        &self,
        tenant: &TenantId,
        slot: &UploadSlot,
        digest: &Digest,
        size: u64,
        part_bytes: u64,
        blob: &BlobId,
    ) -> Result<(), ContentError> {
        self.write_note(
            tenant,
            slot,
            &UploadNote {
                digest: digest.as_str().to_owned(),
                size,
                part_bytes,
                blob: blob.as_str().to_owned(),
                standing: Standing::Complete,
            },
        )
        .await
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn keyring(error: crate::keyring::KeyringError) -> ContentError {
    ContentError::Io(error.to_string())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn corrupt(error: chunks::ChunkError) -> ContentError {
    ContentError::Corrupt(error.to_string())
}

/// The digest and size an upload id was made from; `None` for a name this
/// data plane did not make.
fn parsed_id(id: &UploadId) -> Option<(Digest, u64)> {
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

/// The upload id of `size` bytes that hash to `digest`: the digest in hex
/// and the size, joined by a hyphen.
fn upload_id(digest: &Digest, size: u64) -> Option<UploadId> {
    let hex = digest.as_str().strip_prefix("sha256:")?;
    Some(UploadId::new(format!("{hex}-{size}")))
}

fn parts_of(size: u64, part_bytes: u64) -> u64 {
    size.div_ceil(part_bytes)
}

fn part_len(size: u64, part_bytes: u64, part: u64) -> u64 {
    (size.saturating_sub(part.saturating_mul(part_bytes))).min(part_bytes)
}

#[async_trait]
impl ContentStore for Media {
    async fn has(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        size: u64,
    ) -> Result<bool, ContentError> {
        Ok(self.size(tenant, digest).await? == Some(size))
    }

    async fn put(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        bytes: &[u8],
    ) -> Result<(), ContentError> {
        let computed = format!("sha256:{}", sha256_hex(bytes));
        if computed != digest.as_str() {
            return Err(ContentError::Corrupt(format!(
                "the bytes digest to {computed}, not {}",
                digest.as_str()
            )));
        }
        let size = crate::offset::wire(bytes.len());
        let slot = self.slot(tenant, digest).await?;
        let _held = self.hold(&slot).await;
        match self.locate(tenant, digest).await? {
            Some(Located::Sealed { blob, size: stored }) => {
                if stored != size {
                    return Err(ContentError::Corrupt(
                        "the stored bytes disagree with the digest".to_owned(),
                    ));
                }
                match self.verify_sealed(tenant, digest, &blob, stored).await {
                    Ok(()) => return Ok(()),
                    Err(ContentError::Corrupt(_)) => {
                        return Err(ContentError::Corrupt(
                            "the stored bytes disagree with the digest".to_owned(),
                        ));
                    }
                    Err(error) => return Err(error),
                }
            }
            Some(Located::Legacy { size: stored }) => {
                if stored != size {
                    return Err(ContentError::Corrupt(
                        "the stored bytes disagree with the digest".to_owned(),
                    ));
                }
                match self.verify_legacy(tenant, digest, stored).await {
                    Ok(()) => return Ok(()),
                    Err(ContentError::Corrupt(_)) => {
                        return Err(ContentError::Corrupt(
                            "the stored bytes disagree with the digest".to_owned(),
                        ));
                    }
                    Err(error) => return Err(error),
                }
            }
            None => {}
        }
        let blob = BlobId::mint();
        let subject = KeySubject::Blob(blob.clone());
        let made = self
            .keyring
            .keys(tenant, std::slice::from_ref(&subject))
            .await
            .map_err(keyring)?;
        let key = made
            .get(&subject)
            .ok_or_else(|| ContentError::Io(format!("no key was made for {}", subject.name())))?;
        self.seal_whole(tenant, digest, &blob, key, bytes).await?;
        self.note_complete(
            tenant,
            &slot,
            digest,
            size,
            self.limits.part_bytes.max(1),
            &blob,
        )
        .await?;
        self.blobs.drop_parts(tenant, &slot).await
    }

    async fn size(&self, tenant: &TenantId, digest: &Digest) -> Result<Option<u64>, ContentError> {
        Ok(match self.locate(tenant, digest).await? {
            Some(Located::Sealed { size, .. } | Located::Legacy { size }) => Some(size),
            None => None,
        })
    }

    async fn verify(&self, tenant: &TenantId, digest: &Digest) -> Result<(), ContentError> {
        match self.locate(tenant, digest).await? {
            Some(Located::Sealed { blob, size }) => {
                self.verify_sealed(tenant, digest, &blob, size).await
            }
            Some(Located::Legacy { size }) => self.verify_legacy(tenant, digest, size).await,
            None => Err(ContentError::Missing),
        }
    }

    async fn read_range(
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
        let located = self
            .locate(tenant, digest)
            .await?
            .ok_or(ContentError::Missing)?;
        let (blob, size) = match located {
            Located::Sealed { blob, size } => (blob, size),
            Located::Legacy { size } => {
                if end >= size {
                    return Err(ContentError::InvalidRange(format!(
                        "bytes {start}..={end} are outside a {size}-byte object"
                    )));
                }
                // Bytes an earlier program kept in the clear carry no
                // per-chunk check: the whole of them is checked as before.
                self.verify_legacy(tenant, digest, size).await?;
                let want = end - start + 1;
                let mut got = self.blobs.legacy_read(tenant, digest, start, want).await?;
                if crate::offset::wire(got.len()) != want {
                    return Err(ContentError::Io(format!(
                        "read {start}+{want} of the stored bytes gave {}",
                        got.len()
                    )));
                }
                got.shrink_to_fit();
                return Ok(got);
            }
        };
        if end >= size {
            return Err(ContentError::InvalidRange(format!(
                "bytes {start}..={end} are outside a {size}-byte object"
            )));
        }
        let binding = Binding {
            tenant,
            blob: &blob,
            digest,
            size,
        };
        let header = self.stored(tenant, &blob, 0, HEADER_BYTES).await?;
        let key = self.blob_key(tenant, &blob).await?;
        let opener = chunks::Opener::new(&key, binding, &header).map_err(corrupt)?;
        let span = chunks::span(binding, start, end);
        let stored = self.stored(tenant, &blob, span.offset, span.len).await?;
        opener.range(&stored, start, end).map_err(corrupt)
    }

    async fn begin_upload(
        &self,
        tenant: &TenantId,
        digest: &Digest,
        size: u64,
    ) -> Result<Begun, ContentError> {
        if size > self.limits.total_bytes {
            return Err(ContentError::TooLarge {
                limit: self.limits.total_bytes,
            });
        }
        let slot = self.slot(tenant, digest).await?;
        let _held = self.hold(&slot).await;
        match self.size(tenant, digest).await? {
            Some(stored) if stored == size => return Ok(Begun::Exists),
            Some(stored) => {
                return Err(ContentError::Corrupt(format!(
                    "the digest has {stored} bytes stored, not {size}"
                )));
            }
            None => {}
        }
        let (blob, part_bytes) = match self.read_note(tenant, &slot).await? {
            Some(note) if matches!(note.standing, Standing::Open) => {
                (note.blob, note.part_bytes.max(1))
            }
            _ => {
                let blob = BlobId::mint();
                let subject = KeySubject::Blob(blob.clone());
                self.keyring
                    .keys(tenant, std::slice::from_ref(&subject))
                    .await
                    .map_err(keyring)?;
                (blob.as_str().to_owned(), self.limits.part_bytes.max(1))
            }
        };
        self.write_note(
            tenant,
            &slot,
            &UploadNote {
                digest: digest.as_str().to_owned(),
                size,
                part_bytes,
                blob,
                standing: Standing::Open,
            },
        )
        .await?;
        let received = self.blobs.parts(tenant, &slot).await?;
        let id = upload_id(digest, size)
            .ok_or_else(|| ContentError::Corrupt(format!("`{}` is no digest", digest.as_str())))?;
        Ok(Begun::InProgress(Upload {
            id,
            part_bytes,
            received,
        }))
    }

    async fn upload(&self, tenant: &TenantId, upload: &UploadId) -> Result<Upload, ContentError> {
        let Some((slot, note, _held)) = self.held_upload(tenant, upload).await? else {
            return Err(ContentError::UploadNotFound);
        };
        if matches!(note.standing, Standing::Complete) {
            return Err(ContentError::UploadCompleted);
        }
        Ok(Upload {
            id: upload.clone(),
            part_bytes: note.part_bytes,
            received: self.blobs.parts(tenant, &slot).await?,
        })
    }

    async fn put_part(
        &self,
        tenant: &TenantId,
        upload: &UploadId,
        part: u64,
        bytes: &[u8],
    ) -> Result<(), ContentError> {
        let Some((slot, note, _held)) = self.held_upload(tenant, upload).await? else {
            return Err(ContentError::UploadNotFound);
        };
        if matches!(note.standing, Standing::Complete) {
            return Err(ContentError::UploadCompleted);
        }
        let parts_total = parts_of(note.size, note.part_bytes);
        if part >= parts_total {
            return Err(ContentError::PartRefused(format!(
                "part {part} is past the last part, {}",
                parts_total.saturating_sub(1)
            )));
        }
        let len = part_len(note.size, note.part_bytes, part);
        let sent = crate::offset::wire(bytes.len());
        if sent != len {
            return Err(ContentError::PartRefused(format!(
                "part {part} is {len} bytes, and {sent} were sent"
            )));
        }
        let blob = BlobId::new(&note.blob)
            .ok_or_else(|| ContentError::Corrupt(format!("`{}` names no run", note.blob)))?;
        let key = self.blob_key(tenant, &blob).await?;
        let bound = Self::part_bound(tenant, &blob, part, len);
        if let Some(stored) = self.blobs.read_part(tenant, &slot, part).await? {
            let Some((nonce, sealed)) = stored.split_first_chunk::<12>() else {
                return Err(ContentError::Corrupt(format!("part {part} is cut short")));
            };
            let held = key
                .open(nonce, sealed, &bound)
                .map_err(|_| ContentError::Corrupt(format!("part {part} does not open")))?;
            return if held == bytes {
                Ok(())
            } else {
                Err(ContentError::PartRefused(format!(
                    "part {part} was received with other bytes"
                )))
            };
        }
        let stored = key.seal_joined(bytes, &bound);
        if self.blobs.put_part(tenant, &slot, part, &stored).await? {
            return Ok(());
        }
        // Another sender kept the part first: it counts only if it is the
        // same bytes.
        let now = self
            .blobs
            .read_part(tenant, &slot, part)
            .await?
            .ok_or(ContentError::UploadNotFound)?;
        let Some((nonce, sealed)) = now.split_first_chunk::<12>() else {
            return Err(ContentError::Corrupt(format!("part {part} is cut short")));
        };
        let held = key
            .open(nonce, sealed, &bound)
            .map_err(|_| ContentError::Corrupt(format!("part {part} does not open")))?;
        if held == bytes {
            Ok(())
        } else {
            Err(ContentError::PartRefused(format!(
                "part {part} was received with other bytes"
            )))
        }
    }

    async fn complete_upload(
        &self,
        tenant: &TenantId,
        upload: &UploadId,
    ) -> Result<(), ContentError> {
        let Some((slot, note, _held)) = self.held_upload(tenant, upload).await? else {
            return Err(ContentError::UploadNotFound);
        };
        if matches!(note.standing, Standing::Complete) {
            return Ok(());
        }
        let digest = Digest::try_from(note.digest.clone())
            .map_err(|_| ContentError::Corrupt(format!("`{}` is no digest", note.digest)))?;
        let blob = BlobId::new(&note.blob)
            .ok_or_else(|| ContentError::Corrupt(format!("`{}` names no run", note.blob)))?;
        let parts_total = parts_of(note.size, note.part_bytes);
        let received = self.blobs.parts(tenant, &slot).await?;
        let missing: Vec<u64> = (0..parts_total)
            .filter(|part| received.binary_search(part).is_err())
            .collect();
        if !missing.is_empty() {
            return Err(ContentError::UploadIncomplete { missing });
        }
        let key = self.blob_key(tenant, &blob).await?;
        let binding = Binding {
            tenant,
            blob: &blob,
            digest: &digest,
            size: note.size,
        };
        let mut sink = self.blobs.create(tenant, &blob).await?;
        let joined = async {
            let (mut sealer, header) = Sealer::new(&key, binding);
            sink.append(&header).await?;
            let mut hasher = Sha256Hex::default();
            for part in 0..parts_total {
                let stored = self
                    .blobs
                    .read_part(tenant, &slot, part)
                    .await?
                    .ok_or_else(|| ContentError::Io(format!("part {part} went away")))?;
                let len = part_len(note.size, note.part_bytes, part);
                let bound = Self::part_bound(tenant, &blob, part, len);
                let (nonce, cipher) = stored
                    .split_first_chunk::<12>()
                    .ok_or_else(|| ContentError::Corrupt(format!("part {part} is cut short")))?;
                let plain = key
                    .open(nonce, cipher, &bound)
                    .map_err(|_| ContentError::Corrupt(format!("part {part} does not open")))?;
                hasher.update(&plain);
                let step = usize::try_from(CHUNK_BYTES).expect("a chunk fits in memory");
                for piece in plain.chunks(step) {
                    let chunk = sealer.push(piece).map_err(corrupt)?;
                    if !chunk.is_empty() {
                        sink.append(&chunk).await?;
                    }
                }
            }
            let tail = sealer.finish().map_err(corrupt)?;
            if !tail.is_empty() {
                sink.append(&tail).await?;
            }
            let computed = format!("sha256:{}", hasher.finish());
            if computed != digest.as_str() {
                return Err(ContentError::Corrupt(format!(
                    "the parts are {} bytes that digest to {computed}, not {} bytes of {}",
                    note.size,
                    note.size,
                    digest.as_str()
                )));
            }
            sink.finish().await
        }
        .await;
        match joined {
            Ok(()) => {
                self.note_complete(tenant, &slot, &digest, note.size, note.part_bytes, &blob)
                    .await?;
                self.blobs.drop_parts(tenant, &slot).await
            }
            Err(error @ ContentError::Corrupt(_)) => {
                // Not what it claimed to be: the upload is over.
                let _ = self.blobs.drop_upload(tenant, &slot).await;
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    async fn abort_upload(&self, tenant: &TenantId, upload: &UploadId) -> Result<(), ContentError> {
        let Some((slot, note, _held)) = self.held_upload(tenant, upload).await? else {
            return Ok(());
        };
        if matches!(note.standing, Standing::Complete) {
            return Err(ContentError::UploadCompleted);
        }
        self.blobs.drop_upload(tenant, &slot).await
    }

    async fn expire_uploads(
        &self,
        tenant: &TenantId,
        now: SystemTime,
    ) -> Result<u64, ContentError> {
        let Some(before) = now.checked_sub(self.limits.kept_for) else {
            return Ok(0);
        };
        let slots = self.blobs.untouched(tenant, before).await?;
        let mut dropped = 0;
        for slot in slots {
            let _held = self.hold(&slot).await;
            match self.read_note(tenant, &slot).await? {
                Some(note) if matches!(note.standing, Standing::Open) => {
                    self.blobs.drop_upload(tenant, &slot).await?;
                    dropped += 1;
                }
                Some(_) => {}
                None => self.blobs.drop_upload(tenant, &slot).await?,
            }
        }
        Ok(dropped)
    }

    async fn blob_of(
        &self,
        tenant: &TenantId,
        digest: &Digest,
    ) -> Result<Option<BlobId>, ContentError> {
        Ok(match self.locate(tenant, digest).await? {
            Some(Located::Sealed { blob, .. }) => Some(blob),
            Some(Located::Legacy { .. }) | None => None,
        })
    }
}

/// Read `len` bytes at `offset` of the stored run, which must hold them.
async fn stored(
    blobs: &dyn BlobStore,
    tenant: &TenantId,
    blob: &BlobId,
    offset: u64,
    len: u64,
) -> Result<Vec<u8>, ContentError> {
    let bytes = blobs.read_at(tenant, blob, offset, len).await?;
    if crate::offset::wire(bytes.len()) != len {
        return Err(ContentError::Corrupt(format!(
            "the stored run is cut short at {offset}: {} of {len} bytes",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Check that the sealed run `blob` holds the `size` bytes of `digest`
/// under `key`: its length, its header, every chunk's tag, and the digest
/// of the whole.
///
/// # Errors
/// [`ContentError::Missing`] when the run is not there;
/// [`ContentError::Corrupt`] when any check fails; the content role's
/// failure.
pub async fn check_sealed(
    blobs: &dyn BlobStore,
    tenant: &TenantId,
    digest: &Digest,
    blob: &BlobId,
    size: u64,
    key: &ContentKey,
) -> Result<(), ContentError> {
    let binding = Binding {
        tenant,
        blob,
        digest,
        size,
    };
    match blobs.stored_len(tenant, blob).await? {
        Some(len) if len == binding.stored_len() => {}
        Some(len) => {
            return Err(ContentError::Corrupt(format!(
                "the stored run is {len} bytes; the bytes of {} take {}",
                digest.as_str(),
                binding.stored_len()
            )));
        }
        None => return Err(ContentError::Missing),
    }
    let header = stored(blobs, tenant, blob, 0, HEADER_BYTES).await?;
    let opener = chunks::Opener::new(key, binding, &header).map_err(corrupt)?;
    let mut hasher = Sha256Hex::default();
    let mut total = 0_u64;
    for chunk in 0..binding.chunks() {
        let plain_len = if chunk + 1 == binding.chunks() {
            size - chunk * CHUNK_BYTES
        } else {
            CHUNK_BYTES
        };
        let stored_len = plain_len + chunks::TAG_BYTES;
        let offset = HEADER_BYTES + chunk * (CHUNK_BYTES + chunks::TAG_BYTES);
        let stored = stored(blobs, tenant, blob, offset, stored_len).await?;
        let plain = opener.open(chunk, &stored).map_err(corrupt)?;
        hasher.update(&plain);
        total += crate::offset::wire(plain.len());
    }
    let computed = format!("sha256:{}", hasher.finish());
    if total != size || computed != digest.as_str() {
        return Err(ContentError::Corrupt(format!(
            "the bytes digest to {computed}, not {}",
            digest.as_str()
        )));
    }
    Ok(())
}

/// Check that the bytes an earlier program kept in the clear under
/// `digest` are all `size` of them and digest to it.
///
/// # Errors
/// [`ContentError::Corrupt`] when they do not; the content role's failure.
pub async fn check_clear(
    blobs: &dyn BlobStore,
    tenant: &TenantId,
    digest: &Digest,
    size: u64,
) -> Result<(), ContentError> {
    let mut hasher = Sha256Hex::default();
    let mut total = 0_u64;
    loop {
        let piece = blobs
            .legacy_read(tenant, digest, total, CHUNK_BYTES)
            .await?;
        if piece.is_empty() {
            break;
        }
        hasher.update(&piece);
        total += crate::offset::wire(piece.len());
        if total > size {
            break;
        }
    }
    let computed = format!("sha256:{}", hasher.finish());
    if total != size || computed != digest.as_str() {
        return Err(ContentError::Corrupt(format!(
            "the bytes digest to {computed}, not {}",
            digest.as_str()
        )));
    }
    Ok(())
}

/// The sealed bytes of `digest` as the state names them, and the slots of
/// uploads whose notes name a digest or a run, swept of bytes no version
/// cites any more:
/// - any run named by a current state `raw` entry (meaning at least one
///   kept version still cites it) is kept;
/// - any run cited only by reclaimed stubs in `reclaimed_runs` (and not by
///   any kept version) is removed regardless of age; its upload slot is
///   dropped only when that slot still names the same reclaimed run (so a
///   concurrent re-upload is never removed before its grace window);
/// - any other upload slot untouched since before `before` is dropped, and
///   its run file removed;
/// - any other finished run in `blobs/` modified before `before` is removed.
///
/// The caller holds the tenant's lease (no service is accepting uploads for
/// this tenant). Returns how many runs were removed.
///
/// # Errors
/// The content role or key role failed.
pub(crate) async fn sweep_unreferenced(
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    view: &dyn crate::ports::StateView,
    tenant: &TenantId,
    before: SystemTime,
    reclaimed_runs: &[(String, Option<String>)],
) -> Result<usize, ContentError> {
    let kept = kept_runs(view).await?;
    let tenant_key = tenant_key_if_present(keyring, tenant).await?;
    let mut dropped: BTreeSet<String> = BTreeSet::new();

    sweep_reclaimed_runs(
        blobs,
        tenant,
        tenant_key.as_ref(),
        &kept,
        reclaimed_runs,
        &mut dropped,
    )
    .await?;
    sweep_stale_slots(
        blobs,
        tenant,
        tenant_key.as_ref(),
        &kept,
        before,
        &mut dropped,
    )
    .await?;
    sweep_aged_blobs(blobs, tenant, &kept, before, &mut dropped).await?;
    Ok(dropped.len())
}

struct KeptRuns {
    digests: BTreeSet<String>,
    blobs: BTreeSet<String>,
}

async fn kept_runs(view: &dyn crate::ports::StateView) -> Result<KeptRuns, ContentError> {
    let mut kept = KeptRuns {
        digests: BTreeSet::new(),
        blobs: BTreeSet::new(),
    };
    for (key, value) in crate::state::scan_all(view, keys::raws())
        .await
        .map_err(|error| ContentError::Io(format!("the current state cannot be read: {error:?}")))?
    {
        if let Some(digest) = keys::raw_of(&key) {
            let raw: RawMedia = decode("original bytes", &value)
                .map_err(|error| ContentError::Io(format!("{error:?}")))?;
            kept.digests.insert(digest);
            kept.blobs.insert(raw.blob);
        }
    }
    Ok(kept)
}

async fn tenant_key_if_present(
    keyring: &Keyring,
    tenant: &TenantId,
) -> Result<Option<ContentKey>, ContentError> {
    match keyring.content_key(tenant, &KeySubject::Tenant).await {
        Ok(key) => Ok(Some(key)),
        Err(crate::keyring::KeyringError::Missing(_)) => Ok(None),
        Err(error) => Err(keyring_error(error)),
    }
}

async fn remove_unkept_blob(
    blobs: &dyn BlobStore,
    tenant: &TenantId,
    kept: &KeptRuns,
    name: &str,
    dropped: &mut BTreeSet<String>,
) -> Result<(), ContentError> {
    if !kept.blobs.contains(name)
        && let Some(blob) = BlobId::new(name)
    {
        blobs.remove(tenant, &blob).await?;
        dropped.insert(name.to_owned());
    }
    Ok(())
}

async fn sweep_reclaimed_runs(
    blobs: &dyn BlobStore,
    tenant: &TenantId,
    tenant_key: Option<&ContentKey>,
    kept: &KeptRuns,
    reclaimed_runs: &[(String, Option<String>)],
    dropped: &mut BTreeSet<String>,
) -> Result<(), ContentError> {
    for (digest_str, blob_name) in reclaimed_runs {
        if kept.digests.contains(digest_str) {
            continue;
        }
        if let Some(name) = blob_name {
            remove_unkept_blob(blobs, tenant, kept, name, dropped).await?;
        }
        if let Some(key) = tenant_key
            && let Ok(digest) = Digest::try_from(digest_str.clone())
        {
            let slot = Media::named_slot(key, &digest)?;
            if let Some(note) = open_upload_note(blobs, key, tenant, &slot).await?
                && blob_name
                    .as_deref()
                    .is_none_or(|name| name == note.blob.as_str())
            {
                remove_unkept_blob(blobs, tenant, kept, &note.blob, dropped).await?;
                blobs.drop_upload(tenant, &slot).await?;
            }
        }
    }
    Ok(())
}

async fn sweep_stale_slots(
    blobs: &dyn BlobStore,
    tenant: &TenantId,
    tenant_key: Option<&ContentKey>,
    kept: &KeptRuns,
    before: SystemTime,
    dropped: &mut BTreeSet<String>,
) -> Result<(), ContentError> {
    for slot in blobs.untouched(tenant, before).await? {
        let note = match tenant_key {
            Some(key) => open_upload_note(blobs, key, tenant, &slot).await?,
            None => None,
        };
        if let Some(note) = note
            && !kept.digests.contains(&note.digest)
        {
            remove_unkept_blob(blobs, tenant, kept, &note.blob, dropped).await?;
        }
        blobs.drop_upload(tenant, &slot).await?;
    }
    Ok(())
}

async fn sweep_aged_blobs(
    blobs: &dyn BlobStore,
    tenant: &TenantId,
    kept: &KeptRuns,
    before: SystemTime,
    dropped: &mut BTreeSet<String>,
) -> Result<(), ContentError> {
    for (blob, modified) in blobs.list_blobs(tenant).await? {
        if !kept.blobs.contains(blob.as_str()) && modified < before {
            blobs.remove(tenant, &blob).await?;
            dropped.insert(blob.as_str().to_owned());
        }
    }
    Ok(())
}

async fn open_upload_note(
    blobs: &dyn BlobStore,
    tenant_key: &ContentKey,
    tenant: &TenantId,
    slot: &UploadSlot,
) -> Result<Option<UploadNote>, ContentError> {
    let Some(kept) = blobs.upload_note(tenant, slot).await? else {
        return Ok(None);
    };
    let Some((nonce, sealed)) = kept.split_first_chunk::<12>() else {
        return Err(ContentError::Corrupt(
            "an upload's note is cut short".to_owned(),
        ));
    };
    let plain = tenant_key
        .open(nonce, sealed, &Media::note_bound(tenant, slot))
        .map_err(|_| ContentError::Corrupt("an upload's note does not open".to_owned()))?;
    serde_json::from_slice(&plain)
        .map(Some)
        .map_err(|error| ContentError::Corrupt(format!("an upload's note does not read: {error}")))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn keyring_error(error: crate::keyring::KeyringError) -> ContentError {
    ContentError::Io(error.to_string())
}

/// Stream a whole media object (sealed or legacy clear) into `sink`,
/// checking every chunk and the whole-object digest as it goes.
///
/// # Errors
/// [`ContentError::Missing`] when absent; [`ContentError::Corrupt`] on
/// integrity failure; a content, key role, or sink I/O failure.
pub async fn read_into(
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    view: &dyn crate::ports::StateView,
    tenant: &TenantId,
    digest: &Digest,
    size: u64,
    sink: &mut (dyn std::io::Write + Send),
) -> Result<(), ContentError> {
    if size == 0 {
        return Ok(());
    }
    let stored = view
        .get(&keys::raw(digest.as_str()))
        .await
        .map_err(|error| {
            ContentError::Io(format!("the current state cannot be read: {error:?}"))
        })?;
    if let Some(bytes) = stored {
        return stream_sealed(blobs, keyring, tenant, digest, size, &bytes, sink).await;
    }
    stream_legacy(blobs, tenant, digest, size, sink).await
}

async fn stream_sealed(
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    tenant: &TenantId,
    digest: &Digest,
    size: u64,
    raw_bytes: &[u8],
    sink: &mut (dyn std::io::Write + Send),
) -> Result<(), ContentError> {
    let raw: RawMedia = decode("original bytes", raw_bytes)
        .map_err(|error| ContentError::Io(format!("{error:?}")))?;
    let blob = BlobId::new(&raw.blob)
        .ok_or_else(|| ContentError::Corrupt(format!("`{}` names no run", raw.blob)))?;
    let key = match keyring
        .content_key(tenant, &KeySubject::Blob(blob.clone()))
        .await
    {
        Ok(key) => key,
        Err(crate::keyring::KeyringError::Destroyed { .. }) => {
            return Err(ContentError::Missing);
        }
        Err(error) => return Err(keyring_error(error)),
    };
    let binding = Binding {
        tenant,
        blob: &blob,
        digest,
        size: raw.size,
    };
    let header = stored(blobs, tenant, &blob, 0, HEADER_BYTES).await?;
    let opener = chunks::Opener::new(&key, binding, &header).map_err(corrupt)?;
    let mut hasher = Sha256Hex::default();
    let mut total = 0_u64;
    for chunk in 0..binding.chunks() {
        let plain_len = if chunk + 1 == binding.chunks() {
            raw.size - chunk * CHUNK_BYTES
        } else {
            CHUNK_BYTES
        };
        let stored_len = plain_len + chunks::TAG_BYTES;
        let offset = HEADER_BYTES + chunk * (CHUNK_BYTES + chunks::TAG_BYTES);
        let sealed = stored(blobs, tenant, &blob, offset, stored_len).await?;
        let plain = opener.open(chunk, &sealed).map_err(corrupt)?;
        hasher.update(&plain);
        sink.write_all(&plain)
            .map_err(|error| ContentError::Io(format!("cannot write exported media: {error}")))?;
        total += crate::offset::wire(plain.len());
    }
    let computed = format!("sha256:{}", hasher.finish());
    if total != size || computed != digest.as_str() {
        return Err(ContentError::Corrupt(format!(
            "the bytes digest to {computed}, not {}",
            digest.as_str()
        )));
    }
    Ok(())
}

async fn stream_legacy(
    blobs: &dyn BlobStore,
    tenant: &TenantId,
    digest: &Digest,
    size: u64,
    sink: &mut (dyn std::io::Write + Send),
) -> Result<(), ContentError> {
    let Some(legacy_size) = blobs.legacy_len(tenant, digest).await? else {
        return Err(ContentError::Missing);
    };
    if legacy_size != size {
        return Err(ContentError::Corrupt(format!(
            "legacy bytes are {legacy_size} bytes, not {size}"
        )));
    }
    let mut hasher = Sha256Hex::default();
    let mut offset = 0_u64;
    while offset < size {
        let piece = blobs
            .legacy_read(tenant, digest, offset, CHUNK_BYTES.min(size - offset))
            .await?;
        if piece.is_empty() {
            return Err(ContentError::Corrupt(format!(
                "legacy bytes ended at {offset} of {size}"
            )));
        }
        hasher.update(&piece);
        sink.write_all(&piece)
            .map_err(|error| ContentError::Io(format!("cannot write exported media: {error}")))?;
        offset += crate::offset::wire(piece.len());
    }
    let computed = format!("sha256:{}", hasher.finish());
    if offset != size || computed != digest.as_str() {
        return Err(ContentError::Corrupt(format!(
            "the bytes digest to {computed}, not {}",
            digest.as_str()
        )));
    }
    Ok(())
}

/// Every blob a tenant's media bytes are kept in, by digest, as the state
/// and the pending uploads name them: for tests and for commands that walk
/// what is stored.
pub async fn blobs_by_digest(
    media: &Media,
    tenant: &TenantId,
) -> Result<HashMap<String, BlobId>, ContentError> {
    let mut found = HashMap::new();
    let view = media
        .states
        .view(tenant)
        .await
        .map_err(|error| ContentError::Io(format!("{error:?}")))?;
    let mut after = keys::raws().start;
    loop {
        let page = view
            .scan(
                &crate::ports::KeyRange {
                    start: after.clone(),
                    end: keys::raws().end,
                },
                crate::ports::Direction::Ascending,
                512,
            )
            .await
            .map_err(|error| ContentError::Io(format!("{error:?}")))?;
        let Some(last) = page.last().map(|(key, _)| key.clone()) else {
            break;
        };
        for (key, value) in page {
            if let Some(digest) = keys::raw_of(&key) {
                let raw: RawMedia = decode("original bytes", &value)
                    .map_err(|error| ContentError::Io(format!("{error:?}")))?;
                if let Some(blob) = BlobId::new(&raw.blob) {
                    found.insert(digest, blob);
                }
            }
        }
        after = last;
        after.push(0);
    }
    Ok(found)
}

/// The content role the data plane takes over a content backend passes the
/// content port's conformance suite, which this crate's tests run over the
/// file backend.
pub const CONTENT_ROLE: BackendDeclaration = BackendDeclaration {
    kind: "data-plane-content",
    roles: &[Role::Content],
    guarantees: &[],
    capabilities: &[],
    shared_across_processes: false,
    conformance: &[Role::Content],
    purges: &[Role::Content],
    baseline: false,
};

impl std::fmt::Debug for Media {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Media")
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{Media, parsed_id};
    use crate::ports::{BlobId, UploadId, UploadSlot};
    use engram_contract::TenantId;

    #[test]
    fn an_upload_id_is_a_digest_and_a_size() {
        let hex = "ab".repeat(32);
        let digest = engram_contract::Digest::try_from(format!("sha256:{hex}")).unwrap();
        let id = UploadId::new(format!("{hex}-12"));
        assert_eq!(parsed_id(&id), Some((digest, 12)));
        assert_eq!(parsed_id(&UploadId::new("../x")), None);
        assert_eq!(
            parsed_id(&UploadId::new(format!("{}-012", hex.to_uppercase()))),
            None
        );
        assert_eq!(parsed_id(&UploadId::new(format!("{hex}-012"))), None);
        // A digest and a size both need their separator: a hyphen inside
        // the digest is not read as one, and a size with a leading zero is
        // not the size that was written.
        assert_eq!(parsed_id(&UploadId::new(format!("{hex}-x-12"))), None);
        assert_eq!(parsed_id(&UploadId::new(format!("{hex}-+12"))), None);
        assert_eq!(parsed_id(&UploadId::new(format!("{hex}-12-3"))), None);
    }

    #[test]
    fn the_upload_bounds_separate_tenants_runs_and_parts() {
        let a = TenantId::try_from("tenant-a").unwrap();
        let b = TenantId::try_from("tenant-b").unwrap();
        let one = BlobId::new("blobone").unwrap();
        let two = BlobId::new("blobtwo").unwrap();
        let slot_one = UploadSlot::new(&"a".repeat(64)).unwrap();
        let slot_two = UploadSlot::new(&"b".repeat(64)).unwrap();
        let bounds = [
            Media::note_bound(&a, &slot_one),
            Media::note_bound(&b, &slot_one),
            Media::note_bound(&a, &slot_two),
        ];
        assert!(bounds.iter().all(|bound| !bound.is_empty()));
        assert_ne!(bounds[0], bounds[1]);
        assert_ne!(bounds[0], bounds[2]);
        assert_ne!(bounds[1], bounds[2]);
        let parts = [
            Media::part_bound(&a, &one, 0, 10),
            Media::part_bound(&b, &one, 0, 10),
            Media::part_bound(&a, &two, 0, 10),
            Media::part_bound(&a, &one, 1, 10),
            Media::part_bound(&a, &one, 0, 11),
        ];
        assert!(parts.iter().all(|bound| !bound.is_empty()));
        for (at, left) in parts.iter().enumerate() {
            for right in &parts[at + 1..] {
                assert_ne!(left, right);
            }
        }
    }
}
