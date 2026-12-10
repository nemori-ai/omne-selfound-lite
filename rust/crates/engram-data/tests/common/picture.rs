//! Current state read back whole, for tests that look at what the fold left.
//!
//! Built from one view through the data plane's public key ranges and
//! decoders only, so it shows what any reader would see. `raw` is every key
//! and value in key order: two states are the same state exactly when their
//! `raw` are equal.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of this shared module, so an expectation would fail in some"
)]

use std::collections::{BTreeMap, BTreeSet};

use engram_contract::{ItemId, Path};
use engram_data::keys::{self, DEFAULT_DOMAIN};
use engram_data::ports::{KeyRange, StateView};
use engram_data::state::{self, ItemEntry, ItemKind, PathEntry, VersionRow};

/// Every version an item ever had, version 1 first.
pub(crate) struct History {
    pub kind: ItemKind,
    pub rows: Vec<VersionRow>,
}

/// A current item: its entry, and its body when it is a text.
pub(crate) struct Current {
    pub entry: ItemEntry,
    pub body: Option<String>,
}

impl std::ops::Deref for Current {
    type Target = ItemEntry;
    fn deref(&self) -> &ItemEntry {
        &self.entry
    }
}

pub(crate) struct Picture {
    pub watermark: u64,
    /// The items that are current. A deleted item is not among them.
    pub items: BTreeMap<ItemId, Current>,
    pub items_by_path: BTreeMap<Path, PathEntry>,
    /// The version list of every item that ever existed.
    pub history: BTreeMap<ItemId, History>,
    /// Source item to the current items whose provenance cites it.
    pub derived_by: BTreeMap<ItemId, BTreeSet<ItemId>>,
    pub raw: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Picture {
    pub(crate) fn item_at(&self, path: &Path) -> Option<(&PathEntry, &Current)> {
        let reference = self.items_by_path.get(path)?;
        Some((reference, self.items.get(&reference.item_id)?))
    }
}

/// Every key there is, whatever its family.
fn everything() -> KeyRange {
    KeyRange {
        start: Vec::new(),
        end: vec![u8::MAX],
    }
}

pub(crate) async fn picture(view: &dyn StateView) -> Picture {
    let mut items = BTreeMap::new();
    let mut kinds = BTreeMap::new();
    for (key, value) in state::scan_all(view, keys::items()).await.unwrap() {
        let item_id = keys::item_of(&key).unwrap();
        let entry = state::item_entry(&value).unwrap();
        kinds.insert(item_id.clone(), entry.kind);
        if !entry.deleted {
            let body = state::body(view, &item_id).await.unwrap();
            items.insert(item_id, Current { entry, body });
        }
    }
    let mut history: BTreeMap<ItemId, History> = BTreeMap::new();
    for (key, value) in state::scan_all(view, keys::all_versions()).await.unwrap() {
        let (item_id, _) = keys::version_of(&key).unwrap();
        // The version rows of nodes and edges have their own shape; a test
        // that cares about them reads them from `raw`.
        let Some(kind) = kinds.get(&item_id).copied() else {
            continue;
        };
        history
            .entry(item_id)
            .or_insert_with(|| History {
                kind,
                rows: Vec::new(),
            })
            .rows
            .push(state::version_entry(&value).unwrap());
    }
    let mut items_by_path = BTreeMap::new();
    for (key, value) in state::scan_all(view, keys::all_paths(DEFAULT_DOMAIN))
        .await
        .unwrap()
    {
        items_by_path.insert(
            keys::path_of(DEFAULT_DOMAIN, &key).unwrap(),
            state::path_entry(&value).unwrap(),
        );
    }
    let mut derived_by: BTreeMap<ItemId, BTreeSet<ItemId>> = BTreeMap::new();
    for (key, _) in state::scan_all(view, keys::all_cited()).await.unwrap() {
        let (source, citer) = keys::cited_of(&key).unwrap();
        derived_by.entry(source).or_default().insert(citer);
    }
    Picture {
        watermark: view.watermark().0,
        items,
        items_by_path,
        history,
        derived_by,
        raw: state::scan_all(view, everything()).await.unwrap(),
    }
}
