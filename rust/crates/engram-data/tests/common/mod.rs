//! A seeded operation-sequence generator and the reference model the fold
//! and the read face are judged against.
//!
//! The model is two tables: item to the list of its versions, and path to
//! the item currently there. It knows nothing about logs, snapshots or
//! locks, so agreeing with it step by step is evidence about the
//! implementation and not about a shared mistake.
//!
//! No randomness crate is involved: a fixed linear congruential generator
//! makes every failure reproducible from its seed.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of this shared module, so an expectation would fail in some"
)]

pub(crate) mod mem;

use std::collections::BTreeMap;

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

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    /// An index into a collection of `count` elements.
    fn index(&mut self, count: usize) -> usize {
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
    },
    Append {
        path: usize,
        addition: String,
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
        };
        let op = match roll {
            0..=29 => Op::Write {
                path,
                body: format!("body {seed}/{step}"),
                base,
            },
            30..=44 => Op::Append {
                path,
                addition: format!(" +{step}"),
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Model {
    /// Item number to its versions, version 1 first.
    pub items: Vec<Vec<ModelVersion>>,
    /// Path to the item currently there.
    pub paths: BTreeMap<&'static str, usize>,
    fault: Fault,
}

impl Default for Model {
    fn default() -> Self {
        Self::with_fault(Fault::None)
    }
}

impl Model {
    pub(crate) fn with_fault(fault: Fault) -> Self {
        Self {
            items: Vec::new(),
            paths: BTreeMap::new(),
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

    fn push(&mut self, item: usize, change: Change, path: &'static str, value: Option<Value>) {
        self.items[item].push(ModelVersion {
            change,
            path,
            value,
        });
    }

    fn create(&mut self, path: &'static str, value: Value) -> Outcome {
        let item = self.items.len();
        self.items.push(Vec::new());
        self.push(item, Change::Created, path, Some(value));
        self.paths.insert(path, item);
        Outcome::Applied { item, version: 1 }
    }

    fn overwrite(&mut self, item: usize, path: &'static str, value: Value) -> Outcome {
        self.push(item, Change::Written, path, Some(value));
        Outcome::Applied {
            item,
            version: self.latest(item),
        }
    }

    pub(crate) fn apply(&mut self, op: &Op) -> Outcome {
        match op {
            Op::Write { path, body, base } => {
                let path = PATHS[*path];
                match self.current_value(path) {
                    None => self.create(path, Value::Text(body.clone())),
                    Some((_, _, Value::Media(_))) => Outcome::Rejected("path_occupied"),
                    Some((item, _, Value::Text(_))) => {
                        if !self.base_holds(path, *base) {
                            return Outcome::Rejected("version_conflict");
                        }
                        self.overwrite(item, path, Value::Text(body.clone()))
                    }
                }
            }
            Op::Append { path, addition } => {
                let path = PATHS[*path];
                match self.current_value(path) {
                    None => Outcome::Rejected("not_found"),
                    Some((_, _, Value::Media(_))) => Outcome::Rejected("wrong_kind"),
                    Some((item, _, Value::Text(body))) => {
                        let appended = format!("{body}{addition}");
                        self.overwrite(item, path, Value::Text(appended))
                    }
                }
            }
            Op::MediaWrite { path, media, base } => {
                let path = PATHS[*path];
                match self.current_value(path) {
                    None => self.create(path, Value::Media(*media)),
                    Some((_, _, Value::Text(_))) => Outcome::Rejected("path_occupied"),
                    Some((item, _, Value::Media(_))) => {
                        if !self.base_holds(path, *base) {
                            return Outcome::Rejected("version_conflict");
                        }
                        self.overwrite(item, path, Value::Media(*media))
                    }
                }
            }
            Op::Move { from, to, base } => {
                let (from, to) = (PATHS[*from], PATHS[*to]);
                // The order of refusals is fixed: source, base, target.
                let Some((item, version, value)) = self.current_value(from) else {
                    return Outcome::Rejected("not_found");
                };
                let value = value.clone();
                if !self.base_holds(from, *base) {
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
                self.push(item, Change::Moved, to, Some(value));
                Outcome::Applied {
                    item,
                    version: self.latest(item),
                }
            }
            Op::Delete { path, base } => {
                let path = PATHS[*path];
                let Some((item, version, _)) = self.current_value(path) else {
                    return Outcome::Rejected("not_found");
                };
                if !self.base_holds(path, *base) {
                    return Outcome::Rejected("version_conflict");
                }
                self.paths.remove(path);
                if self.fault == Fault::DeleteLeavesNoTombstone {
                    return Outcome::Applied {
                        item,
                        version: version + 1,
                    };
                }
                self.push(item, Change::Deleted, path, None);
                Outcome::Applied {
                    item,
                    version: self.latest(item),
                }
            }
        }
    }
}
