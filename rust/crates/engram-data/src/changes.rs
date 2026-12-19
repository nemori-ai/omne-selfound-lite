//! The change feed: what changed after a log position, in log order.
//!
//! The feed is read straight from the log, record by record, so it needs
//! no index to be caught up and cannot fall behind one. A record says what
//! was asked and what it came to; current state adds what a record does not
//! carry: the kind of an item a deletion names, the name of a type kept
//! under a number, and the parts of a text a version changed.
//!
//! A page is bounded and never splits a record, so the position it ends at
//! is a position to go on from: pages taken one after another hold every
//! change once, in order, whatever their size.

use engram_access::Scope as AccessScope;
use engram_contract::{
    Change, ChangeVerb, ChangedBy, ChangedByKind, ChangedKind, ChangesResult, ErrorCode, ItemId,
    NodeKey, Path, Place, PlacedPoint, PlacedRange, Position, TypeName, Version,
};
use engram_kernel::{SYSTEM_DOMAIN, Schema};

use crate::authorize::{boundary_kept, grant_kept};
use crate::domain;
use crate::graph::type_name_of;
use crate::keys::DEFAULT_DOMAIN;
use crate::offset;
use crate::read::{ReadError, Source, past_structure};
use crate::record::{
    AttributionRecord, AttributionRecordActorKind, LogRecord, RecordedEffect, RecordedEffectKind,
    RecordedSettled, RecordedTarget, RecordedType, RecordedValue,
};
use crate::seal::{ErasedEffect, OpenedRecord, read_opened};
use crate::state::{self, Changed, ItemKind};
use crate::structure::{self, StructKind};

/// The most changes a page holds, and the page size when none is asked.
/// A record whose changes alone are more makes a page of its own.
pub const CHANGES_LIMIT: u64 = 100;
/// The longest a read of the feed waits for a change, in milliseconds.
pub const CHANGES_WAIT_MS: u64 = 30_000;
/// The most places of one text change a feed entry lists.
pub const RANGES_PER_CHANGE: usize = 8;
/// How many records one read of the log asks for.
const LOG_PAGE: usize = 128;
/// How many records one read of the feed looks at before it answers: a
/// whole number of log pages, so a read never asks for part of one.
pub const RECORDS_PER_READ: usize = 4 * LOG_PAGE;

/// What a page is filtered by.
#[derive(Clone, Copy, Debug)]
pub struct Asked<'a> {
    /// The position the page starts after; absent means the empty log.
    pub since: Option<&'a Position>,
    /// Keep only text and media items whose path starts with this.
    pub prefix: Option<&'a str>,
    pub limit: Option<u64>,
}

/// One page of the feed after `asked.since`, up to the watermark of the
/// source's view.
///
/// # Errors
///
/// `since` lies past the head, the limit is over the ceiling, or the store
/// cannot be read.
pub async fn changes(source: &Source<'_>, asked: Asked<'_>) -> Result<ChangesResult, ReadError> {
    let head = source.view.watermark();
    let since = asked.since.map_or(0, |since| since.0);
    if since > head.0 {
        return Err(ReadError::new(
            ErrorCode::InvalidRequest,
            format!(
                "since {since} lies past the log head {}: no such position yet",
                head.0
            ),
        ));
    }
    // A reclaim replaced the log through `through`: the feed is read after
    // it, and an earlier cursor is answered by name.
    if let Some(through) = state::earliest(source.view).await?
        && since < through.0
    {
        return Err(ReadError::new(
            ErrorCode::HistoryExpired,
            format!(
                "history through position {} was reclaimed: the earliest readable position is \
                 {}, so the feed is read since {} or later",
                through.0,
                through.0 + 1,
                through.0
            ),
        ));
    }
    let limit = asked.limit.unwrap_or(CHANGES_LIMIT);
    if limit > CHANGES_LIMIT {
        return Err(ReadError::new(
            ErrorCode::LimitTooLarge,
            format!("limit {limit} is over the ceiling {CHANGES_LIMIT}"),
        ));
    }
    let limit = offset::bound(limit);
    let mut schema = None;
    let mut page = Vec::new();
    let mut next = since;
    let mut looked = 0;
    // A reader who does not see everything passes over most of what it
    // reads; it reads one log page a read, so its read costs what the whole
    // tenant's does, and goes on from where it stopped.
    let budget = if source.scope.sees_everything() {
        RECORDS_PER_READ
    } else {
        LOG_PAGE
    };
    'records: while next < head.0 && looked < budget {
        let records = read_opened(
            source.log,
            source.tenant,
            Position::from(next + 1),
            LOG_PAGE,
            source.keyring,
        )
        .await
        .map_err(|error| {
            ReadError::new(
                ErrorCode::Maintenance,
                format!("cannot read the log after {next}: {error:?}"),
            )
        })?;
        if records.is_empty() {
            break;
        }
        for opened in &records {
            let record = &opened.record;
            if record.position > head.0 {
                break 'records;
            }
            // A grant or a boundary is told only to a caller who may share
            // where it reaches; a record with nothing the caller sees moves
            // the feed on all the same.
            // A feed tells the changes of its domain; grants and boundaries
            // are told in the default domain's.
            let found = if record.domain == SYSTEM_DOMAIN {
                if source.scope.domain() == DEFAULT_DOMAIN {
                    governance_changes(source, record, asked.prefix).await?
                } else {
                    Vec::new()
                }
            } else if record.domain != source.scope.domain() {
                Vec::new()
            } else {
                changes_of(source, opened, asked.prefix, &mut schema).await?
            };
            if !page.is_empty() && page.len() + found.len() > limit {
                break 'records;
            }
            page.extend(found);
            next = record.position;
            looked += 1;
            if page.len() >= limit {
                break 'records;
            }
        }
    }
    Ok(ChangesResult::Served {
        partial: next < head.0,
        head,
        next: Position::from(next),
        changes: page,
    })
}

/// Which envelope of a record made an effect: the first one that settled
/// on the effect's item at the effect's version. A later envelope that
/// settled there too found it standing.
fn asked_by(record: &LogRecord, item_id: &ItemId, version: &Version) -> usize {
    record
        .receipt
        .settled
        .iter()
        .position(|settled| {
            matches!(settled, RecordedSettled::Item { item_id: id, version: at }
                if id == item_id && at == version)
        })
        .unwrap_or(0)
}

/// How an item that was not deleted changed, from the kind that was asked
/// and the version it made: an item's first version creates it.
fn verb(kind: &str, version: &Version) -> ChangeVerb {
    match kind {
        "text_append" => ChangeVerb::Appended,
        "text_edit" => ChangeVerb::Edited,
        "item_move" => ChangeVerb::Moved,
        _ if version.get() == 1 => ChangeVerb::Created,
        _ => ChangeVerb::Written,
    }
}

/// The places a text version changed, in that version's own coordinates:
/// the first few, and how many there are.
fn places(changed: &[Changed]) -> (Vec<Place>, u64) {
    let (mut added, mut taken) = (0u64, 0u64);
    let mut listed = Vec::new();
    for [start, old, new] in changed {
        let now = start.saturating_add(added).saturating_sub(taken);
        if listed.len() < RANGES_PER_CHANGE {
            listed.push(if *new == 0 {
                Place::Point(PlacedPoint { before: now })
            } else {
                Place::Range(PlacedRange {
                    start: now,
                    end: now.saturating_add(*new) - 1,
                })
            });
        }
        added = added.saturating_add(*new);
        taken = taken.saturating_add(*old);
    }
    (listed, offset::wire(changed.len()))
}

fn kept_wrong(what: &str) -> ReadError {
    ReadError::new(
        ErrorCode::Maintenance,
        format!("current state holds {what} the contract does not admit"),
    )
}

/// What a change is about, as far as its address goes.
#[derive(Default)]
struct About {
    item_id: Option<ItemId>,
    version: Option<Version>,
    path: Option<Path>,
    type_: Option<TypeName>,
    key: Option<NodeKey>,
    from: Option<ItemId>,
    to: Option<ItemId>,
}

impl About {
    fn item(item_id: &ItemId, version: &Version) -> Self {
        Self {
            item_id: Some(item_id.clone()),
            version: Some(version.clone()),
            ..Self::default()
        }
    }
}

/// The type a number stands for, by the schema as it stands; read once per
/// page, when a page first needs it.
async fn named(
    source: &Source<'_>,
    schema: &mut Option<Schema>,
    number: u64,
) -> Result<TypeName, ReadError> {
    let schema = match schema {
        Some(read) => read,
        None => schema.insert(state::schema(source.view, source.scope.domain()).await?),
    };
    type_name_of(schema, number)
}

/// What one effect of a record changed.
struct Found {
    kind: ChangedKind,
    about: About,
    /// Which envelope of the record asked for it.
    envelope: usize,
    /// Whether the effect is a deletion.
    deleted: bool,
    /// For a text, the places it changed and how many there are.
    ranges: (Vec<Place>, u64),
    /// Whether the item has since been erased.
    erased: bool,
    /// A verb the effect names on its own, such as an erasure.
    verb: Option<ChangeVerb>,
}

/// What one effect changed: the kind of thing, its address then, and for a
/// text the places.
async fn found_in(
    source: &Source<'_>,
    record: &LogRecord,
    effect: &RecordedEffect,
    schema: &mut Option<Schema>,
) -> Result<Found, ReadError> {
    Ok(match effect {
        RecordedEffect::PutNode {
            item_id,
            path,
            version,
            value,
            ..
        } => put_found(source, record, item_id, path, version, value).await?,
        RecordedEffect::DeleteNode {
            item_id,
            path,
            version,
        } => delete_found(source, record, item_id, path, version).await?,
        RecordedEffect::PutKeyedNode { .. }
        | RecordedEffect::PutEdge { .. }
        | RecordedEffect::DeleteStructure { .. } => {
            structure_found(source, record, effect, schema).await?
        }
        RecordedEffect::PutType { type_, .. } => type_found(record, type_)?,
        RecordedEffect::Erase {
            item_id,
            version,
            kind,
        } => erase_found(record, item_id, version, *kind),
    })
}

/// A text or a media put. A text's places are read off its version row.
async fn put_found(
    source: &Source<'_>,
    record: &LogRecord,
    item_id: &ItemId,
    path: &Path,
    version: &Version,
    value: &RecordedValue,
) -> Result<Found, ReadError> {
    let (kind, ranges) = if matches!(value, RecordedValue::Media { .. }) {
        (ChangedKind::Media, (Vec::new(), 0))
    } else {
        let row = state::version_row(source.view, item_id, version).await?;
        let changed = row.and_then(|row| row.changed).unwrap_or_default();
        (ChangedKind::Text, places(&changed))
    };
    Ok(Found {
        kind,
        about: About {
            path: Some(path.clone()),
            ..About::item(item_id, version)
        },
        envelope: asked_by(record, item_id, version),
        deleted: false,
        ranges,
        erased: false,
        verb: None,
    })
}

/// A deletion. The record does not say what was deleted; the tombstone
/// current state keeps does.
async fn delete_found(
    source: &Source<'_>,
    record: &LogRecord,
    item_id: &ItemId,
    path: &Path,
    version: &Version,
) -> Result<Found, ReadError> {
    Ok(Found {
        kind: match state::item(source.view, item_id).await? {
            Some(entry) if entry.kind == ItemKind::Media => ChangedKind::Media,
            _ => ChangedKind::Text,
        },
        about: About {
            path: Some(path.clone()),
            ..About::item(item_id, version)
        },
        envelope: asked_by(record, item_id, version),
        deleted: true,
        ranges: (Vec::new(), 0),
        erased: false,
        verb: None,
    })
}

/// A keyed node, an edge, or their deletion: the entry the record carries,
/// or the tombstone current state keeps.
async fn structure_found(
    source: &Source<'_>,
    record: &LogRecord,
    effect: &RecordedEffect,
    schema: &mut Option<Schema>,
) -> Result<Found, ReadError> {
    let (RecordedEffect::PutKeyedNode {
        item_id, version, ..
    }
    | RecordedEffect::PutEdge {
        item_id, version, ..
    }
    | RecordedEffect::DeleteStructure { item_id, version }) = effect
    else {
        unreachable!("only a structure effect is read here");
    };
    let entry = match structure::entry_of(effect, &record.domain) {
        Some((_, entry)) => entry,
        None => structure::entry(source.view, item_id)
            .await?
            .ok_or_else(|| kept_wrong("no entry for a deleted node or edge, which"))?,
    };
    let key = entry.key.map(NodeKey::try_from).transpose();
    Ok(Found {
        kind: match entry.kind {
            StructKind::Node => ChangedKind::Node,
            StructKind::Edge => ChangedKind::Edge,
        },
        about: About {
            type_: Some(named(source, schema, entry.type_number).await?),
            key: key.map_err(|_| kept_wrong("a key"))?,
            from: entry.from,
            to: entry.to,
            ..About::item(item_id, version)
        },
        envelope: asked_by(record, item_id, version),
        deleted: matches!(effect, RecordedEffect::DeleteStructure { .. }),
        ranges: (Vec::new(), 0),
        erased: false,
        verb: None,
    })
}

/// A declaration, and the envelope that declared it when a batch declares
/// several.
fn type_found(record: &LogRecord, type_: &RecordedType) -> Result<Found, ReadError> {
    let name = TypeName::try_from(type_.name.as_str());
    Ok(Found {
        kind: ChangedKind::Type,
        about: About {
            type_: Some(name.map_err(|_| kept_wrong("a name"))?),
            ..About::default()
        },
        envelope: record
            .batch
            .iter()
            .position(|asked| {
                matches!(&asked.target, RecordedTarget::Type { name } if *name == type_.name)
            })
            .unwrap_or(0),
        deleted: false,
        ranges: (Vec::new(), 0),
        erased: false,
        verb: None,
    })
}

/// An erasure: no path and no content, and the verb says what it was.
fn erase_found(
    record: &LogRecord,
    item_id: &ItemId,
    version: &Version,
    kind: RecordedEffectKind,
) -> Found {
    Found {
        kind: match kind {
            RecordedEffectKind::Text => ChangedKind::Text,
            RecordedEffectKind::Media => ChangedKind::Media,
            RecordedEffectKind::Node => ChangedKind::Node,
            RecordedEffectKind::Edge => ChangedKind::Edge,
        },
        about: About::item(item_id, version),
        envelope: asked_by(record, item_id, version),
        deleted: false,
        ranges: (Vec::new(), 0),
        erased: false,
        verb: Some(ChangeVerb::Erased),
    }
}

/// The changes one record made, in the order of its effects, less those a
/// prefix leaves out: a prefix keeps text and media items under it.
async fn changes_of(
    source: &Source<'_>,
    opened: &OpenedRecord,
    prefix: Option<&str>,
    schema: &mut Option<Schema>,
) -> Result<Vec<Change>, ReadError> {
    let record = &opened.record;
    let mut all = Vec::new();
    let mut kept = opened
        .effect_indices
        .iter()
        .copied()
        .zip(record.effects.iter())
        .peekable();
    let mut dropped = opened.erased.iter().peekable();
    while let Some(next) = next_effect(&mut kept, &mut dropped) {
        let Some(found) = found_of(source, record, next, schema).await? else {
            continue;
        };
        if let Some(change) = change_of(record, found, prefix) {
            all.push(change);
        }
    }
    Ok(all)
}

/// The next effect of a record in the order it was written: one the record
/// keeps, or one left out because the key of its item was destroyed.
enum EffectAt<'a> {
    Kept(&'a RecordedEffect),
    Dropped(&'a ErasedEffect),
}

fn next_effect<'a, K, D>(
    kept: &mut std::iter::Peekable<K>,
    dropped: &mut std::iter::Peekable<D>,
) -> Option<EffectAt<'a>>
where
    K: Iterator<Item = (usize, &'a RecordedEffect)>,
    D: Iterator<Item = &'a ErasedEffect>,
{
    match (kept.peek(), dropped.peek()) {
        (Some((index, _)), Some(erased)) => {
            if *index < erased.index {
                kept.next().map(|(_, effect)| EffectAt::Kept(effect))
            } else {
                dropped.next().map(EffectAt::Dropped)
            }
        }
        (Some(_), None) => kept.next().map(|(_, effect)| EffectAt::Kept(effect)),
        (None, Some(_)) => dropped.next().map(EffectAt::Dropped),
        (None, None) => None,
    }
}

/// What one effect changed, when the caller sees it at all.
async fn found_of(
    source: &Source<'_>,
    record: &LogRecord,
    at: EffectAt<'_>,
    schema: &mut Option<Schema>,
) -> Result<Option<Found>, ReadError> {
    Ok(match at {
        EffectAt::Kept(effect) => {
            if !seen(source, effect).await? {
                return Ok(None);
            }
            Some(found_in(source, record, effect, schema).await?)
        }
        EffectAt::Dropped(erased) => dropped_found(source, record, erased).await?,
    })
}

/// The change of an effect whose item was erased since: no path and no
/// content, so an earlier entry of the item says only that it is gone.
async fn dropped_found(
    source: &Source<'_>,
    record: &LogRecord,
    erased: &ErasedEffect,
) -> Result<Option<Found>, ReadError> {
    if !source.scope.sees(source.view, &erased.item_id).await? {
        return Ok(None);
    }
    let mark = state::erased(source.view, &erased.item_id).await?;
    let kind = match mark.as_ref().map(|mark| mark.kind) {
        Some(state::ErasedKind::Text) => ChangedKind::Text,
        Some(state::ErasedKind::Media) => ChangedKind::Media,
        Some(state::ErasedKind::Node) => ChangedKind::Node,
        Some(state::ErasedKind::Edge) => ChangedKind::Edge,
        None => match erased.op.as_str() {
            "put_node" | "delete_node" => ChangedKind::Text,
            _ => ChangedKind::Node,
        },
    };
    let envelope = erased
        .version
        .as_ref()
        .map_or(0, |version| asked_by(record, &erased.item_id, version));
    Ok(Some(Found {
        kind,
        about: About {
            item_id: Some(erased.item_id.clone()),
            version: erased.version.clone(),
            ..About::default()
        },
        envelope,
        deleted: matches!(erased.op.as_str(), "delete_node" | "delete_structure"),
        ranges: (Vec::new(), 0),
        erased: true,
        verb: None,
    }))
}

/// One effect's change as the feed shows it, or nothing when a prefix
/// leaves it out.
fn change_of(record: &LogRecord, found: Found, prefix: Option<&str>) -> Option<Change> {
    let about = found.about;
    if let Some(prefix) = prefix {
        let of_items = matches!(found.kind, ChangedKind::Text | ChangedKind::Media);
        let under = about
            .path
            .as_ref()
            .is_some_and(|path| path.as_str().starts_with(prefix));
        if !(of_items && under) {
            return None;
        }
    }
    let asked = record.batch.get(found.envelope);
    let by = record
        .attribution
        .get(found.envelope)
        .or_else(|| record.attribution.last());
    let change = match &about.version {
        _ if found.kind == ChangedKind::Type => ChangeVerb::Declared,
        _ if found.verb.is_some() => found.verb?,
        _ if found.deleted => ChangeVerb::Deleted,
        Some(version) => verb(asked.map_or("", |asked| asked.kind.as_str()), version),
        None => ChangeVerb::Written,
    };
    let path = if found.erased { None } else { about.path };
    let (ranges, ranges_total) = if found.erased {
        (Vec::new(), 0)
    } else {
        found.ranges
    };
    let intent = if found.erased {
        String::new()
    } else {
        by.map_or_else(String::new, |by| by.intent.clone())
    };
    Some(Change {
        position: Position::from(record.position),
        domain: record.domain.clone(),
        kind: found.kind,
        change,
        item_id: about.item_id,
        version: about.version,
        path,
        type_: if found.erased { None } else { about.type_ },
        key: if found.erased { None } else { about.key },
        from: if found.erased { None } else { about.from },
        to: if found.erased { None } else { about.to },
        by: changed_by(by),
        intent,
        occurred_at: by.map_or_else(String::new, |by| by.occurred_at.clone()),
        ranges,
        ranges_total,
        erased: found.erased.then_some(true),
    })
}

/// Whether the caller sees what an effect changed: an item where it is now,
/// a type by its name.
async fn seen(source: &Source<'_>, effect: &RecordedEffect) -> Result<bool, ReadError> {
    let item_id = match effect {
        RecordedEffect::PutType { type_, .. } => return Ok(source.scope.sees_type(&type_.name)),
        RecordedEffect::PutNode { item_id, .. }
        | RecordedEffect::DeleteNode { item_id, .. }
        | RecordedEffect::PutKeyedNode { item_id, .. }
        | RecordedEffect::PutEdge { item_id, .. }
        | RecordedEffect::DeleteStructure { item_id, .. }
        | RecordedEffect::Erase { item_id, .. } => item_id,
    };
    Ok(source.scope.sees(source.view, item_id).await?)
}

/// Who made a change, as its record says.
fn changed_by(by: Option<&AttributionRecord>) -> ChangedBy {
    ChangedBy {
        subject: by.map_or_else(String::new, |by| by.initiated_by.clone()),
        // A change recorded before kinds were kept answers as it did.
        kind: by.and_then(|by| by.actor_kind).map(|kind| match kind {
            AttributionRecordActorKind::Human => ChangedByKind::Human,
            AttributionRecordActorKind::Agent => ChangedByKind::Agent,
            AttributionRecordActorKind::Service => ChangedByKind::Service,
            AttributionRecordActorKind::Operator => ChangedByKind::Operator,
        }),
        on_behalf_of: by.and_then(|by| by.on_behalf_of.clone()),
    }
}

/// The grants given and taken back, and the boundaries set and removed, by
/// one record of the system domain that the caller may share where they
/// reach. A prefix keeps text and media items only, so it keeps none.
async fn governance_changes(
    source: &Source<'_>,
    record: &LogRecord,
    prefix: Option<&str>,
) -> Result<Vec<Change>, ReadError> {
    if prefix.is_some() {
        return Ok(Vec::new());
    }
    let mut all = Vec::new();
    for (index, effect) in record.effects.iter().enumerate() {
        let (item_id, version, fields, deleted) = match effect {
            // A created domain is not a change any feed tells.
            RecordedEffect::PutKeyedNode { type_, .. } if *type_ == domain::domain_type() => {
                continue;
            }
            RecordedEffect::PutKeyedNode {
                item_id,
                version,
                fields,
                ..
            } => (item_id, version, fields.clone(), false),
            RecordedEffect::DeleteStructure { item_id, version } => {
                // A tombstone keeps no fields: the grant is the one the
                // version before it held.
                let before = std::num::NonZeroU64::new(version.get().saturating_sub(1))
                    .map(Version::from)
                    .ok_or_else(|| kept_wrong("a system node deleted at its first version"))?;
                let row = structure::row(source.view, item_id, &before)
                    .await?
                    .ok_or_else(|| kept_wrong("a system node without its version before"))?;
                let kept = past_structure(source.log, source.keyring, source.tenant, item_id, &row)
                    .await?;
                (item_id, version, kept.fields, true)
            }
            _ => continue,
        };
        let (kind, reaches) = if let Some(grant) = grant_kept(&fields) {
            (ChangedKind::Grant, grant.scope)
        } else if let Some(boundary) = boundary_kept(&fields) {
            let at = AccessScope::Prefix {
                domain: boundary.domain,
                prefix: boundary.prefix,
            };
            (ChangedKind::Boundary, at)
        } else {
            return Err(kept_wrong(
                "a system node that keeps no grant and no boundary",
            ));
        };
        let shown = match kind {
            ChangedKind::Boundary => source.scope.bounds(reaches),
            _ => source.scope.shares(reaches),
        };
        if !shown {
            continue;
        }
        let by = record
            .attribution
            .get(index)
            .or_else(|| record.attribution.last());
        all.push(Change {
            position: Position::from(record.position),
            domain: record.domain.clone(),
            kind,
            change: if deleted {
                ChangeVerb::Deleted
            } else {
                ChangeVerb::Created
            },
            item_id: Some(item_id.clone()),
            version: Some(version.clone()),
            path: None,
            type_: None,
            key: None,
            from: None,
            to: None,
            by: changed_by(by),
            intent: by.map_or_else(String::new, |by| by.intent.clone()),
            occurred_at: by.map_or_else(String::new, |by| by.occurred_at.clone()),
            ranges: Vec::new(),
            ranges_total: 0,
            erased: None,
        });
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::{EffectAt, next_effect};
    use crate::record::RecordedEffect;
    use crate::seal::ErasedEffect;
    use engram_contract::{ItemId, Version};
    use std::num::NonZeroU64;

    #[test]
    fn kept_and_dropped_effects_follow_the_order_they_were_written_in() {
        let id = ItemId::try_from("0190aaaa-item").expect("an item id");
        let version = || Version::from(NonZeroU64::new(1).expect("a version"));
        let order = |kept_ids: &[usize], dropped_indices: &[usize]| -> Vec<&'static str> {
            let kept_effects: Vec<RecordedEffect> = kept_ids
                .iter()
                .map(|_| RecordedEffect::DeleteStructure {
                    item_id: id.clone(),
                    version: version(),
                })
                .collect();
            let dropped_effects: Vec<ErasedEffect> = dropped_indices
                .iter()
                .map(|at| ErasedEffect {
                    index: *at,
                    item_id: id.clone(),
                    op: "delete_structure".to_owned(),
                    version: Some(version()),
                    at: engram_contract::Position::from(9),
                })
                .collect();
            let mut kept = kept_ids.iter().copied().zip(kept_effects.iter()).peekable();
            let mut dropped = dropped_effects.iter().peekable();
            let mut out = Vec::new();
            while let Some(next) = next_effect(&mut kept, &mut dropped) {
                out.push(match next {
                    EffectAt::Kept(_) => "kept",
                    EffectAt::Dropped(_) => "dropped",
                });
            }
            out
        };
        assert_eq!(
            order(&[0, 2], &[1]),
            vec!["kept", "dropped", "kept"],
            "a kept effect before a dropped one comes first"
        );
        assert_eq!(
            order(&[2], &[1]),
            vec!["dropped", "kept"],
            "a dropped effect before a kept one comes first"
        );
        assert_eq!(order(&[], &[0, 1]), vec!["dropped", "dropped"]);
        assert_eq!(order(&[0, 1], &[]), vec!["kept", "kept"]);
    }
}
