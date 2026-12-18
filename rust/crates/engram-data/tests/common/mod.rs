//! A seeded operation-sequence generator and the reference model the fold
//! and the read face are judged against.
//!
//! The model is two tables: item to the list of its versions, and path to
//! the item currently there. A text version carries the provenance records
//! it was written with; who cites whom and what state a citation is in are
//! computed from those two tables on demand (see [`lineage`]). The model
//! knows nothing about logs, keys or locks, so agreeing with it step by
//! step is evidence about the implementation and not about a shared mistake.
//!
//! No randomness crate is involved: a fixed linear congruential generator
//! makes every failure reproducible from its seed.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of this shared module, so an expectation would fail in some"
)]

pub(crate) mod compositions;
pub(crate) mod graph;
pub(crate) mod keys;
pub(crate) mod lineage;
pub(crate) mod mem;
pub(crate) mod picture;

use std::collections::BTreeMap;

use lineage::{Claim, Provenance};

/// The paths a sequence plays on. Four is enough for every collision the
/// rules name: a move onto an occupied path, onto itself, and a rewrite of a
/// path that was deleted or moved away from.
pub(crate) const PATHS: [&str; 4] = ["a.md", "b.md", "dir/c.md", "dir/d.md"];

/// The media a sequence registers, as an index into the driver's fixtures.
pub(crate) const MEDIA_COUNT: usize = 3;

pub(crate) const STEPS: usize = 60;
pub(crate) const SEEDS: u64 = 64;

/// A count as the `u64` that versions, positions and sizes are measured in.
pub(crate) fn wire(count: usize) -> u64 {
    u64::try_from(count).expect("usize is at most 64 bits wide on every supported target")
}

pub(crate) struct Lcg(u64);

impl Lcg {
    pub(crate) fn new(seed: u64) -> Self {
        // Mix the seed so that neighbouring seeds do not start alike.
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    pub(crate) fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    /// An index into a collection of `count` elements.
    pub(crate) fn index(&mut self, count: usize) -> usize {
        usize::try_from(self.below(wire(count))).expect("a value below a usize fits in a usize")
    }
}

/// How a request names the version it is based on. The generator does not
/// know the state, so it says which kind of base to send and the driver
/// resolves it against the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Base {
    None,
    Current,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Write {
        path: usize,
        body: String,
        base: Base,
        derived_from: Option<Claim>,
    },
    Append {
        path: usize,
        addition: String,
        derived_from: Option<Claim>,
    },
    MediaWrite {
        path: usize,
        media: usize,
        base: Base,
    },
    Move {
        from: usize,
        to: usize,
        base: Base,
    },
    Delete {
        path: usize,
        base: Base,
    },
}

/// Which operations a sequence may contain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Vocabulary {
    /// Writes, appends and media writes only.
    Writes,
    /// Everything, including move and delete.
    Full,
    /// Everything, with provenance on some writes and appends, bodies that
    /// hold a two-byte character and the occasional empty text.
    Lineage,
}

pub(crate) fn generate(seed: u64, steps: usize, vocabulary: Vocabulary) -> Vec<Op> {
    let mut rng = Lcg::new(seed);
    let mut ops = Vec::with_capacity(steps);
    for step in 0..steps {
        let path = rng.index(PATHS.len());
        let base = match rng.below(20) {
            0..=11 => Base::None,
            12..=16 => Base::Current,
            _ => Base::Stale,
        };
        let roll = match vocabulary {
            Vocabulary::Writes => rng.below(60),
            Vocabulary::Full => rng.below(100),
            Vocabulary::Lineage => {
                ops.push(lineage::op(&mut rng, seed, step, path, base));
                continue;
            }
        };
        let op = match roll {
            0..=29 => Op::Write {
                path,
                body: format!("body {seed}/{step}"),
                base,
                derived_from: None,
            },
            30..=44 => Op::Append {
                path,
                addition: format!(" +{step}"),
                derived_from: None,
            },
            45..=59 => Op::MediaWrite {
                path,
                media: rng.index(MEDIA_COUNT),
                base,
            },
            60..=79 => Op::Move {
                from: path,
                to: rng.index(PATHS.len()),
                base,
            },
            _ => Op::Delete { path, base },
        };
        ops.push(op);
    }
    ops
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Value {
    Text(String),
    Media(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    Created,
    Written,
    Moved,
    Deleted,
}

/// One version of a model item. A tombstone has no value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ModelVersion {
    pub change: Change,
    pub path: &'static str,
    pub value: Option<Value>,
    /// The provenance records of a text value, oldest first; empty for
    /// original text, for media and for a tombstone.
    pub provenance: Vec<Provenance>,
    /// How many versions had been committed when this one was, itself
    /// included: its place in the one order every version shares.
    pub position: u64,
}

/// What a write answers, in the vocabulary of the six outcomes. `item` is
/// the model's own item number; the driver maps it to the minted item id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Applied { item: usize, version: u64 },
    Unchanged { item: usize, version: u64 },
    Rejected(&'static str),
}

/// A deliberate defect, used to show the comparison notices one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    None,
    /// A move leaves the item reachable at its old path too.
    MoveKeepsOldPath,
    /// A delete frees the path without recording a tombstone version.
    DeleteLeavesNoTombstone,
    /// A move does not increment the version.
    MoveKeepsVersion,
    /// A citation of a version the source does not have yet is accepted.
    CitesFutureVersion,
    /// A deleted item still counts as citing its sources.
    DeleteKeepsCiting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Model {
    /// Item number to its versions, version 1 first.
    pub items: Vec<Vec<ModelVersion>>,
    /// Path to the item currently there.
    pub paths: BTreeMap<&'static str, usize>,
    /// The most citations one item's provenance may hold.
    sources_per_item: usize,
    commits: u64,
    fault: Fault,
}

impl Default for Model {
    fn default() -> Self {
        Self::with_fault(Fault::None)
    }
}

impl Model {
    pub(crate) fn with_fault(fault: Fault) -> Self {
        Self::with_limit(lineage::DEFAULT_SOURCES_PER_ITEM, fault)
    }

    pub(crate) fn with_limit(sources_per_item: usize, fault: Fault) -> Self {
        Self {
            items: Vec::new(),
            paths: BTreeMap::new(),
            sources_per_item,
            commits: 0,
            fault,
        }
    }

    pub(crate) fn latest(&self, item: usize) -> u64 {
        wire(self.items[item].len())
    }

    pub(crate) fn is_deleted(&self, item: usize) -> bool {
        self.items[item]
            .last()
            .is_some_and(|version| version.change == Change::Deleted)
    }

    pub(crate) fn current_value(&self, path: &str) -> Option<(usize, u64, &Value)> {
        let item = *self.paths.get(path)?;
        let version = self.items[item].last()?;
        Some((item, self.latest(item), version.value.as_ref()?))
    }

    /// The version number a request should send for `base`, given what is
    /// at `path` now.
    pub(crate) fn resolve_base(&self, path: &str, base: Base) -> Option<u64> {
        let current = self.paths.get(path).map(|item| self.latest(*item));
        match (base, current) {
            (Base::None, _) => None,
            (Base::Current, Some(version)) => Some(version),
            (Base::Stale, Some(version)) => Some(version + 1),
            (_, None) => Some(1),
        }
    }

    fn base_holds(&self, path: &str, base: Base) -> bool {
        // By construction a stale base never equals the current version.
        !(base == Base::Stale && self.paths.contains_key(path))
    }

    fn push(
        &mut self,
        item: usize,
        change: Change,
        path: &'static str,
        value: Option<(Value, Vec<Provenance>)>,
    ) -> Outcome {
        self.commits += 1;
        let (value, provenance) = match value {
            Some((value, provenance)) => (Some(value), provenance),
            None => (None, Vec::new()),
        };
        self.items[item].push(ModelVersion {
            change,
            path,
            value,
            provenance,
            position: self.commits,
        });
        Outcome::Applied {
            item,
            version: self.latest(item),
        }
    }

    fn create(&mut self, path: &'static str, value: Value, provenance: Vec<Provenance>) -> Outcome {
        let item = self.items.len();
        self.items.push(Vec::new());
        self.paths.insert(path, item);
        self.push(item, Change::Created, path, Some((value, provenance)))
    }

    /// The provenance of the item's newest version.
    fn provenance(&self, item: usize) -> &[Provenance] {
        self.items[item]
            .last()
            .map_or(&[], |version| version.provenance.as_slice())
    }

    pub(crate) fn apply(&mut self, op: &Op) -> Outcome {
        match op {
            Op::Write {
                path,
                body,
                base,
                derived_from,
            } => self.write(PATHS[*path], body, *base, derived_from.as_ref()),
            Op::Append {
                path,
                addition,
                derived_from,
            } => self.append(PATHS[*path], addition, derived_from.as_ref()),
            Op::MediaWrite { path, media, base } => self.media_write(PATHS[*path], *media, *base),
            Op::Move { from, to, base } => self.move_item(PATHS[*from], PATHS[*to], *base),
            Op::Delete { path, base } => self.delete(PATHS[*path], *base),
        }
    }

    /// A write replaces the provenance with the record it brings, or clears
    /// it when it brings none.
    fn write(
        &mut self,
        path: &'static str,
        body: &str,
        base: Base,
        derived_from: Option<&Claim>,
    ) -> Outcome {
        let target = match self.current_value(path) {
            None => None,
            Some((_, _, Value::Media(_))) => return Outcome::Rejected("path_occupied"),
            Some((item, _, Value::Text(_))) => {
                if !self.base_holds(path, base) {
                    return Outcome::Rejected("version_conflict");
                }
                Some(item)
            }
        };
        let provenance = match derived_from {
            None => Vec::new(),
            Some(claim) => match self.admit(claim, body, 0, 0) {
                Ok(record) => vec![record],
                Err(code) => return Outcome::Rejected(code),
            },
        };
        let value = Value::Text(body.to_owned());
        match target {
            None => self.create(path, value, provenance),
            Some(item) => self.push(item, Change::Written, path, Some((value, provenance))),
        }
    }

    /// An append keeps the records the item has and adds the one it brings,
    /// which covers the addition only.
    fn append(
        &mut self,
        path: &'static str,
        addition: &str,
        derived_from: Option<&Claim>,
    ) -> Outcome {
        let (item, body) = match self.current_value(path) {
            None => return Outcome::Rejected("not_found"),
            Some((_, _, Value::Media(_))) => return Outcome::Rejected("wrong_kind"),
            Some((item, _, Value::Text(body))) => (item, body.clone()),
        };
        let mut provenance = self.provenance(item).to_vec();
        if let Some(claim) = derived_from {
            let held = provenance.iter().map(|record| record.citations.len()).sum();
            match self.admit(claim, addition, wire(body.len()), held) {
                Ok(record) => provenance.push(record),
                Err(code) => return Outcome::Rejected(code),
            }
        }
        let value = Value::Text(format!("{body}{addition}"));
        self.push(item, Change::Written, path, Some((value, provenance)))
    }

    fn media_write(&mut self, path: &'static str, media: usize, base: Base) -> Outcome {
        match self.current_value(path) {
            None => self.create(path, Value::Media(media), Vec::new()),
            Some((_, _, Value::Text(_))) => Outcome::Rejected("path_occupied"),
            Some((item, _, Value::Media(_))) => {
                if !self.base_holds(path, base) {
                    return Outcome::Rejected("version_conflict");
                }
                let value = Value::Media(media);
                self.push(item, Change::Written, path, Some((value, Vec::new())))
            }
        }
    }

    /// A move carries the value and its provenance to the new path.
    fn move_item(&mut self, from: &'static str, to: &'static str, base: Base) -> Outcome {
        // The order of refusals is fixed: source, base, target.
        let Some((item, version, value)) = self.current_value(from) else {
            return Outcome::Rejected("not_found");
        };
        let value = value.clone();
        if !self.base_holds(from, base) {
            return Outcome::Rejected("version_conflict");
        }
        if from == to {
            return Outcome::Unchanged { item, version };
        }
        if self.paths.contains_key(to) {
            return Outcome::Rejected("path_occupied");
        }
        if self.fault != Fault::MoveKeepsOldPath {
            self.paths.remove(from);
        }
        self.paths.insert(to, item);
        if self.fault == Fault::MoveKeepsVersion {
            let last = self.items[item]
                .last_mut()
                .expect("a current item has a version");
            last.path = to;
            return Outcome::Applied { item, version };
        }
        let provenance = self.provenance(item).to_vec();
        self.push(item, Change::Moved, to, Some((value, provenance)))
    }

    fn delete(&mut self, path: &'static str, base: Base) -> Outcome {
        let Some((item, version, _)) = self.current_value(path) else {
            return Outcome::Rejected("not_found");
        };
        if !self.base_holds(path, base) {
            return Outcome::Rejected("version_conflict");
        }
        self.paths.remove(path);
        if self.fault == Fault::DeleteLeavesNoTombstone {
            return Outcome::Applied {
                item,
                version: version + 1,
            };
        }
        self.push(item, Change::Deleted, path, None)
    }
}
