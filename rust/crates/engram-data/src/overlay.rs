//! A view with writes laid over it that have not been applied yet.
//!
//! A record's later effects, and a group's later batches, must be decided
//! against what the earlier ones did. The overlay answers every read from
//! the staged writes first and from the view under them second, for point
//! reads and for scans alike, so a reader cannot tell whether it reads an
//! overlay.

use std::collections::BTreeMap;
use std::ops::Bound;

use async_trait::async_trait;
use engram_contract::Position;

use crate::ports::{Direction, KeyRange, StateError, StateView, Write};

pub struct Overlay<'a> {
    base: &'a dyn StateView,
    /// Staged writes by key: a value, or `None` for a staged deletion.
    staged: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

// The view under the overlay is a trait object with no Debug of its own.
impl std::fmt::Debug for Overlay<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Overlay")
            .field("staged", &self.staged.len())
            .finish_non_exhaustive()
    }
}

impl<'a> Overlay<'a> {
    pub fn new(base: &'a dyn StateView) -> Self {
        Self {
            base,
            staged: BTreeMap::new(),
        }
    }

    /// Lay writes over the view, in order: a later write to a key replaces
    /// an earlier one.
    pub fn stage(&mut self, writes: &[Write]) {
        for write in writes {
            match write {
                Write::Put(key, value) => self.staged.insert(key.clone(), Some(value.clone())),
                Write::Delete(key) => self.staged.insert(key.clone(), None),
            };
        }
    }
}

#[async_trait]
impl StateView for Overlay<'_> {
    /// The watermark of the view underneath: staged writes are not applied.
    fn watermark(&self) -> Position {
        self.base.watermark()
    }

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StateError> {
        match self.staged.get(key) {
            Some(staged) => Ok(staged.clone()),
            None => self.base.get(key).await,
        }
    }

    async fn scan(
        &self,
        range: &KeyRange,
        direction: Direction,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StateError> {
        if range.start >= range.end {
            return Ok(Vec::new());
        }
        let staged: Vec<(&Vec<u8>, &Option<Vec<u8>>)> = self
            .staged
            .range::<[u8], _>((
                Bound::Included(range.start.as_slice()),
                Bound::Excluded(range.end.as_slice()),
            ))
            .collect();
        // Each staged key hides or replaces at most one entry of the view, so
        // with this many of the view's entries the first `limit` of the
        // merge are settled: at least `limit` of them survive the staged
        // deletions, and whatever the view holds further on sorts after them.
        let wanted = limit.saturating_add(staged.len());
        let mut merged: BTreeMap<Vec<u8>, Vec<u8>> = self
            .base
            .scan(range, direction, wanted)
            .await?
            .into_iter()
            .collect();
        for (key, value) in staged {
            match value {
                Some(value) => {
                    merged.insert(key.clone(), value.clone());
                }
                None => {
                    merged.remove(key);
                }
            }
        }
        let entries: Vec<(Vec<u8>, Vec<u8>)> = match direction {
            Direction::Ascending => merged.into_iter().take(limit).collect(),
            Direction::Descending => merged.into_iter().rev().take(limit).collect(),
        };
        Ok(entries)
    }
}
