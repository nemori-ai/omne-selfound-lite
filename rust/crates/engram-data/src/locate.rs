//! From an address to an item: the one entry every read goes through.
//!
//! An address is a path, or an item id with an optional version. A path
//! names whatever item is there now; an item id names the same item for
//! good, so a past version is addressed by (item id, version) and never by
//! (path, version): a path can be freed and taken by another item.
//!
//! Locating only says what the address points at. It does not read the log;
//! fetching the value of a past version is the read face's business.

use engram_contract::{ItemId, Path, Version};

use crate::current::{Change, CurrentState, ItemKind, StoredItem, VersionRow};
use crate::offset;

#[derive(Clone, Debug)]
pub enum Address {
    Path(Path),
    Item {
        item_id: ItemId,
        version: Option<Version>,
    },
}

#[derive(Debug)]
pub enum Located<'a> {
    /// The item's current version; its value is in the current state.
    Live(&'a StoredItem),
    /// An earlier version; its value is in the log at the row's position.
    Past {
        item_id: &'a ItemId,
        row: &'a VersionRow,
        kind: ItemKind,
        latest: Version,
        /// Whether the latest version is a tombstone.
        deleted: bool,
    },
    /// The version a deletion left. It has no value.
    Tombstone {
        item_id: &'a ItemId,
        row: &'a VersionRow,
        kind: ItemKind,
    },
    /// Nothing in this tenant answers to the address.
    Absent,
}

pub fn locate<'a>(state: &'a CurrentState, address: &Address) -> Located<'a> {
    match address {
        Address::Path(path) => match state.item_at(path) {
            Some((_, item)) => Located::Live(item),
            None => Located::Absent,
        },
        Address::Item { item_id, version } => {
            let Some((item_id, history)) = state.history.get_key_value(item_id) else {
                return Located::Absent;
            };
            let Some(last) = history.rows.last() else {
                return Located::Absent;
            };
            let deleted = last.change == Change::Deleted;
            let wanted = version.as_ref().unwrap_or(&last.version).get();
            if wanted == last.version.get() {
                if deleted {
                    return Located::Tombstone {
                        item_id,
                        row: last,
                        kind: history.kind,
                    };
                }
                return match state.items.get(item_id) {
                    Some(item) => Located::Live(item),
                    None => Located::Absent,
                };
            }
            // Rows are numbered 1 to n, so a version past the last one has no
            // row and is absent.
            match offset::index(wanted - 1).and_then(|row| history.rows.get(row)) {
                Some(row) => Located::Past {
                    item_id,
                    row,
                    kind: history.kind,
                    latest: last.version.clone(),
                    deleted,
                },
                None => Located::Absent,
            }
        }
    }
}
