//! The fold: what one accepted record changes in current state.
//!
//! Current state is a deterministic fold of the log, and this is the one
//! place that says how. A record becomes a list of writes to keys; the
//! backend that applies them does not know what they mean, so every backend
//! holds the same state after the same log. The commit path and the redo
//! after a restart both go through [`fold`], and nothing else puts a value
//! under a key.
//!
//! Per item the fold keeps its entry, a text's body, the path that points at
//! it, one row per version, and a key per (source, citer) for the provenance
//! of its current value. The values of past versions are not kept: they stay
//! in the log, at the positions the rows name. A text version the log keeps
//! as a patch is laid on the body the state holds; a version it keeps whole
//! replaces that body. Either way the row says which parts changed.

use std::collections::BTreeSet;

use engram_contract::{ItemId, Path, Position, TenantId, Version};
use engram_kernel::SYSTEM_DOMAIN;

use crate::keyring::Keyring;
use crate::keys::{self, Way};
use crate::overlay::Overlay;
use crate::ports::{
    KeySubject, LoadError, LogError, LogStore, StateError, StateStore, StateView, Write,
};
use crate::record::{
    AttributionRecord, LogRecord, RecordedDerivation, RecordedEdit, RecordedEffect,
    RecordedEffectKind, RecordedHunk, RecordedTarget, RecordedValue,
};
use crate::revision::{Gathered, added_by, hunks_of, patched};
use crate::seal::{OpenedRecord, read_opened};
use crate::state::{
    self, Change, Changed, ErasedKind, ItemEntry, ItemKind, PathEntry, StoredMedia, VersionRow,
};
use crate::structure::{self, StructEntry, StructKind, StructRow};

/// How many log records one redo step folds and applies together.
const CATCH_UP_PAGE: usize = 256;

/// Why a record cannot be folded.
#[derive(Debug)]
pub enum FoldError {
    /// The record cannot be the next one: folding it would leave a hole or a
    /// duplicate in an item's versions, or change an item after its
    /// tombstone. Records the commit path writes never are.
    Refused(String),
    State(StateError),
}

impl From<StateError> for FoldError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

/// The writes one committed record makes, read against `view`: the state
/// just before the record. A record's later effects see its earlier ones.
pub async fn fold(view: &dyn StateView, record: &LogRecord) -> Result<Vec<Write>, FoldError> {
    let count = record.effects.len();
    let effect_indices: Vec<usize> = (0..count).collect();
    fold_indexed(view, record, &effect_indices).await
}

/// The writes one record opened from the log makes, with the original index
/// of each effect it kept. An item whose effects were left out because its
/// key was destroyed is erased in this state too: it leaves the mark an
/// erasure leaves, at the erasure that destroyed the key, so a log that
/// stops before that erasure still answers `erased` for it.
pub(crate) async fn fold_opened(
    view: &dyn StateView,
    opened: &OpenedRecord,
) -> Result<Vec<Write>, FoldError> {
    let mut writes = dropped_marks(view, opened).await?;
    writes.extend(fold_indexed(view, &opened.record, &opened.effect_indices).await?);
    Ok(writes)
}

/// The erased marks of the items an opened record left out, one for each,
/// at the last version the record names. An item the record also erases
/// takes its mark from that erasure. The last erasure's position is left to
/// the erasures the log holds.
async fn dropped_marks(
    view: &dyn StateView,
    opened: &OpenedRecord,
) -> Result<Vec<Write>, FoldError> {
    let record = &opened.record;
    let erasing: BTreeSet<&ItemId> = record
        .effects
        .iter()
        .filter_map(|effect| match effect {
            RecordedEffect::Erase { item_id, .. } => Some(item_id),
            _ => None,
        })
        .collect();
    let mut marks: Vec<(ItemId, state::ErasedMark)> = Vec::new();
    for dropped in &opened.erased {
        let Some(version) = dropped.version.clone() else {
            continue;
        };
        if erasing.contains(&dropped.item_id) {
            continue;
        }
        let earlier = match marks.iter().find(|(item, _)| *item == dropped.item_id) {
            Some((_, mark)) => Some(mark.kind),
            None => state::erased(view, &dropped.item_id)
                .await?
                .map(|mark| mark.kind),
        };
        let kind = match dropped.op.as_str() {
            "put_node" if asked_as_media(record, &dropped.item_id) => ErasedKind::Media,
            "put_keyed_node" => ErasedKind::Node,
            "put_edge" => ErasedKind::Edge,
            "delete_structure" => earlier.unwrap_or(ErasedKind::Node),
            _ => earlier.unwrap_or(ErasedKind::Text),
        };
        let mark = state::ErasedMark {
            at: dropped.at.clone(),
            version,
            kind,
            domain: record.domain.clone(),
        };
        match marks.iter_mut().find(|(item, _)| *item == dropped.item_id) {
            Some((_, held)) => *held = mark,
            None => marks.push((dropped.item_id.clone(), mark)),
        }
    }
    Ok(marks
        .into_iter()
        .map(|(item_id, mark)| Write::Put(keys::erased(&item_id), state::encode(&mark)))
        .collect())
}

/// Whether the record asked for media under `item_id`: what stays in the
/// clear of a put whose value was sealed under a destroyed key.
fn asked_as_media(record: &LogRecord, item_id: &ItemId) -> bool {
    record.batch.iter().any(|envelope| {
        envelope.kind == "media_put"
            && match &envelope.target {
                RecordedTarget::Item { item_id: id }
                | RecordedTarget::Path { item_id: id, .. }
                | RecordedTarget::Key { item_id: id, .. }
                | RecordedTarget::Ends { item_id: id, .. } => id == item_id,
                RecordedTarget::Type { .. } => false,
            }
    })
}

async fn fold_indexed(
    view: &dyn StateView,
    record: &LogRecord,
    effect_indices: &[usize],
) -> Result<Vec<Write>, FoldError> {
    // A record writes the keys of the domain it was judged in. The system
    // domain holds only its own nodes.
    let system = record.domain == SYSTEM_DOMAIN;
    let mut overlay = Overlay::new(view);
    let mut writes = Vec::new();
    // A reclaim record has no effects: it moves where history can be read
    // from.
    if let Some(reclaim) = &record.reclaim {
        writes.push(Write::Put(
            keys::earliest(),
            state::encode(&Position::from(reclaim.through.get())),
        ));
    }
    for (kept, effect) in record.effects.iter().enumerate() {
        let index = effect_indices.get(kept).copied().unwrap_or(kept);
        if system
            && !matches!(
                effect,
                RecordedEffect::PutKeyedNode { .. } | RecordedEffect::DeleteStructure { .. }
            )
        {
            return Err(FoldError::Refused(format!(
                "record {} writes something other than a node in `{SYSTEM_DOMAIN}`",
                record.position
            )));
        }
        // The row of an effect names the envelope that caused it.
        let row = RowSource {
            domain: &record.domain,
            position: record.position,
            attribution: record
                .attribution
                .get(index)
                .or_else(|| record.attribution.last()),
        };
        let step = match effect {
            RecordedEffect::PutNode {
                item_id,
                path,
                version,
                value,
                reclaimed,
            } => {
                let kept = Kept::of(*reclaimed);
                put(&overlay, &row, item_id, path, version, value, kept).await?
            }
            RecordedEffect::DeleteNode {
                item_id,
                path,
                version,
            } => delete(&overlay, &row, item_id, path, version).await?,
            RecordedEffect::PutKeyedNode { reclaimed, .. }
            | RecordedEffect::PutEdge { reclaimed, .. } => {
                let (item_id, entry) =
                    structure::entry_of(effect, row.domain).ok_or_else(|| {
                        FoldError::Refused(format!(
                            "record {} writes structure that does not read as a node or an edge",
                            record.position
                        ))
                    })?;
                put_structure(&overlay, &row, item_id, entry, Kept::of(*reclaimed)).await?
            }
            RecordedEffect::DeleteStructure { item_id, version } => {
                delete_structure(&overlay, &row, item_id, version).await?
            }
            RecordedEffect::Erase {
                item_id,
                version,
                kind,
            } => erase(&overlay, &row, item_id, version, *kind).await?,
            RecordedEffect::PutType {
                type_,
                schema_version,
                next_type,
                next_field,
            } => vec![
                Write::Put(
                    keys::type_named(&record.domain, &type_.name),
                    state::encode(type_),
                ),
                Write::Put(
                    keys::schema(&record.domain),
                    state::encode(&state::SchemaMark {
                        version: *schema_version,
                        next_type: *next_type,
                        next_field: *next_field,
                    }),
                ),
            ],
        };
        overlay.stage(&step);
        writes.extend(step);
    }
    Ok(writes)
}

/// Erase an item with all its versions: every family that holds something
/// of it is cleared in one place, and the mark of where and as what it was
/// erased is left.
async fn erase(
    view: &dyn StateView,
    row: &RowSource<'_>,
    item_id: &ItemId,
    version: &Version,
    kind: RecordedEffectKind,
) -> Result<Vec<Write>, FoldError> {
    let mut writes = Vec::new();
    erase_families(view, row.domain, item_id, &mut writes).await?;
    writes.push(Write::Put(
        keys::last_erasure(),
        state::encode(&Position::from(row.position)),
    ));
    writes.push(Write::Put(
        keys::erased(item_id),
        state::encode(&state::ErasedMark {
            at: Position::from(row.position),
            version: version.clone(),
            kind: match kind {
                RecordedEffectKind::Text => ErasedKind::Text,
                RecordedEffectKind::Media => ErasedKind::Media,
                RecordedEffectKind::Node => ErasedKind::Node,
                RecordedEffectKind::Edge => ErasedKind::Edge,
            },
            domain: row.domain.to_owned(),
        }),
    ));
    Ok(writes)
}

/// The families an erasure deletes for one item: its body, entry, path,
/// version rows, structure, address keys, type count and citations. This
/// list lives here and nowhere else.
async fn erase_families(
    view: &dyn StateView,
    domain: &str,
    item_id: &ItemId,
    writes: &mut Vec<Write>,
) -> Result<(), FoldError> {
    if let Some(entry) = state::item(view, item_id).await? {
        let home = if entry.domain.is_empty() {
            domain
        } else {
            &entry.domain
        };
        writes.push(Write::Delete(keys::body(item_id)));
        writes.push(Write::Delete(keys::item(item_id)));
        free_path(view, home, &entry.path, item_id, writes).await?;
        for number in 1..=entry.version.get() {
            writes.push(Write::Delete(keys::version(item_id, number)));
        }
        recite(item_id, &entry.derivations, &[], writes);
    }
    if let Some(entry) = structure::entry(view, item_id).await? {
        let home = if entry.domain.is_empty() {
            domain
        } else {
            &entry.domain
        };
        if !entry.deleted {
            for key in address_keys(home, item_id, &entry)? {
                writes.push(Write::Delete(key));
            }
            recount(view, home, entry.type_number, Tally::Fewer, writes).await?;
        }
        writes.push(Write::Delete(keys::structure(item_id)));
        for number in 1..=entry.version.get() {
            writes.push(Write::Delete(keys::version(item_id, number)));
        }
        recite(item_id, &entry.derivations, &[], writes);
    }
    forget_references(view, item_id, writes).await?;
    Ok(())
}

/// What the references in current state say of one item: the keys it holds
/// to original bytes, by digest, and every digest another item holds.
struct References {
    mine: std::collections::BTreeMap<String, Vec<Vec<u8>>>,
    others: BTreeSet<String>,
}

/// The references in current state, split by whose they are. A holder in
/// `ignored` is left out of both sides: the items an erasure removes
/// together cannot keep each other's runs alive.
async fn references_of(
    view: &dyn StateView,
    item_id: &ItemId,
    ignored: &BTreeSet<ItemId>,
) -> Result<References, StateError> {
    let mut references = References {
        mine: std::collections::BTreeMap::new(),
        others: BTreeSet::new(),
    };
    for (key, _) in state::scan_all(view, keys::all_refs()).await? {
        let Some((digest, holder)) = keys::refs_of(&key) else {
            continue;
        };
        if &holder == item_id {
            references.mine.entry(digest).or_default().push(key);
        } else if !ignored.contains(&holder) {
            references.others.insert(digest);
        }
    }
    Ok(references)
}

/// The runs of original bytes an erasure of `items` leaves to no one: each
/// digest they cite that no other item cites, as current state has it before
/// the erasure applies. The same reading decides which references the fold
/// deletes, so a copy and its key cannot disagree about who still holds a
/// run.
pub(crate) async fn orphaned_bytes(
    view: &dyn StateView,
    items: &BTreeSet<ItemId>,
) -> Result<Vec<crate::ports::BlobId>, StateError> {
    let mut runs = Vec::new();
    for item_id in items {
        let References { mine, others } = references_of(view, item_id, items).await?;
        for digest in mine.keys().filter(|digest| !others.contains(*digest)) {
            let Some(bytes) = view.get(&keys::raw(digest)).await? else {
                continue;
            };
            let stored: state::RawMedia = state::decode("original bytes", &bytes)?;
            let Some(blob) = crate::ports::BlobId::new(&stored.blob) else {
                return Err(StateError::Corrupt(format!(
                    "a stored run name does not read: {}",
                    stored.blob
                )));
            };
            if !runs.contains(&blob) {
                runs.push(blob);
            }
        }
    }
    Ok(runs)
}

/// Delete the references an item holds to original bytes, and the original's
/// run when no other item references it.
async fn forget_references(
    view: &dyn StateView,
    item_id: &ItemId,
    writes: &mut Vec<Write>,
) -> Result<(), StateError> {
    let none = BTreeSet::new();
    let References { mine, others } = references_of(view, item_id, &none).await?;
    for (digest, keys_) in mine {
        for key in keys_ {
            writes.push(Write::Delete(key));
        }
        if !others.contains(&digest) {
            writes.push(Write::Delete(keys::raw(&digest)));
        }
    }
    Ok(())
}

/// What a version row takes from its record.
struct RowSource<'a> {
    /// The domain the record was judged in: the one its structure is keyed by.
    domain: &'a str,
    position: u64,
    attribution: Option<&'a AttributionRecord>,
}

impl RowSource<'_> {
    fn structure_row(&self, version: &Version, change: Change) -> StructRow {
        let by = self.attribution;
        StructRow {
            version: version.clone(),
            position: Position::from(self.position),
            change,
            initiated_by: by.map_or_else(String::new, |by| by.initiated_by.clone()),
            intent: by.map_or_else(String::new, |by| by.intent.clone()),
            occurred_at: by.map_or_else(String::new, |by| by.occurred_at.clone()),
            actor_kind: by.and_then(|by| by.actor_kind),
            on_behalf_of: by.and_then(|by| by.on_behalf_of.clone()),
        }
    }

    fn row(
        &self,
        version: &Version,
        change: Change,
        path: &Path,
        changed: Option<Vec<Changed>>,
    ) -> VersionRow {
        let by = self.attribution;
        VersionRow {
            version: version.clone(),
            position: Position::from(self.position),
            change,
            path: path.clone(),
            initiated_by: by.map_or_else(String::new, |by| by.initiated_by.clone()),
            intent: by.map_or_else(String::new, |by| by.intent.clone()),
            occurred_at: by.map_or_else(String::new, |by| by.occurred_at.clone()),
            actor_kind: by.and_then(|by| by.actor_kind),
            on_behalf_of: by.and_then(|by| by.on_behalf_of.clone()),
            changed,
        }
    }
}

/// What a text version leaves in current state besides its provenance.
struct TextKept {
    body: String,
    /// The parts of the version before that it changed.
    changed: Vec<RecordedHunk>,
    /// What the item has gathered since its keyframe, this version counted.
    gathered: Gathered,
}

/// A whole text as current state takes it. A record that does not say
/// what the text changed was written before records said so: the change
/// is what is left of both bodies after their common ends are cut off.
async fn whole_text(
    view: &dyn StateView,
    item_id: &ItemId,
    old: Option<&ItemEntry>,
    body: &str,
    said: &[RecordedHunk],
) -> Result<TextKept, StateError> {
    let changed = if said.is_empty() && old.is_some_and(|old| old.kind == ItemKind::Text) {
        let before = state::body(view, item_id).await?.unwrap_or_default();
        engram_kernel::edit::trim(&before, body)
            .iter()
            .map(|edit| hunks_of(&[RecordedEdit::from(edit)]))
            .next()
            .unwrap_or_default()
    } else {
        said.to_vec()
    };
    Ok(TextKept {
        body: body.to_owned(),
        changed,
        gathered: Gathered::default(),
    })
}

/// A patched text as current state takes it: the parts replaced in the
/// body the state holds. The patch has to be laid on the version it was
/// made from, which is the one before it, at the position it names.
async fn patched_text(
    view: &dyn StateView,
    row: &RowSource<'_>,
    item_id: &ItemId,
    old: Option<&ItemEntry>,
    base: u64,
    edits: &[RecordedEdit],
) -> Result<TextKept, FoldError> {
    let at = row.position;
    let refused = |why: &str| FoldError::Refused(format!("record {at} patches {why}"));
    let old = old
        .filter(|old| old.kind == ItemKind::Text)
        .ok_or_else(|| refused("an item that has no text"))?;
    let before = state::version_row(view, item_id, &old.version).await?;
    if before.is_none_or(|before| before.position.0 != base) {
        return Err(refused("a version that is not the one before it"));
    }
    let body = state::body(view, item_id).await?.unwrap_or_default();
    let body = patched(&body, edits)
        .ok_or_else(|| refused("a text with parts that do not fit the version before"))?;
    Ok(TextKept {
        body,
        changed: hunks_of(edits),
        gathered: old.gathered().and(added_by(edits)),
    })
}

/// Whether a version a put leaves is still kept, or a baseline keeps only
/// what the item's later versions are folded against.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kept {
    Readable,
    /// The version was reclaimed: it leaves no row, and counts toward no
    /// original's references.
    Reclaimed,
}

impl Kept {
    fn of(reclaimed: Option<bool>) -> Self {
        if reclaimed == Some(true) {
            Self::Reclaimed
        } else {
            Self::Readable
        }
    }
}

/// Whether an effect is the next change of its item.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    Put,
    Delete,
}

/// Refuse an effect that is not the next change of its item: every effect
/// carries the version after the item's latest, a delete needs an item, and
/// nothing follows a tombstone, because item ids are never reused.
fn follows(
    position: u64,
    old: Option<&ItemEntry>,
    version: &Version,
    effect: Effect,
) -> Result<(), FoldError> {
    let latest = old.map(|entry| (entry.version.get(), entry.deleted));
    next_change(position, latest, version, effect)
}

/// The same rule for anything kept under an identifier: `latest` is its
/// newest version and whether that is a tombstone, or nothing.
fn next_change(
    position: u64,
    latest: Option<(u64, bool)>,
    version: &Version,
    effect: Effect,
) -> Result<(), FoldError> {
    let known = latest.map_or(0, |(version, _)| version);
    if latest.is_some_and(|(_, deleted)| deleted) {
        return Err(FoldError::Refused(format!(
            "record {position} changes an item after its tombstone"
        )));
    }
    if effect == Effect::Delete && known == 0 {
        return Err(FoldError::Refused(format!(
            "record {position} deletes an item that does not exist"
        )));
    }
    if version.get() != known + 1 {
        return Err(FoldError::Refused(format!(
            "record {position} carries version {} of an item with {known} versions",
            version.get()
        )));
    }
    Ok(())
}

/// Make a put's node current at its path: a new item is created, the same
/// item at another path has moved and frees the old one, anything else is
/// written.
async fn put(
    view: &dyn StateView,
    row: &RowSource<'_>,
    item_id: &ItemId,
    path: &Path,
    version: &Version,
    value: &RecordedValue,
    kept: Kept,
) -> Result<Vec<Write>, FoldError> {
    let old = state::item(view, item_id).await?;
    follows(row.position, old.as_ref(), version, Effect::Put)?;
    let mut writes = Vec::new();
    let change = match &old {
        Some(old) if &old.path != path => {
            free_path(view, row.domain, &old.path, item_id, &mut writes).await?;
            Change::Moved
        }
        Some(_) => Change::Written,
        None => Change::Created,
    };
    let (kind, media, derivations, text) =
        value_kept(view, row, item_id, old.as_ref(), value, kept, &mut writes).await?;
    let gathered = text
        .as_ref()
        .map_or_else(Gathered::default, |text| text.gathered);
    let changed = text.map(|text| {
        writes.push(Write::Put(keys::body(item_id), text.body.into_bytes()));
        text.changed
            .iter()
            .map(|hunk| [hunk.start, hunk.old_len, hunk.new_len])
            .collect()
    });
    let before = old.as_ref().map_or(&[][..], |old| &old.derivations);
    recite(item_id, before, &derivations, &mut writes);
    // A move carries the value along; only a creation or a write gives one.
    let written = match (&old, change) {
        (Some(old), Change::Moved) => old.written.clone(),
        _ => version.clone(),
    };
    writes.push(Write::Put(
        keys::path(row.domain, path),
        state::encode(&PathEntry {
            item_id: item_id.clone(),
            version: version.clone(),
            kind,
            derived: !derivations.is_empty(),
        }),
    ));
    writes.push(Write::Put(
        keys::item(item_id),
        state::encode(&ItemEntry {
            kind,
            domain: row.domain.to_owned(),
            path: path.clone(),
            version: version.clone(),
            deleted: false,
            written,
            media,
            derivations,
            patches: gathered.patches,
            patch_bytes: gathered.bytes,
        }),
    ));
    if kept == Kept::Readable {
        writes.push(Write::Put(
            keys::version(item_id, version.get()),
            state::encode(&row.row(version, change, path, changed)),
        ));
    }
    Ok(writes)
}

/// What a value leaves on an item beside its row: its kind, its media and
/// its provenance, and the text it takes. A media value also names the run
/// its bytes are kept in and counts the item among its referrers.
async fn value_kept(
    view: &dyn StateView,
    row: &RowSource<'_>,
    item_id: &ItemId,
    old: Option<&ItemEntry>,
    value: &RecordedValue,
    kept: Kept,
    writes: &mut Vec<Write>,
) -> Result<
    (
        ItemKind,
        Option<StoredMedia>,
        Vec<RecordedDerivation>,
        Option<TextKept>,
    ),
    FoldError,
> {
    Ok(match value {
        RecordedValue::Text {
            body,
            derivations,
            changed,
            continued,
        } => {
            let kept = match continued {
                Some(gathered) => TextKept {
                    body: body.clone(),
                    changed: changed.clone(),
                    gathered: Gathered {
                        patches: gathered.patches,
                        bytes: gathered.bytes,
                    },
                },
                None => whole_text(view, item_id, old, body, changed).await?,
            };
            (ItemKind::Text, None, derivations.clone(), Some(kept))
        }
        RecordedValue::TextPatch {
            base,
            edits,
            derivations,
        } => {
            let kept = patched_text(view, row, item_id, old, base.get(), edits).await?;
            (ItemKind::Text, None, derivations.clone(), Some(kept))
        }
        RecordedValue::Media {
            media_type,
            size,
            digest,
            title,
            blob,
        } => {
            if kept == Kept::Readable {
                if let Some(write) = note_run(view, digest, *size, blob.as_deref()).await? {
                    writes.push(write);
                }
                let held = state::refs(view, digest, item_id).await?.saturating_add(1);
                writes.push(Write::Put(
                    keys::refs(digest, item_id),
                    state::encode(&held),
                ));
            }
            (
                ItemKind::Media,
                Some(StoredMedia {
                    media_type: media_type.clone(),
                    size: *size,
                    digest: digest.clone(),
                    title: title.clone(),
                }),
                Vec::new(),
                None,
            )
        }
    })
}

/// Name the run that holds a digest in current state, once: the first
/// record to cite these bytes writes it; a later one leaves it as it
/// stands.
async fn note_run(
    view: &dyn StateView,
    digest: &str,
    size: u64,
    blob: Option<&str>,
) -> Result<Option<Write>, FoldError> {
    let Some(blob) = blob else {
        return Ok(None);
    };
    if view.get(&keys::raw(digest)).await?.is_some() {
        return Ok(None);
    }
    Ok(Some(Write::Put(
        keys::raw(digest),
        state::encode(&state::RawMedia {
            blob: blob.to_owned(),
            size,
        }),
    )))
}

/// Leave an item's tombstone: its entry stays, marked deleted, with the path
/// it had; its body, its path and what it cited go. What cites it stays.
async fn delete(
    view: &dyn StateView,
    row: &RowSource<'_>,
    item_id: &ItemId,
    path: &Path,
    version: &Version,
) -> Result<Vec<Write>, FoldError> {
    let old = state::item(view, item_id).await?;
    follows(row.position, old.as_ref(), version, Effect::Delete)?;
    let Some(old) = old else {
        return Err(FoldError::Refused(format!(
            "record {} deletes an item that does not exist",
            row.position
        )));
    };
    let mut writes = Vec::new();
    recite(item_id, &old.derivations, &[], &mut writes);
    writes.push(Write::Delete(keys::body(item_id)));
    free_path(view, row.domain, path, item_id, &mut writes).await?;
    writes.push(Write::Put(
        keys::item(item_id),
        state::encode(&ItemEntry {
            kind: old.kind,
            domain: row.domain.to_owned(),
            path: path.clone(),
            version: version.clone(),
            deleted: true,
            written: old.written,
            media: None,
            derivations: Vec::new(),
            patches: 0,
            patch_bytes: 0,
        }),
    ));
    writes.push(Write::Put(
        keys::version(item_id, version.get()),
        state::encode(&row.row(version, Change::Deleted, path, None)),
    ));
    Ok(writes)
}

/// The keys that make a node or an edge findable by its address: a node by
/// its type and key; an edge by its type and ends, and at each of its ends.
fn address_keys(
    domain: &str,
    item_id: &ItemId,
    entry: &StructEntry,
) -> Result<Vec<Vec<u8>>, FoldError> {
    let broken = || FoldError::Refused("a node or an edge is kept without its address".to_owned());
    Ok(match entry.kind {
        StructKind::Node => {
            let key = entry.key.as_deref().ok_or_else(broken)?;
            vec![keys::node_key(domain, entry.type_number, key)]
        }
        StructKind::Edge => {
            let from = entry.from.as_ref().ok_or_else(broken)?;
            let to = entry.to.as_ref().ok_or_else(broken)?;
            vec![
                keys::ends(domain, entry.type_number, from, to),
                keys::adjacent(from, Way::Out, entry.type_number, to, item_id),
                keys::adjacent(to, Way::In, entry.type_number, from, item_id),
            ]
        }
    })
}

/// Which way the count of a type's current items moves.
#[derive(Clone, Copy)]
enum Tally {
    More,
    Fewer,
}

/// Move the count of current items of a declared type by one.
async fn recount(
    view: &dyn StateView,
    domain: &str,
    type_number: u64,
    tally: Tally,
    writes: &mut Vec<Write>,
) -> Result<(), StateError> {
    let count = state::type_count(view, domain, type_number).await?;
    let count = match tally {
        Tally::More => count.saturating_add(1),
        Tally::Fewer => count.saturating_sub(1),
    };
    if count == 0 {
        writes.push(Write::Delete(keys::type_count(domain, type_number)));
    } else {
        writes.push(Write::Put(
            keys::type_count(domain, type_number),
            state::encode(&count),
        ));
    }
    Ok(())
}

/// Make a put's node or edge current. A new one becomes findable by its
/// address and is counted under its type; one that exists takes the value
/// whole and stays where it is.
async fn put_structure(
    view: &dyn StateView,
    row: &RowSource<'_>,
    item_id: &ItemId,
    entry: StructEntry,
    kept: Kept,
) -> Result<Vec<Write>, FoldError> {
    let old = structure::entry(view, item_id).await?;
    let latest = old.as_ref().map(|old| (old.version.get(), old.deleted));
    next_change(row.position, latest, &entry.version, Effect::Put)?;
    let mut writes = Vec::new();
    let change = if old.is_some() {
        Change::Written
    } else {
        // The address leads to the item: the first key holds the id, the
        // adjacency keys hold nothing.
        for (index, key) in address_keys(row.domain, item_id, &entry)?
            .into_iter()
            .enumerate()
        {
            let value = if index == 0 {
                item_id.as_bytes().to_vec()
            } else {
                Vec::new()
            };
            writes.push(Write::Put(key, value));
        }
        recount(
            view,
            row.domain,
            entry.type_number,
            Tally::More,
            &mut writes,
        )
        .await?;
        Change::Created
    };
    let before = old.as_ref().map_or(&[][..], |old| &old.derivations);
    recite(item_id, before, &entry.derivations, &mut writes);
    if kept == Kept::Readable {
        writes.push(Write::Put(
            keys::version(item_id, entry.version.get()),
            state::encode(&row.structure_row(&entry.version, change)),
        ));
    }
    writes.push(Write::Put(keys::structure(item_id), state::encode(&entry)));
    Ok(writes)
}

/// Leave a node's or an edge's tombstone: it is no longer findable by its
/// address, no longer counted, cites nothing, and keeps its entry.
async fn delete_structure(
    view: &dyn StateView,
    row: &RowSource<'_>,
    item_id: &ItemId,
    version: &Version,
) -> Result<Vec<Write>, FoldError> {
    let old = structure::entry(view, item_id).await?;
    let latest = old.as_ref().map(|old| (old.version.get(), old.deleted));
    next_change(row.position, latest, version, Effect::Delete)?;
    let Some(old) = old else {
        return Err(FoldError::Refused(format!(
            "record {} deletes a node or an edge that does not exist",
            row.position
        )));
    };
    let mut writes: Vec<Write> = address_keys(row.domain, item_id, &old)?
        .into_iter()
        .map(Write::Delete)
        .collect();
    recount(view, row.domain, old.type_number, Tally::Fewer, &mut writes).await?;
    recite(item_id, &old.derivations, &[], &mut writes);
    writes.push(Write::Put(
        keys::version(item_id, version.get()),
        state::encode(&row.structure_row(version, Change::Deleted)),
    ));
    writes.push(Write::Put(
        keys::structure(item_id),
        state::encode(&StructEntry {
            version: version.clone(),
            deleted: true,
            fields: Vec::new(),
            derivations: Vec::new(),
            ..old
        }),
    ));
    Ok(writes)
}

/// Free a path, but only if it still names this item.
async fn free_path(
    view: &dyn StateView,
    domain: &str,
    path: &Path,
    item_id: &ItemId,
    writes: &mut Vec<Write>,
) -> Result<(), StateError> {
    if state::at_path(view, domain, path)
        .await?
        .is_some_and(|entry| &entry.item_id == item_id)
    {
        writes.push(Write::Delete(keys::path(domain, path)));
    }
    Ok(())
}

/// Move `item` in the index of citers from the sources `before` cites to the
/// sources `after` cites: first out of every old one, then into every new
/// one, so an item that keeps citing a source stays under it.
fn recite(
    item: &ItemId,
    before: &[RecordedDerivation],
    after: &[RecordedDerivation],
    writes: &mut Vec<Write>,
) {
    for source in cited_sources(before) {
        writes.push(Write::Delete(keys::cited(&source, item)));
    }
    for source in cited_sources(after) {
        writes.push(Write::Put(keys::cited(&source, item), Vec::new()));
    }
}

/// Every item a set of provenance records cites.
fn cited_sources(derivations: &[RecordedDerivation]) -> BTreeSet<ItemId> {
    derivations
        .iter()
        .flat_map(|derivation| &derivation.citations)
        .map(|citation| citation.item_id.clone())
        .collect()
}

/// Bring the tenant's current state up to its log: redo, from the state's
/// own watermark, every record it has not folded yet. Returns the log head
/// the state now stands at.
///
/// The state is a cache of this fold. A state behind the log is caught up;
/// a state that claims to be ahead of the log stops the redo, because that
/// is a lost log tail and not a stale cache.
pub async fn catch_up(
    tenant: &TenantId,
    log: &dyn LogStore,
    states: &dyn StateStore,
    keyring: &Keyring,
) -> Result<Position, LoadError> {
    let head = log.head(tenant).await.map_err(LoadError::Log)?;
    loop {
        let view = states.view(tenant).await.map_err(LoadError::State)?;
        let watermark = view.watermark().0;
        if watermark > head.0 {
            return Err(LoadError::Maintenance(format!(
                "state watermark {watermark} is ahead of the log head {}",
                head.0
            )));
        }
        if watermark == head.0 {
            return Ok(head);
        }
        let from = watermark + 1;
        let records = read_opened(log, tenant, Position::from(from), CATCH_UP_PAGE, keyring)
            .await
            .map_err(|error| match error {
                LogError::Corrupt(detail) | LogError::Maintenance(detail) => {
                    LoadError::Maintenance(detail)
                }
                other @ (LogError::Io(_) | LogError::NotWriter) => LoadError::Log(other),
            })?;
        let Some(last) = records.last() else {
            return Err(LoadError::Maintenance(format!(
                "the log has a hole at position {from}"
            )));
        };
        let through = last.record.position;
        // Key destruction is redone before the state's watermark passes the
        // erasure that asked for it: a crash between the append and the
        // destruction leaves the mark only in the log, and redoing it is
        // idempotent. What the erasures of the page leave to no one is read
        // against the state the page starts from, as the commit path reads
        // it: the runs of original bytes only the erased items cite go with
        // them.
        let erased: BTreeSet<ItemId> = records
            .iter()
            .flat_map(|opened| &opened.record.effects)
            .filter_map(|effect| match effect {
                RecordedEffect::Erase { item_id, .. } => Some(item_id.clone()),
                _ => None,
            })
            .collect();
        let runs = if erased.is_empty() {
            Vec::new()
        } else {
            orphaned_bytes(view.as_ref(), &erased)
                .await
                .map_err(LoadError::State)?
        };
        let mut overlay = Overlay::new(view.as_ref());
        let mut writes = Vec::new();
        for opened in &records {
            let step = fold_opened(&overlay, opened)
                .await
                .map_err(|error| match error {
                    FoldError::Refused(reason) => LoadError::Maintenance(reason),
                    FoldError::State(error) => LoadError::State(error),
                })?;
            overlay.stage(&step);
            writes.extend(step);
        }
        // The view may hold the state's read lock: let go of it before the
        // keys are destroyed and the apply asks for the write lock. A key
        // role that shares the state's database folds a destroyed key out
        // of its log only once no read holds it.
        drop(overlay);
        drop(view);
        for opened in &records {
            for effect in &opened.record.effects {
                if let RecordedEffect::Erase { item_id, .. } = effect {
                    let mut subjects = vec![KeySubject::Item(item_id.clone())];
                    subjects.extend(runs.iter().cloned().map(KeySubject::Blob));
                    keyring
                        .destroy(tenant, &subjects, Position::from(opened.record.position))
                        .await
                        .map_err(|error| LoadError::Maintenance(error.to_string()))?;
                }
            }
        }
        states
            .apply(
                tenant,
                Position::from(from),
                Position::from(through),
                &writes,
            )
            .await
            .map_err(LoadError::State)?;
        // A redo that carries an erasure leaves a copy on disk that says
        // the same, before anything reads it.
        if records.iter().any(|opened| {
            opened
                .record
                .effects
                .iter()
                .any(|effect| matches!(effect, RecordedEffect::Erase { .. }))
        }) {
            states.settle(tenant).await.map_err(LoadError::State)?;
        }
    }
}
