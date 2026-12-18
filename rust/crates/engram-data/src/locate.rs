//! From an address to an item: the one entry every read goes through.
//!
//! An address is a path, or an item id with an optional version. A path
//! names whatever item is there now; an item id names the same item for
//! good, so a past version is addressed by (item id, version) and never by
//! (path, version): a path can be freed and taken by another item.
//!
//! Locating only says what the address points at. It does not read the log;
//! fetching the value of a past version is the read face's business.

use engram_contract::{ItemId, Path, Position, Version};

use crate::ports::{StateError, StateView};
use crate::state::{self, ErasedMark, ItemEntry, ItemKind, VersionRow};

#[derive(Clone, Debug)]
pub enum Address {
    Path(Path),
    Item {
        item_id: ItemId,
        version: Option<Version>,
    },
}

#[derive(Debug)]
pub enum Located {
    /// The item's current version; its value is in the current state.
    Live { item_id: ItemId, entry: ItemEntry },
    /// An earlier version; its value is in the log at the row's position.
    Past {
        item_id: ItemId,
        row: VersionRow,
        kind: ItemKind,
        latest: Version,
        /// Whether the latest version is a tombstone.
        deleted: bool,
    },
    /// The version a deletion left. It has no value.
    Tombstone {
        item_id: ItemId,
        row: VersionRow,
        kind: ItemKind,
    },
    /// The item was erased; its mark says where and what it was.
    Erased { item_id: ItemId, mark: ErasedMark },
    /// An earlier version a reclaim removed: history through `through` is
    /// no longer kept.
    Reclaimed {
        item_id: ItemId,
        version: Version,
        through: Position,
    },
    /// Nothing in this tenant answers to the address.
    Absent,
}

/// A version below `latest` that has no row: one a reclaim removed, or
/// nothing when no reclaim ever ran.
pub(crate) async fn reclaimed(
    view: &dyn StateView,
    item_id: &ItemId,
    wanted: &Version,
    latest: &Version,
) -> Result<Located, StateError> {
    if wanted.get() >= latest.get() {
        return Ok(Located::Absent);
    }
    Ok(match state::earliest(view).await? {
        Some(through) => Located::Reclaimed {
            item_id: item_id.clone(),
            version: wanted.clone(),
            through,
        },
        None => Located::Absent,
    })
}

/// What `address` names in `domain` now. An item of another domain is
/// absent from this one.
pub async fn locate(
    view: &dyn StateView,
    domain: &str,
    address: &Address,
) -> Result<Located, StateError> {
    match address {
        Address::Path(path) => {
            let Some(reference) = state::at_path(view, domain, path).await? else {
                return Ok(Located::Absent);
            };
            Ok(match state::item(view, &reference.item_id).await? {
                Some(entry) if !entry.deleted => Located::Live {
                    item_id: reference.item_id,
                    entry,
                },
                _ => Located::Absent,
            })
        }
        Address::Item { item_id, version } => {
            let Some(entry) = state::item(view, item_id).await? else {
                return Ok(match state::erased(view, item_id).await? {
                    Some(mark) if mark.domain == domain => Located::Erased {
                        item_id: item_id.clone(),
                        mark,
                    },
                    Some(_) | None => Located::Absent,
                });
            };
            if entry.domain != domain {
                return Ok(Located::Absent);
            }
            let wanted = version.as_ref().unwrap_or(&entry.version);
            if wanted.get() == entry.version.get() && !entry.deleted {
                return Ok(Located::Live {
                    item_id: item_id.clone(),
                    entry,
                });
            }
            // Versions run from 1 to the latest: a version past the latest
            // has no row and is absent; one before it has none only when a
            // reclaim removed it.
            let Some(row) = state::version_row(view, item_id, wanted).await? else {
                return reclaimed(view, item_id, wanted, &entry.version).await;
            };
            Ok(if wanted.get() == entry.version.get() {
                Located::Tombstone {
                    item_id: item_id.clone(),
                    row,
                    kind: entry.kind,
                }
            } else {
                Located::Past {
                    item_id: item_id.clone(),
                    row,
                    kind: entry.kind,
                    latest: entry.version,
                    deleted: entry.deleted,
                }
            })
        }
    }
}
