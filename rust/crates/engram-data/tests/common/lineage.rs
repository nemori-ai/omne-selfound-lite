//! Provenance in the reference model: what a generated write may claim, how
//! a claim is judged, and the two questions asked of the tables afterwards.
//!
//! The model stores provenance on each version and nothing else. Who cites
//! an item and what state a citation is in are recomputed from the version
//! lists every time they are asked, which is their definition; an
//! implementation that maintains them incrementally is judged against that.

#![allow(
    dead_code,
    reason = "each test binary uses a different part of this shared module, so an expectation would fail in some"
)]

use std::collections::BTreeSet;

use super::mem::media_size;
use super::{Base, Change, Fault, Lcg, MEDIA_COUNT, Model, Op, PATHS, Value, wire};

/// The limit a model has unless a test asks for a smaller one.
pub(crate) const DEFAULT_SOURCES_PER_ITEM: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Unit {
    Bytes,
    Ms,
    Pages,
}

/// A closed interval of a source, counted in a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Span {
    pub unit: Unit,
    pub start: u64,
    pub end: u64,
}

/// Which version a generated citation points at. The generator does not know
/// the state, so it names a kind of target and the model resolves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// One of the versions committed so far, tombstones included.
    Committed(u64),
    /// One past the newest version of some item.
    Future(u64),
    /// An item that does not exist.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pick {
    pub target: Target,
    pub range: Option<Span>,
    pub at: Option<(u64, u64)>,
}

/// What a generated write says about where its text came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Claim {
    pub kind: String,
    pub processor: String,
    pub sources: Vec<Pick>,
}

/// A citation whose target is a model item and a version. An item number the
/// model has not handed out stands for an item that does not exist.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Citation {
    pub item: usize,
    pub version: u64,
    pub range: Option<Span>,
    pub at: Option<(u64, u64)>,
}

/// A claim resolved against the model: what a driver sends. Each `at` is
/// relative to the text of the call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub kind: String,
    pub processor: String,
    pub sources: Vec<Citation>,
}

/// A stored record. `span` is the part of the body it covers, absent when
/// the call's text was empty; each `at` is relative to the whole body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Provenance {
    pub kind: String,
    pub processor: String,
    pub span: Option<(u64, u64)>,
    pub citations: Vec<Citation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CitationState {
    Current,
    Stale,
    SourceDeleted,
}

/// One step of a lineage sequence.
pub(super) fn op(rng: &mut Lcg, seed: u64, step: usize, path: usize, base: Base) -> Op {
    match rng.below(100) {
        0..=11 => Op::Write {
            path,
            body: text(rng, format!("né {seed}/{step}")),
            base,
            derived_from: None,
        },
        12..=36 => Op::Write {
            path,
            body: text(rng, format!("né {seed}/{step}")),
            base,
            derived_from: Some(claim(rng, seed)),
        },
        37..=44 => Op::Append {
            path,
            addition: text(rng, format!(" +é{step}")),
            derived_from: None,
        },
        45..=62 => Op::Append {
            path,
            addition: text(rng, format!(" +é{step}")),
            derived_from: Some(claim(rng, seed)),
        },
        63..=72 => Op::MediaWrite {
            path,
            media: rng.index(MEDIA_COUNT),
            base,
        },
        73..=88 => Op::Move {
            from: path,
            to: rng.index(PATHS.len()),
            base,
        },
        _ => Op::Delete { path, base },
    }
}

/// The given text, or now and then an empty one.
fn text(rng: &mut Lcg, usual: String) -> String {
    if rng.below(10) == 0 {
        String::new()
    } else {
        usual
    }
}

fn claim(rng: &mut Lcg, seed: u64) -> Claim {
    let count = match rng.below(20) {
        0..=9 => 1,
        10..=14 => 2,
        15..=17 => 3,
        _ => 5,
    };
    Claim {
        kind: format!("kind-{}", rng.below(3)),
        processor: format!("processor-{seed}"),
        sources: (0..count).map(|_| pick(rng)).collect(),
    }
}

fn pick(rng: &mut Lcg) -> Pick {
    let target = match rng.below(25) {
        0 => Target::Unknown,
        1 => Target::Future(rng.next()),
        _ => Target::Committed(rng.next()),
    };
    let range = match rng.below(10) {
        0..=4 => None,
        5..=7 => Some(Unit::Bytes),
        8 => Some(Unit::Ms),
        _ => Some(Unit::Pages),
    }
    .map(|unit| {
        let (start, end) = interval(rng);
        Span { unit, start, end }
    });
    let at = (rng.below(4) == 0).then(|| interval(rng));
    Pick { target, range, at }
}

/// A short closed interval near the start: often inside a body of a dozen
/// bytes, sometimes past its end or inside its two-byte character.
fn interval(rng: &mut Lcg) -> (u64, u64) {
    let start = rng.below(5);
    (start, start + rng.below(8))
}

fn nth(number: u64, count: usize) -> usize {
    usize::try_from(number % wire(count)).expect("a value below a usize fits in a usize")
}

/// Whether the byte-closed interval lies inside `text` on character
/// boundaries.
fn within(text: &str, (start, end): (u64, u64)) -> bool {
    let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end)) else {
        return false;
    };
    start <= end
        && end < text.len()
        && text.is_char_boundary(start)
        && text.is_char_boundary(end + 1)
}

impl Model {
    /// Every version committed so far, oldest first.
    fn committed(&self) -> Vec<(usize, u64)> {
        let mut all: Vec<(u64, usize, u64)> = self
            .items
            .iter()
            .enumerate()
            .flat_map(|(item, versions)| {
                versions
                    .iter()
                    .enumerate()
                    .map(move |(index, version)| (version.position, item, wire(index) + 1))
            })
            .collect();
        all.sort_unstable();
        all.into_iter()
            .map(|(_, item, version)| (item, version))
            .collect()
    }

    /// Turn the generator's kinds of target into items and versions.
    pub(crate) fn resolve(&self, claim: &Claim) -> Resolved {
        let committed = self.committed();
        let sources = claim
            .sources
            .iter()
            .map(|pick| {
                let (item, version) = match pick.target {
                    Target::Committed(number) if !committed.is_empty() => {
                        committed[nth(number, committed.len())]
                    }
                    Target::Future(number) if !self.items.is_empty() => {
                        let item = nth(number, self.items.len());
                        (item, self.latest(item) + 1)
                    }
                    _ => (self.items.len(), 1),
                };
                Citation {
                    item,
                    version,
                    range: pick.range,
                    at: pick.at,
                }
            })
            .collect();
        Resolved {
            kind: claim.kind.clone(),
            processor: claim.processor.clone(),
            sources,
        }
    }

    /// Judge a claim in the order the admission table fixes and return the
    /// record to store: the citation count, then every `at`, then each
    /// citation in turn. `text` is the text of the call, `offset` where it
    /// starts in the body, `held` the citations the item keeps.
    pub(super) fn admit(
        &self,
        claim: &Claim,
        text: &str,
        offset: u64,
        held: usize,
    ) -> Result<Provenance, &'static str> {
        let resolved = self.resolve(claim);
        if held + resolved.sources.len() > self.sources_per_item {
            return Err("too_many_sources");
        }
        if resolved
            .sources
            .iter()
            .any(|citation| citation.at.is_some_and(|at| !within(text, at)))
        {
            return Err("range_invalid");
        }
        for citation in &resolved.sources {
            self.cited(citation)?;
        }
        let citations = resolved
            .sources
            .into_iter()
            .map(|citation| Citation {
                at: citation
                    .at
                    .map(|(start, end)| (start + offset, end + offset)),
                ..citation
            })
            .collect();
        Ok(Provenance {
            kind: resolved.kind,
            processor: resolved.processor,
            span: (!text.is_empty()).then(|| (offset, offset + wire(text.len()) - 1)),
            citations,
        })
    }

    /// One row of the admission table: the cited version exists and has a
    /// value, and the range fits that value.
    fn cited(&self, citation: &Citation) -> Result<(), &'static str> {
        let versions = self.items.get(citation.item).ok_or("source_not_found")?;
        let cited = usize::try_from(citation.version - 1)
            .ok()
            .and_then(|index| versions.get(index));
        let Some(cited) = cited else {
            return if self.fault == Fault::CitesFutureVersion {
                Ok(())
            } else {
                Err("source_not_found")
            };
        };
        let value = cited.value.as_ref().ok_or("source_not_found")?;
        let fits = match (value, citation.range) {
            (_, None) => true,
            (Value::Text(body), Some(span)) => {
                span.unit == Unit::Bytes && within(body, (span.start, span.end))
            }
            (Value::Media(media), Some(span)) => {
                span.unit != Unit::Bytes || span.end < media_size(*media)
            }
        };
        if fits { Ok(()) } else { Err("range_invalid") }
    }

    /// The citations the item's newest version holds, across its records.
    pub(crate) fn citations(&self, item: usize) -> Vec<&Citation> {
        let versions = &self.items[item];
        let newest = match versions.last() {
            // A tombstone holds no value, so a deleted item cites nothing.
            Some(last) if last.value.is_none() && self.fault == Fault::DeleteKeepsCiting => {
                versions.iter().rev().nth(1)
            }
            last => last,
        };
        newest
            .into_iter()
            .flat_map(|version| &version.provenance)
            .flat_map(|record| &record.citations)
            .collect()
    }

    /// The items whose newest version cites `source`, at `version` when one
    /// is given.
    pub(crate) fn derived_by(&self, source: usize, version: Option<u64>) -> BTreeSet<usize> {
        (0..self.items.len())
            .filter(|item| {
                self.citations(*item).iter().any(|citation| {
                    citation.item == source
                        && version.is_none_or(|wanted| wanted == citation.version)
                })
            })
            .collect()
    }

    /// What has happened to `source` since `version`, for a citation of
    /// `range` of it. `None` for a citation admission never accepts: no
    /// such item, no such version, a tombstone.
    ///
    /// A citation of bytes of a text is about those bytes: it is stale
    /// when a later write changed any of them, and current while every
    /// later write left them alone. Any other citation is stale as soon as
    /// the source is written again.
    pub(crate) fn citation_state(
        &self,
        source: usize,
        version: u64,
        range: Option<Span>,
    ) -> Option<CitationState> {
        let versions = self.items.get(source)?;
        let index = usize::try_from(version.checked_sub(1)?).ok()?;
        let cited = versions.get(index)?.value.as_ref()?;
        let later = &versions[index + 1..];
        if later
            .last()
            .is_some_and(|last| last.change == Change::Deleted)
        {
            return Some(CitationState::SourceDeleted);
        }
        if !later.iter().any(|row| row.change == Change::Written) {
            return Some(CitationState::Current);
        }
        let (Value::Text(first), Some(range)) = (cited, range) else {
            return Some(CitationState::Stale);
        };
        if range.unit != Unit::Bytes {
            return Some(CitationState::Stale);
        }
        let mut held = (range.start, range.end);
        let mut body = first.as_str();
        for row in later {
            let Some(Value::Text(next)) = &row.value else {
                return Some(CitationState::Stale);
            };
            match kept(held, body, next) {
                Some(moved) => held = moved,
                None => return Some(CitationState::Stale),
            }
            body = next;
        }
        Some(CitationState::Current)
    }
}

/// Where the bytes `cited.0..=cited.1` of `old` are in `new`, when the write
/// from one to the other left them alone. What a write changed is what is
/// left of the old body after the bytes both bodies start with and the
/// bytes both end with are set aside, each cut moved back to a character
/// boundary. Bytes wholly inside the common start stay; bytes wholly inside
/// the common end move by the difference in length; any other were changed.
fn kept(cited: (u64, u64), old: &str, new: &str) -> Option<(u64, u64)> {
    let (old_bytes, new_bytes) = (old.as_bytes(), new.as_bytes());
    let shorter = old_bytes.len().min(new_bytes.len());
    let mut front = 0;
    while front < shorter && old_bytes[front] == new_bytes[front] {
        front += 1;
    }
    while !old.is_char_boundary(front) {
        front -= 1;
    }
    let mut tail = 0;
    while tail < shorter - front
        && old_bytes[old_bytes.len() - 1 - tail] == new_bytes[new_bytes.len() - 1 - tail]
    {
        tail += 1;
    }
    while !old.is_char_boundary(old_bytes.len() - tail) {
        tail -= 1;
    }
    let (front, tail_from) = (wire(front), wire(old_bytes.len() - tail));
    if cited.1 < front {
        return Some(cited);
    }
    if cited.0 >= tail_from {
        let (was, is) = (wire(old_bytes.len()), wire(new_bytes.len()));
        return Some((cited.0 + is - was, cited.1 + is - was));
    }
    None
}
