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
//! in the log, at the positions the rows name.

use std::collections::BTreeSet;

use engram_contract::{ItemId, Path, Position, TenantId, Version};

use crate::keys::{self, DEFAULT_DOMAIN};
use crate::overlay::Overlay;
use crate::ports::{LoadError, LogError, LogStore, StateError, StateStore, StateView, Write};
use crate::record::{
    AttributionRecord, LogRecord, RecordedDerivation, RecordedEffect, RecordedValue,
};
use crate::seal::read_opened;
use crate::state::{self, Change, ItemEntry, ItemKind, PathEntry, StoredMedia, VersionRow};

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
    // The keys of current state are those of the one domain this program
    // serves; a record judged in another does not belong in them.
    if record.domain != DEFAULT_DOMAIN {
        return Err(FoldError::Refused(format!(
            "record {} was judged in domain `{}`; this program serves `{DEFAULT_DOMAIN}`",
            record.position, record.domain
        )));
    }
    let mut overlay = Overlay::new(view);
    let mut writes = Vec::new();
    for (index, effect) in record.effects.iter().enumerate() {
        // The row of an effect names the envelope that caused it.
        let row = RowSource {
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
            } => put(&overlay, &row, item_id, path, version, value).await?,
            RecordedEffect::DeleteNode {
                item_id,
                path,
                version,
            } => delete(&overlay, &row, item_id, path, version).await?,
            RecordedEffect::PutType {
                type_,
                schema_version,
                next_type,
                next_field,
            } => vec![
                Write::Put(
                    keys::type_named(DEFAULT_DOMAIN, &type_.name),
                    state::encode(type_),
                ),
                Write::Put(
                    keys::schema(DEFAULT_DOMAIN),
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

/// What a version row takes from its record.
struct RowSource<'a> {
    position: u64,
    attribution: Option<&'a AttributionRecord>,
}

impl RowSource<'_> {
    fn row(&self, version: &Version, change: Change, path: &Path) -> VersionRow {
        let by = self.attribution;
        VersionRow {
            version: version.clone(),
            position: Position::from(self.position),
            change,
            path: path.clone(),
            initiated_by: by.map_or_else(String::new, |by| by.initiated_by.clone()),
            intent: by.map_or_else(String::new, |by| by.intent.clone()),
            occurred_at: by.map_or_else(String::new, |by| by.occurred_at.clone()),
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
    let known = old.map_or(0, |entry| entry.version.get());
    if old.is_some_and(|entry| entry.deleted) {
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
) -> Result<Vec<Write>, FoldError> {
    let old = state::item(view, item_id).await?;
    follows(row.position, old.as_ref(), version, Effect::Put)?;
    let mut writes = Vec::new();
    let change = match &old {
        Some(old) if &old.path != path => {
            free_path(view, &old.path, item_id, &mut writes).await?;
            Change::Moved
        }
        Some(_) => Change::Written,
        None => Change::Created,
    };
    let (kind, media, derivations) = match value {
        RecordedValue::Text { body, derivations } => {
            writes.push(Write::Put(keys::body(item_id), body.as_bytes().to_vec()));
            (ItemKind::Text, None, derivations.clone())
        }
        RecordedValue::Media {
            media_type,
            size,
            digest,
            title,
        } => (
            ItemKind::Media,
            Some(StoredMedia {
                media_type: media_type.clone(),
                size: *size,
                digest: digest.clone(),
                title: title.clone(),
            }),
            Vec::new(),
        ),
    };
    let before = old.as_ref().map_or(&[][..], |old| &old.derivations);
    recite(item_id, before, &derivations, &mut writes);
    // A move carries the value along; only a creation or a write gives one.
    let written = match (&old, change) {
        (Some(old), Change::Moved) => old.written.clone(),
        _ => version.clone(),
    };
    writes.push(Write::Put(
        keys::path(DEFAULT_DOMAIN, path),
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
            path: path.clone(),
            version: version.clone(),
            deleted: false,
            written,
            media,
            derivations,
        }),
    ));
    writes.push(Write::Put(
        keys::version(item_id, version.get()),
        state::encode(&row.row(version, change, path)),
    ));
    Ok(writes)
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
    free_path(view, path, item_id, &mut writes).await?;
    writes.push(Write::Put(
        keys::item(item_id),
        state::encode(&ItemEntry {
            kind: old.kind,
            path: path.clone(),
            version: version.clone(),
            deleted: true,
            written: old.written,
            media: None,
            derivations: Vec::new(),
        }),
    ));
    writes.push(Write::Put(
        keys::version(item_id, version.get()),
        state::encode(&row.row(version, Change::Deleted, path)),
    ));
    Ok(writes)
}

/// Free a path, but only if it still names this item.
async fn free_path(
    view: &dyn StateView,
    path: &Path,
    item_id: &ItemId,
    writes: &mut Vec<Write>,
) -> Result<(), StateError> {
    if state::at_path(view, path)
        .await?
        .is_some_and(|entry| &entry.item_id == item_id)
    {
        writes.push(Write::Delete(keys::path(DEFAULT_DOMAIN, path)));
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
        let records = read_opened(log, tenant, Position::from(from), CATCH_UP_PAGE)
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
        let through = last.position;
        let mut overlay = Overlay::new(view.as_ref());
        let mut writes = Vec::new();
        for record in &records {
            let step = fold(&overlay, record).await.map_err(|error| match error {
                FoldError::Refused(reason) => LoadError::Maintenance(reason),
                FoldError::State(error) => LoadError::State(error),
            })?;
            overlay.stage(&step);
            writes.extend(step);
        }
        // The view may hold the state's read lock: let go of it before the
        // apply asks for the write lock.
        drop(overlay);
        drop(view);
        states
            .apply(
                tenant,
                Position::from(from),
                Position::from(through),
                &writes,
            )
            .await
            .map_err(LoadError::State)?;
    }
}
