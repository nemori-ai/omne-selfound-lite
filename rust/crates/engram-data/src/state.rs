//! What current state holds, family by family, and how a read takes it out
//! of a view.
//!
//! The key layout is in [`crate::keys`]; the values are here. Every read of
//! current state goes through one of these functions, so a value that does
//! not decode has one named outcome. Nothing here writes: values are put by
//! [`crate::fold`], and by nothing else.

use engram_contract::{ItemId, Path, Position, Version};
use engram_kernel::{SYSTEM_DOMAIN, Schema};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::keys::{self, DEFAULT_DOMAIN};
use crate::ports::{Direction, KeyRange, StateError, StateView};
use crate::record::{AttributionRecordActorKind, RecordedDerivation, RecordedType, kernel_type};
use crate::revision::Gathered;

/// How many entries one scan step asks a view for.
pub(crate) const SCAN_PAGE: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Text,
    Media,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMedia {
    pub media_type: String,
    pub size: u64,
    pub digest: String,
    pub title: Option<String>,
}

/// The run of sealed bytes the content role holds the bytes of one
/// original in, and how many bytes they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawMedia {
    pub blob: String,
    pub size: u64,
}

/// How a version came to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Created,
    Written,
    Moved,
    Deleted,
}

/// An item as current state keeps it, under its id. A text's body is kept
/// beside it, under the body family. A deleted item keeps its entry as a
/// tombstone: its kind, the path it had and the version the deletion left.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemEntry {
    pub kind: ItemKind,
    /// The domain the item is in. An entry kept before domains were kept
    /// has none and is read as the default domain's.
    #[serde(default)]
    pub domain: String,
    /// The item's path, or the path it had when it was deleted.
    pub path: Path,
    /// The item's latest version. Versions run from 1 to this without a gap.
    pub version: Version,
    pub deleted: bool,
    /// The latest version that gave the item a value: its creation or its
    /// last write. A move and a deletion leave it where it was.
    pub written: Version,
    pub media: Option<StoredMedia>,
    /// The provenance of the current text, in commit order; empty for a text
    /// that is not derived, for media and for a tombstone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derivations: Vec<RecordedDerivation>,
    /// How many of a text's versions since its last keyframe the log keeps
    /// as patches. The next version's record is built from this.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub patches: u64,
    /// How many bytes those patches put in.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub patch_bytes: u64,
}

impl ItemEntry {
    /// What the text has gathered since its keyframe.
    pub fn gathered(&self) -> Gathered {
        Gathered {
            patches: self.patches,
            bytes: self.patch_bytes,
        }
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde hands a skip predicate a reference"
)]
fn is_zero(count: &u64) -> bool {
    *count == 0
}

/// One part a text version changed in the body of the version before:
/// where the part started, how many bytes went and how many came.
pub type Changed = [u64; 3];

/// What a path points at now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathEntry {
    pub item_id: ItemId,
    pub version: Version,
    pub kind: ItemKind,
    /// Whether the item's current value carries provenance.
    pub derived: bool,
}

/// One version of an item: where it was committed, how the item changed,
/// the path it had then, and who asked. The value is in the log at
/// `position`. A text's row also says which parts of the version before it
/// changed; a row an earlier program wrote does not.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VersionRow {
    pub version: Version,
    pub position: Position,
    pub change: Change,
    pub path: Path,
    pub initiated_by: String,
    pub intent: String,
    pub occurred_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_kind: Option<AttributionRecordActorKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<Vec<Changed>>,
}

/// What kind of item an erase removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErasedKind {
    Text,
    Media,
    Node,
    Edge,
}

/// What an erased item leaves in current state: where the erasure was
/// recorded, the last version it had and what kind of item it was.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErasedMark {
    pub at: Position,
    pub version: Version,
    pub kind: ErasedKind,
    pub domain: String,
}

/// Who made one version and why, as a row keeps it.
#[derive(Clone, Copy, Debug)]
pub struct Who<'a> {
    pub initiated_by: &'a str,
    pub intent: &'a str,
    pub occurred_at: &'a str,
    /// Absent on a row of a record written before kinds were kept.
    pub actor_kind: Option<AttributionRecordActorKind>,
    pub on_behalf_of: Option<&'a str>,
}

impl VersionRow {
    pub fn who(&self) -> Who<'_> {
        Who {
            initiated_by: &self.initiated_by,
            intent: &self.intent,
            occurred_at: &self.occurred_at,
            actor_kind: self.actor_kind,
            on_behalf_of: self.on_behalf_of.as_deref(),
        }
    }
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("a state entry is serializable")
}

pub(crate) fn decode<T: DeserializeOwned>(family: &str, bytes: &[u8]) -> Result<T, StateError> {
    serde_json::from_slice(bytes)
        .map_err(|error| StateError::Corrupt(format!("a stored {family} does not decode: {error}")))
}

pub async fn item(view: &dyn StateView, item_id: &ItemId) -> Result<Option<ItemEntry>, StateError> {
    match view.get(&keys::item(item_id)).await? {
        Some(bytes) => item_entry(&bytes).map(Some),
        None => Ok(None),
    }
}

/// Whether an item was erased, and where it was erased.
pub async fn erased(
    view: &dyn StateView,
    item_id: &ItemId,
) -> Result<Option<ErasedMark>, StateError> {
    match view.get(&keys::erased(item_id)).await? {
        Some(bytes) => decode("erased mark", &bytes).map(Some),
        None => Ok(None),
    }
}

/// The last position a baseline replaced, once a reclaim record is folded:
/// history is read after it. `None` before any reclaim.
pub async fn earliest(view: &dyn StateView) -> Result<Option<Position>, StateError> {
    match view.get(&keys::earliest()).await? {
        Some(bytes) => decode("earliest position", &bytes).map(Some),
        None => Ok(None),
    }
}

/// How many versions of an item reference the original bytes of a digest.
pub async fn refs(view: &dyn StateView, digest: &str, item_id: &ItemId) -> Result<u64, StateError> {
    match view.get(&keys::refs(digest, item_id)).await? {
        Some(bytes) => decode("refs count", &bytes),
        None => Ok(0),
    }
}

/// The current body of a text item.
pub async fn body(view: &dyn StateView, item_id: &ItemId) -> Result<Option<String>, StateError> {
    match view.get(&keys::body(item_id)).await? {
        Some(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| StateError::Corrupt("a stored text body is not UTF-8".to_owned())),
        None => Ok(None),
    }
}

/// The schema version and the two counters, as the schema key keeps them.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct SchemaMark {
    pub version: u64,
    pub next_type: u64,
    pub next_field: u64,
}

/// The schema version a domain's current state stands at: 0 before any
/// declaration.
pub async fn schema_version(view: &dyn StateView, domain: &str) -> Result<u64, StateError> {
    match view.get(&keys::schema(domain)).await? {
        Some(bytes) => decode::<SchemaMark>("schema mark", &bytes).map(|mark| mark.version),
        None => Ok(0),
    }
}

/// How many current items a type of one domain has: 0 until one is
/// written.
pub async fn type_count(
    view: &dyn StateView,
    domain: &str,
    number: u64,
) -> Result<u64, StateError> {
    match view.get(&keys::type_count(domain, number)).await? {
        Some(bytes) => decode("type count", &bytes),
        None => Ok(0),
    }
}

/// The types of a domain as they stand, with the schema version and the
/// counters: in a domain other than the system's, its covenant and
/// changeset types first, then the declared ones in name order.
pub async fn schema(view: &dyn StateView, domain: &str) -> Result<Schema, StateError> {
    let mut schema = Schema::empty();
    if domain != SYSTEM_DOMAIN {
        schema.types = Schema::domain_types();
    }
    if let Some(bytes) = view.get(&keys::schema(domain)).await? {
        let mark: SchemaMark = decode("schema mark", &bytes)?;
        schema.version = mark.version;
        schema.next_type = mark.next_type;
        schema.next_field = mark.next_field;
    }
    for (_, value) in scan_all(view, keys::types(domain)).await? {
        let kept: RecordedType = decode("declared type", &value)?;
        schema.types.push(kernel_type(&kept));
    }
    Ok(schema)
}

/// What is at `path` in a domain now.
pub async fn at_path(
    view: &dyn StateView,
    domain: &str,
    path: &Path,
) -> Result<Option<PathEntry>, StateError> {
    match view.get(&keys::path(domain, path)).await? {
        Some(bytes) => decode("path entry", &bytes).map(Some),
        None => Ok(None),
    }
}

pub async fn version_row(
    view: &dyn StateView,
    item_id: &ItemId,
    version: &Version,
) -> Result<Option<VersionRow>, StateError> {
    match view.get(&keys::version(item_id, version.get())).await? {
        Some(bytes) => decode("version row", &bytes).map(Some),
        None => Ok(None),
    }
}

/// What each version of a text after `after` changed, oldest first, through
/// its latest version `latest`. `None` when a row in between does not say:
/// an earlier program wrote it.
pub async fn changes_since(
    view: &dyn StateView,
    item_id: &ItemId,
    after: u64,
    latest: u64,
) -> Result<Option<Vec<(u64, Vec<Changed>)>>, StateError> {
    let wanted = usize::try_from(latest.saturating_sub(after)).unwrap_or(usize::MAX);
    let mut rows = versions_before(view, item_id, Some(latest.saturating_add(1)), wanted).await?;
    rows.reverse();
    Ok(rows
        .into_iter()
        .map(|row| Some((row.version.get(), row.changed?)))
        .collect())
}

/// An item's version rows below `before`, newest first, at most `limit`.
pub async fn versions_before(
    view: &dyn StateView,
    item_id: &ItemId,
    before: Option<u64>,
    limit: usize,
) -> Result<Vec<VersionRow>, StateError> {
    view.scan(
        &keys::versions(item_id, before),
        Direction::Descending,
        limit,
    )
    .await?
    .iter()
    .map(|(_, bytes)| decode("version row", bytes))
    .collect()
}

/// One page of a domain's paths under `prefix`, in path order, after `after`.
/// A page shorter than [`SCAN_PAGE`] is the last one.
pub(crate) async fn path_page(
    view: &dyn StateView,
    domain: &str,
    prefix: &str,
    after: Option<&Path>,
) -> Result<Vec<(Path, PathEntry)>, StateError> {
    view.scan(
        &keys::paths(domain, prefix, after),
        Direction::Ascending,
        SCAN_PAGE,
    )
    .await?
    .iter()
    .map(|(key, bytes)| {
        let path = keys::path_of(domain, key)
            .ok_or_else(|| StateError::Corrupt("a path key does not parse".to_owned()))?;
        Ok((path, decode("path entry", bytes)?))
    })
    .collect()
}

/// One page of the items that cite `source`, in id order, after `after`.
pub(crate) async fn citer_page(
    view: &dyn StateView,
    source: &ItemId,
    after: Option<&ItemId>,
) -> Result<Vec<ItemId>, StateError> {
    view.scan(
        &keys::citers(source, after),
        Direction::Ascending,
        SCAN_PAGE,
    )
    .await?
    .iter()
    .map(|(key, _)| {
        keys::cited_of(key)
            .map(|(_, citer)| citer)
            .ok_or_else(|| StateError::Corrupt("a citation key does not parse".to_owned()))
    })
    .collect()
}

/// Every entry of a key range, page by page. For folds over a whole family:
/// rebuilding a derived copy, or a test that reads the state back.
pub async fn scan_all(
    view: &dyn StateView,
    range: KeyRange,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StateError> {
    let mut range = range;
    let mut entries = Vec::new();
    loop {
        let page = view.scan(&range, Direction::Ascending, SCAN_PAGE).await?;
        let last = page.len() < SCAN_PAGE;
        if let Some((key, _)) = page.last() {
            let mut next = key.clone();
            next.push(0);
            range.start = next;
        }
        entries.extend(page);
        if last {
            return Ok(entries);
        }
    }
}

/// A scanned item entry, decoded. For the same folds as [`scan_all`].
pub fn item_entry(bytes: &[u8]) -> Result<ItemEntry, StateError> {
    let mut entry: ItemEntry = decode("item entry", bytes)?;
    if entry.domain.is_empty() {
        // Before there were domains, every item was in the default one.
        DEFAULT_DOMAIN.clone_into(&mut entry.domain);
    }
    Ok(entry)
}

/// A scanned version row, decoded.
pub fn version_entry(bytes: &[u8]) -> Result<VersionRow, StateError> {
    decode("version row", bytes)
}

/// A scanned path entry, decoded.
pub fn path_entry(bytes: &[u8]) -> Result<PathEntry, StateError> {
    decode("path entry", bytes)
}
