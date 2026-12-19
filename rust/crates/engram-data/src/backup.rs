//! What a data backup of a tenant is made of, and the checks a restore and
//! `verify` make: the same code for both.
//!
//! A backup holds the tenant's baseline, when its log has one, runs of the
//! records after it, and the sealed runs of original bytes those records
//! cite, each in a file of its own, with a manifest that names every file
//! with its length and checksum. The manifest says nothing a record seals:
//! no path, no digest of original bytes.

use engram_contract::{Digest, ItemId, TenantId};
use serde::{Deserialize, Serialize};

use crate::keyring::{Keyring, KeyringError};
use crate::media;
use crate::ports::{BlobId, BlobStore, ContentError, KeySubject};
use crate::reclaim::digest_of;
use crate::record::{RecordedEffect, RecordedValue, sha256_hex};
use crate::seal::{OpenError, OpenedRecord, SealedRecord};

/// The manifest format this program writes and the newest it reads.
pub const FORMAT: u64 = 1;

/// The file a backup keeps its manifest in, in the tenant's directory.
pub const MANIFEST_FILE: &str = "manifest.json";

/// What a check found: each is answered by its own code.
#[derive(Debug)]
pub enum CheckError {
    /// What was read is not what was written: the manifest, a file of the
    /// backup or a record.
    Corrupt(String),
    /// The manifest is of a format newer than this program reads.
    TooNew(String),
    /// The keys the records are opened with cannot be had.
    KeysUnavailable(String),
    /// The original bytes a version cites are not there.
    ContentMissing(String),
    /// The original bytes a version cites are not the ones it was written
    /// with.
    ContentCorrupt(String),
    /// A store failed on the way: not a finding about what it holds.
    Io(String),
}

impl CheckError {
    /// The code a check's answer carries, as the table of a restore's
    /// checks names it; `None` for a store that failed on the way.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::Corrupt(_) => Some("BackupCorrupt"),
            Self::TooNew(_) => Some("BackupTooNew"),
            Self::KeysUnavailable(_) => Some("KeysUnavailable"),
            Self::ContentMissing(_) => Some("ContentMissing"),
            Self::ContentCorrupt(_) => Some("ContentCorrupt"),
            Self::Io(_) => None,
        }
    }

    /// What was found, without its code.
    pub fn detail(&self) -> &str {
        match self {
            Self::Corrupt(detail)
            | Self::TooNew(detail)
            | Self::KeysUnavailable(detail)
            | Self::ContentMissing(detail)
            | Self::ContentCorrupt(detail)
            | Self::Io(detail) => detail,
        }
    }
}

impl std::fmt::Display for CheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code() {
            Some(code) => write!(f, "{code}: {}", self.detail()),
            None => f.write_str(self.detail()),
        }
    }
}

/// A tenant's backup, as its manifest lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u64,
    pub tenant: String,
    /// The last position the backup holds: the log's head when it was taken.
    pub through: u64,
    pub baseline: Option<BaselineEntry>,
    /// The runs of records after the baseline, in position order.
    pub records: Vec<RecordsEntry>,
    pub files: Vec<FileEntry>,
    /// Every version of the records that cites a run of original bytes.
    pub runs: Vec<RunEntry>,
    /// The master key the tenant's keys were wrapped under when the backup
    /// was taken.
    pub master: String,
}

/// The baseline a backup holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineEntry {
    pub id: String,
    pub through: u64,
    /// The checksum over its records, as the log keeps it.
    pub digest: String,
    pub file: String,
}

/// One run of records after the baseline: positions `from` through `to`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordsEntry {
    pub from: u64,
    pub to: u64,
    pub file: String,
}

/// One file of a backup, by its name in the tenant's directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    pub name: String,
    pub bytes: u64,
    /// `sha256:<hex>` of the file's bytes.
    pub sha256: String,
}

/// One version that cites a run of original bytes, and the run.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunEntry {
    pub blob: String,
    pub item: String,
    pub version: u64,
}

/// The name of the file a baseline is kept in.
pub fn baseline_file(id: &str) -> String {
    format!("baseline-{id}.jsonl")
}

/// The name of the file the records at `from..=to` are kept in.
pub fn records_file(from: u64, to: u64) -> String {
    format!("records-{from}-{to}.jsonl")
}

/// The name of the file a run of original bytes is kept in.
pub fn blob_file(blob: &BlobId) -> String {
    format!("blobs/{}", blob.as_str())
}

/// The run a file of a backup holds, when it holds one.
pub fn blob_of_file(name: &str) -> Option<BlobId> {
    BlobId::new(name.strip_prefix("blobs/")?)
}

impl Manifest {
    /// The manifest as it is kept: itself on one line, then its own
    /// checksum.
    pub fn encode(&self) -> Vec<u8> {
        let line = serde_json::to_string(self).expect("a manifest is serializable");
        format!("{line}\nsha256:{}\n", sha256_hex(line.as_bytes())).into_bytes()
    }

    /// The manifest of `tenant` read back from what [`Manifest::encode`]
    /// wrote, with every name in it checked.
    ///
    /// # Errors
    /// [`CheckError::Corrupt`] for bytes that are not a manifest of the
    /// tenant, or that fail their own checksum; [`CheckError::TooNew`] for a
    /// format newer than [`FORMAT`].
    pub fn decode(bytes: &[u8], tenant: &TenantId) -> Result<Self, CheckError> {
        let unreadable = |why: &str| CheckError::Corrupt(format!("the manifest {why}"));
        let text = std::str::from_utf8(bytes).map_err(|_| unreadable("is not text"))?;
        let mut lines = text.split('\n');
        let (Some(line), Some(checksum), Some(""), None) =
            (lines.next(), lines.next(), lines.next(), lines.next())
        else {
            return Err(unreadable("is not two lines"));
        };
        if checksum != format!("sha256:{}", sha256_hex(line.as_bytes())) {
            return Err(unreadable("fails its own checksum"));
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| unreadable(&format!("does not parse: {error}")))?;
        let format = value
            .get("format")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| unreadable("has no format number"))?;
        if format > FORMAT {
            return Err(CheckError::TooNew(format!(
                "the manifest is of format {format}; this program reads format {FORMAT}"
            )));
        }
        let manifest: Self = serde_json::from_value(value)
            .map_err(|error| unreadable(&format!("does not read: {error}")))?;
        if manifest.tenant != tenant.as_str() {
            return Err(unreadable(&format!(
                "is of tenant {:?}, not {:?}",
                manifest.tenant,
                tenant.as_str()
            )));
        }
        manifest.check_names()?;
        Ok(manifest)
    }

    /// Every file the manifest names is one a backup holds, and its runs of
    /// records follow the baseline without a gap up to `through`.
    fn check_names(&self) -> Result<(), CheckError> {
        let corrupt = |why: String| CheckError::Corrupt(format!("the manifest {why}"));
        let listed = |name: &str| self.files.iter().any(|file| file.name == name);
        let mut next = 1;
        if let Some(baseline) = &self.baseline {
            let named = !baseline.id.is_empty()
                && baseline
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
            if !named || baseline.file != baseline_file(&baseline.id) || !listed(&baseline.file) {
                return Err(corrupt(format!(
                    "names the baseline {:?} in a file it does not list",
                    baseline.id
                )));
            }
            next = baseline.through + 1;
        }
        for run in &self.records {
            if run.from != next || run.to < run.from {
                return Err(corrupt(format!(
                    "lists positions {} to {} where position {next} comes next",
                    run.from, run.to
                )));
            }
            if run.file != records_file(run.from, run.to) || !listed(&run.file) {
                return Err(corrupt(format!(
                    "names the records {} to {} in a file it does not list",
                    run.from, run.to
                )));
            }
            next = run.to + 1;
        }
        if next != self.through + 1 {
            return Err(corrupt(format!(
                "reaches position {}, but its records reach {}",
                self.through,
                next - 1
            )));
        }
        for file in &self.files {
            let known = blob_of_file(&file.name).is_some()
                || self.records.iter().any(|run| run.file == file.name)
                || self
                    .baseline
                    .as_ref()
                    .is_some_and(|baseline| baseline.file == file.name);
            if !known {
                return Err(corrupt(format!(
                    "lists {:?}, which is no file of a backup",
                    file.name
                )));
            }
        }
        Ok(())
    }
}

/// A run of records as a backup keeps it: each record's line, then a line
/// break.
pub fn records_bytes(records: &[SealedRecord]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        bytes.extend_from_slice(&record.line());
        bytes.push(b'\n');
    }
    bytes
}

/// The records of the file `name` read back from [`records_bytes`].
///
/// # Errors
/// [`CheckError::Corrupt`] for a line that is not a record, and for bytes
/// that do not end with a whole line.
pub fn records_from(bytes: &[u8], name: &str) -> Result<Vec<SealedRecord>, CheckError> {
    let Some(body) = bytes.strip_suffix(b"\n") else {
        return if bytes.is_empty() {
            Ok(Vec::new())
        } else {
            Err(CheckError::Corrupt(format!(
                "{name} does not end with a whole line"
            )))
        };
    };
    body.split(|byte| *byte == b'\n')
        .enumerate()
        .map(|(index, line)| {
            SealedRecord::from_line(line.to_vec()).map_err(|error| {
                CheckError::Corrupt(format!(
                    "line {} of {name} is not a record: {error}",
                    index + 1
                ))
            })
        })
        .collect()
}

/// The records of a tenant's log read in position order, checked one at a
/// time: each record's checksum, positions without a gap after the
/// baseline, and the baseline's own checksum.
#[derive(Debug)]
pub struct Chain {
    next: u64,
}

impl Default for Chain {
    fn default() -> Self {
        Self::new()
    }
}

impl Chain {
    /// The chain of a log with no baseline: it starts at position 1.
    pub fn new() -> Self {
        Self { next: 1 }
    }

    /// The chain of a log whose records up to `reached` were checked
    /// already.
    pub fn resume(reached: u64) -> Self {
        Self { next: reached + 1 }
    }

    /// The chain of a log whose baseline `id`, reaching `through`, holds
    /// `records` and checksums to `digest`.
    ///
    /// # Errors
    /// [`CheckError::Corrupt`] when a record fails its checksum, stands out
    /// of order or past the baseline's reach, or the records do not
    /// checksum to `digest`.
    pub fn after_baseline(
        id: &str,
        through: u64,
        digest: &str,
        records: &[SealedRecord],
    ) -> Result<Self, CheckError> {
        let mut last = 0;
        for record in records {
            let at = record.position().0;
            if at <= last || at > through {
                return Err(CheckError::Corrupt(format!(
                    "the baseline {id} holds position {at} out of its order"
                )));
            }
            record.check().map_err(|error| {
                CheckError::Corrupt(format!(
                    "the baseline's record at position {at} fails its check: {error}"
                ))
            })?;
            last = at;
        }
        if digest_of(records).as_str() != digest {
            return Err(CheckError::Corrupt(format!(
                "the baseline {id} does not checksum to {digest}"
            )));
        }
        Ok(Self { next: through + 1 })
    }

    /// Check the next record.
    ///
    /// # Errors
    /// [`CheckError::Corrupt`] when it is not at the next position or fails
    /// its checksum.
    pub fn record(&mut self, record: &SealedRecord) -> Result<(), CheckError> {
        let at = record.position().0;
        if at > self.next {
            return Err(CheckError::Corrupt(format!(
                "position {} is missing: the next record is at position {at}",
                self.next
            )));
        }
        if at < self.next {
            return Err(CheckError::Corrupt(format!(
                "position {at} comes again after position {}",
                self.next - 1
            )));
        }
        record.check().map_err(|error| {
            CheckError::Corrupt(format!(
                "the record at position {at} fails its check: {error}"
            ))
        })?;
        self.next += 1;
        Ok(())
    }

    /// The last position the chain has reached.
    pub fn reached(&self) -> u64 {
        self.next - 1
    }
}

/// Open a record with the tenant's keys, as a restore must before it puts
/// it back: a destroyed item's key is expected, any other key that cannot
/// be had is not.
///
/// # Errors
/// [`CheckError::KeysUnavailable`] when a key is missing or its master key
/// does not open it; [`CheckError::Io`] when the key role fails.
pub async fn open(
    record: &SealedRecord,
    tenant: &TenantId,
    keyring: &Keyring,
) -> Result<OpenedRecord, CheckError> {
    let at = record.position().0;
    record
        .open_opened(tenant, keyring)
        .await
        .map_err(|error| match error {
            OpenError::Keys(KeyringError::Store(error)) => {
                CheckError::Io(format!("the key role fails: {error:?}"))
            }
            OpenError::Keys(error) => CheckError::KeysUnavailable(format!(
                "the record at position {at} cannot be opened: {error}"
            )),
            OpenError::Seal(error) => CheckError::KeysUnavailable(format!(
                "the record at position {at} does not open under the keys there are: {error}"
            )),
        })
}

/// One version that cites a run of original bytes: the run, and what the
/// version says the bytes are.
#[derive(Clone, Debug)]
pub struct Run {
    pub item: ItemId,
    pub version: u64,
    /// `None` for bytes an earlier program kept unsealed.
    pub blob: Option<BlobId>,
    pub digest: Digest,
    pub size: u64,
}

impl Run {
    /// The run as a manifest lists it, when it is sealed.
    pub fn entry(&self) -> Option<RunEntry> {
        self.blob.as_ref().map(|blob| RunEntry {
            blob: blob.as_str().to_owned(),
            item: self.item.to_string(),
            version: self.version,
        })
    }
}

/// The runs the versions of an opened record cite and still promise: a
/// version a reclaim removed promises no bytes, and an erased item's
/// versions were left out when the record was opened.
///
/// # Errors
/// [`CheckError::Corrupt`] for a run or a digest that is not one.
pub fn runs_of(opened: &OpenedRecord) -> Result<Vec<Run>, CheckError> {
    let at = opened.record.position;
    let mut runs = Vec::new();
    for effect in &opened.record.effects {
        let RecordedEffect::PutNode {
            item_id,
            version,
            reclaimed,
            value: RecordedValue::Media {
                blob, digest, size, ..
            },
            ..
        } = effect
        else {
            continue;
        };
        if *reclaimed == Some(true) {
            continue;
        }
        let blob = match blob {
            None => None,
            Some(name) => Some(BlobId::new(name).ok_or_else(|| {
                CheckError::Corrupt(format!(
                    "the record at position {at} cites {name:?}, which is no run"
                ))
            })?),
        };
        let digest = Digest::try_from(digest.clone()).map_err(|error| {
            CheckError::Corrupt(format!(
                "the record at position {at} cites a digest that is not one: {error}"
            ))
        })?;
        runs.push(Run {
            item: item_id.clone(),
            version: version.0.get(),
            blob,
            digest,
            size: *size,
        });
    }
    Ok(runs)
}

/// Check one run a version cites the way a restore does: a run whose key
/// was destroyed passes, since the version answers as erased or reclaimed;
/// one whose key is there must hold the bytes it was written with.
///
/// # Errors
/// [`CheckError::ContentMissing`] or [`CheckError::ContentCorrupt`] naming
/// the item and version; [`CheckError::KeysUnavailable`] when the run's key
/// is missing.
pub async fn check_run(
    blobs: &dyn BlobStore,
    keyring: &Keyring,
    tenant: &TenantId,
    run: &Run,
) -> Result<(), CheckError> {
    let Some(blob) = &run.blob else {
        return media::check_clear(blobs, tenant, &run.digest, run.size)
            .await
            .map_err(|error| found_in(run, error));
    };
    let key = match keyring
        .content_key(tenant, &KeySubject::Blob(blob.clone()))
        .await
    {
        Ok(key) => key,
        Err(KeyringError::Destroyed { .. }) => return Ok(()),
        Err(KeyringError::Store(error)) => {
            return Err(CheckError::Io(format!("the key role fails: {error:?}")));
        }
        Err(error) => {
            return Err(CheckError::KeysUnavailable(format!(
                "the key of the bytes item {} version {} cites cannot be had: {error}",
                run.item.as_str(),
                run.version
            )));
        }
    };
    media::check_sealed(blobs, tenant, &run.digest, blob, run.size, &key)
        .await
        .map_err(|error| found_in(run, error))
}

fn found_in(run: &Run, error: ContentError) -> CheckError {
    let version = format!("item {} version {}", run.item.as_str(), run.version);
    match error {
        ContentError::Missing => CheckError::ContentMissing(format!(
            "the original bytes of {version} are not in the content role"
        )),
        ContentError::Corrupt(detail) => {
            CheckError::ContentCorrupt(format!("the original bytes of {version}: {detail}"))
        }
        other => CheckError::Io(format!(
            "the original bytes of {version} cannot be read: {other:?}"
        )),
    }
}
