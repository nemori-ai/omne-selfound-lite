//! The session that turns a batch into a verdict.
//!
//! A session asks the host for the current view of each path it has not yet
//! seen, decides each envelope against a model, and returns one verdict for
//! the whole batch: every accepted effect or every named violation.
//!
//! The session keeps one view per path: the host's answer first, then what
//! this batch's own effects left there. A path a delete or a move vacated is
//! known to be empty, so a later envelope in the batch sees it free.
//!
//! Citations are another matter. A text written with a derivation claim is
//! checked against the committed value of each cited version, and the
//! session keeps those answers in a table of their own that the batch's
//! effects never touch: a version this batch produced is not citable.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Path, Version, Warning, WarningCode};

use crate::aggregate::{BucketKey, aggregate};
use crate::constraint::{Covenant, Severity};
use crate::edit;
use crate::kinds::{self, Kind, Read};
use crate::policy;
use crate::schema::{Change, Evolving, declare};
use crate::shape::{self, Reach, Search};
use crate::{
    ActiveModel, Adjacent, AtomicOp, Batch, ByteSpan, Citation, CitationClaim, Derivation,
    DerivationClaim, EraseKind, EraseView, ErasedAt, ItemValue, ItemView, MutationKind, Need, Node,
    NodeValue, Payload, RangeUnit, Resolved, Schema, Settled, SourceRange, Step, Supplied,
    TypeDecl, TypeStanding, Verdict, Violation, Way,
};

/// Open a decision session over a batch.
pub fn start(model: &ActiveModel, batch: &Batch) -> Session {
    begin(model, batch.envelopes.iter().map(kinds::resolve).collect())
}

/// Open a decision session over the batch that activates a changeset. Its
/// declarations may tighten a type: the host checks the values that stand
/// against what the batch leaves before it commits.
pub fn start_governed(model: &ActiveModel, batch: &Batch) -> Session {
    let mut session = start(model, batch);
    session.evolving = Evolving::MayTighten;
    session
}

/// An envelope as its kind read it, with the entry that judges it.
type Readable = (&'static Kind, Read);

/// A session over envelopes already read, or already refused.
fn begin(model: &ActiveModel, envelopes: Vec<Result<Readable, Violation>>) -> Session {
    Session {
        model: model.clone(),
        envelopes,
        index: 0,
        awaiting: None,
        views: BTreeMap::new(),
        cited: BTreeMap::new(),
        by_key: BTreeMap::new(),
        by_ends: BTreeMap::new(),
        by_id: BTreeMap::new(),
        edge_counts: BTreeMap::new(),
        edge_moves: BTreeMap::new(),
        adjacency: BTreeMap::new(),
        added: BTreeMap::new(),
        removed: BTreeSet::new(),
        searches: RefCell::new(BTreeMap::new()),
        steps: BTreeMap::new(),
        made: BTreeMap::new(),
        erased: BTreeMap::new(),
        erase_views: BTreeMap::new(),
        now: None,
        // The system domain's types are fixed; the host is not asked.
        schema: (model.domain == crate::schema::SYSTEM_DOMAIN).then(Schema::system),
        effects: Vec::new(),
        settled: Vec::new(),
        declared: Vec::new(),
        violations: Vec::new(),
        warned: Vec::new(),
        evolving: Evolving::RelaxOnly,
    }
}

#[derive(Debug)]
pub struct Session {
    model: ActiveModel,
    /// Each envelope as its kind read it, or the reason it does not read.
    envelopes: Vec<Result<Readable, Violation>>,
    /// Next envelope that still needs a decision.
    index: usize,
    /// What the host has been asked for, if anything.
    awaiting: Option<Wanted>,
    /// What each known path holds now; `None` is an empty path.
    views: BTreeMap<Path, Option<ItemView>>,
    /// The committed value of each cited (item, version); `None` is no
    /// value. Written only from the host's answers.
    cited: BTreeMap<(ItemId, u64), Option<ItemView>>,
    /// What each known (type, key) names now; `None` is no current node.
    by_key: BTreeMap<(u64, String), Option<ItemView>>,
    /// What each known (type, from, to) names now; `None` is no current edge.
    by_ends: BTreeMap<(u64, ItemId, ItemId), Option<ItemView>>,
    /// The current item of each known identifier; `None` is none.
    by_id: BTreeMap<ItemId, Option<ItemView>>,
    /// How many current edges end at an item, as the host counted them in
    /// committed state.
    edge_counts: BTreeMap<ItemId, u64>,
    /// What this batch's own edges add to those counts or take from them.
    /// Kept apart so that it holds whether the host is asked before or
    /// after the batch writes the edge.
    edge_moves: BTreeMap<ItemId, i64>,
    /// The current edges of a type at an item one way, as the host answered
    /// from committed state.
    adjacency: BTreeMap<(ItemId, Way, u64), Vec<Adjacent>>,
    /// The edges this batch has added so far, at each of their ends.
    added: BTreeMap<(ItemId, Way, u64), Vec<Adjacent>>,
    /// The committed edges this batch has taken away so far.
    removed: BTreeSet<ItemId>,
    /// Each search for a cycle that is under way, by the envelope it is for,
    /// the edge type, where it starts and what it looks for. It keeps its
    /// place between the host's answers, so each answer moves it one node
    /// on instead of starting it again.
    searches: RefCell<BTreeMap<(usize, u64, ItemId, ItemId), Search>>,
    /// What each committed version of a text after one of its versions
    /// changed, as the host answered: `None` when it no longer keeps them.
    steps: BTreeMap<(ItemId, u64), Option<Vec<edit::Step>>>,
    /// What each version of a text this batch itself wrote changed. Kept
    /// apart from the host's answer, which knows committed versions only.
    made: BTreeMap<ItemId, Vec<edit::Step>>,
    /// The erasure mark of each item the host was asked about.
    erased: BTreeMap<ItemId, Option<ErasedAt>>,
    /// What each identifier names for an erase, as the host answered.
    erase_views: BTreeMap<ItemId, Option<EraseView>>,
    /// The time the host gave for judging a legal hold's end.
    now: Option<u64>,
    /// The domain's types: the host's answer first, then what this batch's
    /// own declarations made of it.
    schema: Option<Schema>,
    effects: Vec<AtomicOp>,
    settled: Vec<Settled>,
    declared: Vec<TypeStanding>,
    violations: Vec<Violation>,
    /// What the covenant noted of the batch without refusing it, one by one;
    /// the verdict tells them by rule.
    warned: Vec<Violation>,
    /// What a declaration may do to a type: tighten it only in the batch
    /// that activates a changeset.
    evolving: Evolving,
}

/// What one admissible envelope comes to.
pub(crate) enum Settles {
    /// Write a whole node. A move also vacates the path it left.
    Put { node: Node, vacates: Option<Path> },
    Delete {
        item_id: ItemId,
        path: Path,
        version: Version,
    },
    /// The requested state already holds.
    Unchanged { item_id: ItemId, version: Version },
    /// A type as a declaration leaves it, with the counters after it.
    Declared {
        decl: TypeDecl,
        next_type: u64,
        next_field: u64,
    },
    /// A declaration that found everything it asks for already standing.
    Standing(TypeDecl),
    /// Write a whole node or edge. `findings` are what the covenant's
    /// guards say of the value: an error among them rejects the batch, a
    /// warning or a note goes on the receipt.
    PutStruct {
        item_id: ItemId,
        version: Version,
        schema_version: u64,
        value: ItemValue,
        findings: Vec<Violation>,
    },
    /// Delete a node or an edge; `value` is what it held.
    DropStruct {
        item_id: ItemId,
        version: Version,
        value: ItemValue,
        findings: Vec<Violation>,
    },
    /// Erase an item and all its versions; `findings` are what the
    /// covenant's shape rules say of erasing it.
    Erase {
        item_id: ItemId,
        path: Option<Path>,
        version: Version,
        findings: Vec<Violation>,
    },
    /// Replace parts of a text: the edits as placed on the current body,
    /// where each edit of the request landed, and what they leave.
    Edit {
        item_id: ItemId,
        path: Path,
        version: Version,
        placed: Vec<edit::Edit>,
        landed: Vec<edit::Span>,
        body: String,
        derivations: Vec<Derivation>,
    },
}

/// What the session waits on the host for.
#[derive(Clone, Debug)]
pub(crate) enum Wanted {
    Path(Path),
    Version(ItemId, Version),
    Schema,
    Key(u64, String),
    Ends(u64, ItemId, ItemId),
    Id(ItemId),
    Count(ItemId),
    Steps(ItemId, Version),
    Adjacent(ItemId, Way, u64),
    Erased(ItemId),
    EraseTarget(ItemId),
    Now,
}

impl Wanted {
    fn need(&self, domain: &str) -> Need {
        match self {
            Self::Path(path) => Need::ItemByPath {
                domain: domain.to_owned(),
                path: path.clone(),
            },
            Self::Version(item_id, version) => Need::ItemVersion {
                item_id: item_id.clone(),
                version: version.clone(),
            },
            Self::Schema => Need::Schema {
                domain: domain.to_owned(),
            },
            Self::Key(type_number, key) => Need::NodeByKey {
                domain: domain.to_owned(),
                type_number: *type_number,
                key: key.clone(),
            },
            Self::Ends(type_number, from, to) => Need::EdgeByEnds {
                domain: domain.to_owned(),
                type_number: *type_number,
                from: from.clone(),
                to: to.clone(),
            },
            Self::Id(item_id) => Need::ItemById {
                item_id: item_id.clone(),
            },
            Self::Count(item_id) => Need::EdgeCount {
                item_id: item_id.clone(),
            },
            Self::Steps(item_id, after) => Need::Steps {
                item_id: item_id.clone(),
                after: after.clone(),
            },
            Self::Adjacent(item_id, way, type_number) => Need::Adjacent {
                item_id: item_id.clone(),
                way: *way,
                type_number: *type_number,
            },
            Self::Erased(item_id) => Need::Erased {
                item_id: item_id.clone(),
            },
            Self::EraseTarget(item_id) => Need::EraseTarget {
                item_id: item_id.clone(),
            },
            Self::Now => Need::Now,
        }
    }
}

/// What the covenant noted without refusing, one warning per rule and
/// target: how many writes it noted, and the first.
fn told(warned: &[Violation]) -> Vec<Warning> {
    let key_of = |violation: &Violation| match &violation.rule {
        Some(rule) => BucketKey {
            severity: rule.severity,
            rule: rule.name.clone(),
            layer: rule.layer.number(),
            aggregation_key: rule.aggregation_key.clone(),
        },
        None => BucketKey {
            severity: Severity::Error,
            rule: violation.code.to_string(),
            layer: 1,
            aggregation_key: violation.code.to_string(),
        },
    };
    aggregate(warned, key_of, 1, usize::MAX)
        .buckets
        .into_iter()
        .map(|bucket| {
            let key = &bucket.key;
            let first = bucket
                .samples
                .first()
                .map_or("", |sample| sample.message.as_str());
            let said = if bucket.count == 1 {
                first.to_owned()
            } else {
                format!("{} writes; the first: {first}", bucket.count)
            };
            Warning {
                code: WarningCode::try_from("constraint").expect("the code is non-empty"),
                message: format!(
                    "{} ({}, {}): {said}",
                    key.rule,
                    key.severity.as_str(),
                    key.aggregation_key
                ),
            }
        })
        .collect()
}

/// Deciding an envelope either settles, is refused, or first needs one
/// more answer from the host.
pub(crate) type Attempt = Result<Result<Settles, Violation>, Wanted>;

impl Session {
    /// Advance the session. Returns one more need, or the final verdict.
    pub fn step(&mut self, supplied: Supplied) -> Step {
        if let Some(wanted) = self.awaiting.take()
            && let Some((code, message)) = self.take_supply(supplied, wanted)
        {
            self.refuse(code, message);
        }
        self.advance()
    }

    /// Take what the host supplied for the need this session awaits, or say
    /// why it does not answer it.
    fn take_supply(&mut self, supplied: Supplied, wanted: Wanted) -> Option<(ErrorCode, String)> {
        match (supplied, wanted) {
            (Supplied::Item(view), Wanted::Path(path)) => {
                self.views.insert(path, view);
                None
            }
            (Supplied::Item(view), Wanted::Version(item_id, version)) => {
                self.cited.insert((item_id, version.get()), view);
                None
            }
            (Supplied::Schema(schema), Wanted::Schema) => {
                self.schema = Some(schema);
                None
            }
            (Supplied::Item(view), Wanted::Key(type_number, key)) => {
                self.by_key.insert((type_number, key), view);
                None
            }
            (Supplied::Item(view), Wanted::Ends(type_number, from, to)) => {
                self.by_ends.insert((type_number, from, to), view);
                None
            }
            (Supplied::Item(view), Wanted::Id(item_id)) => {
                self.by_id.insert(item_id, view);
                None
            }
            (Supplied::Count(count), Wanted::Count(item_id)) => {
                self.edge_counts.insert(item_id, count);
                None
            }
            (Supplied::Steps(steps), Wanted::Steps(item_id, after)) => {
                self.steps.insert((item_id, after.get()), steps);
                None
            }
            (Supplied::Adjacent(edges), Wanted::Adjacent(item_id, way, type_number)) => {
                self.adjacency.insert((item_id, way, type_number), edges);
                None
            }
            (Supplied::Erased(mark), Wanted::Erased(item_id)) => {
                self.erased.insert(item_id, mark);
                None
            }
            (Supplied::EraseTarget(view), Wanted::EraseTarget(item_id)) => {
                self.erase_views.insert(item_id, view);
                None
            }
            (Supplied::Now(at), Wanted::Now) => {
                self.now = Some(at);
                None
            }
            (
                Supplied::Missing
                | Supplied::Schema(_)
                | Supplied::Count(_)
                | Supplied::Steps(_)
                | Supplied::Adjacent(_)
                | Supplied::Erased(_)
                | Supplied::EraseTarget(_)
                | Supplied::Now(_),
                _,
            )
            | (
                Supplied::Item(_),
                Wanted::Schema
                | Wanted::Count(_)
                | Wanted::Steps(..)
                | Wanted::Adjacent(..)
                | Wanted::Erased(_)
                | Wanted::EraseTarget(_)
                | Wanted::Now,
            ) => Some((
                ErrorCode::Internal,
                "the host could not supply what this write depends on".to_owned(),
            )),
            (Supplied::Unreadable(reason), _) => Some((
                ErrorCode::Maintenance,
                format!("the store could not read what this write depends on: {reason}"),
            )),
        }
    }

    /// Note a write the host could not be answered about as refused, at the
    /// envelope's place.
    fn refuse(&mut self, code: ErrorCode, message: String) {
        let path = match &self.envelopes[self.index] {
            Ok((_, Read::Item(envelope))) => Some(envelope.path.clone()),
            Ok((
                _,
                Read::Type(_)
                | Read::Node(_)
                | Read::Edge(_)
                | Read::Drop(_)
                | Read::Edit(_)
                | Read::Erase(_),
            )) => None,
            Err(refused) => refused.path.clone(),
        };
        self.violations.push(Violation {
            index: self.index,
            code,
            path,
            message,
            details: Vec::new(),
            rule: None,
        });
        self.index += 1;
    }

    fn advance(&mut self) -> Step {
        while self.index < self.envelopes.len() {
            let attempt = match &self.envelopes[self.index] {
                Ok((kind, read)) => (kind.attempt)(self, read),
                Err(refused) => Ok(Err(refused.clone())),
            };
            match attempt {
                Err(wanted) => {
                    let need = wanted.need(&self.model.domain);
                    self.awaiting = Some(wanted);
                    return Step::Need(vec![need]);
                }
                Ok(Ok(settles)) => self.settle(settles),
                Ok(Err(mut violation)) => {
                    violation.index = self.index;
                    self.violations.push(violation);
                }
            }
            self.index += 1;
        }
        if self.violations.is_empty() {
            Step::Done(Verdict::Accept {
                effects: std::mem::take(&mut self.effects),
                warnings: told(&self.warned),
                settled: std::mem::take(&mut self.settled),
                declared: std::mem::take(&mut self.declared),
            })
        } else {
            Step::Done(Verdict::Reject {
                violations: std::mem::take(&mut self.violations),
            })
        }
    }

    /// The view of a path, or the path itself when the host must be asked.
    fn known(&self, path: &Path) -> Result<Option<&ItemView>, Wanted> {
        match self.views.get(path) {
            Some(view) => Ok(view.as_ref()),
            None => Err(Wanted::Path(path.clone())),
        }
    }

    /// The committed value at a cited version, or the version itself when
    /// the host must be asked.
    pub(crate) fn committed(
        &self,
        item_id: &ItemId,
        version: &Version,
    ) -> Result<Option<&ItemView>, Wanted> {
        match self.cited.get(&(item_id.clone(), version.get())) {
            Some(view) => Ok(view.as_ref()),
            None => Err(Wanted::Version(item_id.clone(), version.clone())),
        }
    }

    /// Check each citation of a claim against committed state, in request
    /// order: first that the version has a value, then that its range lies
    /// in it. The first failure is the answer.
    /// Whether every source a claim cites holds a committed value at the
    /// cited version, with the cited range inside it. The refusal is a code
    /// and a reason; the caller says which envelope it is about.
    pub(crate) fn ground(
        &self,
        claim: &DerivationClaim,
    ) -> Result<Result<(), (ErrorCode, String)>, Wanted> {
        for source in &claim.sources {
            let Some(view) = self.committed(&source.item_id, &source.version)? else {
                if let Some(mark) = self.erased_mark(&source.item_id)? {
                    return Ok(Err((
                        ErrorCode::Erased,
                        format!(
                            "item {} was erased at position {}",
                            String::from(source.item_id.clone()),
                            mark.at
                        ),
                    )));
                }
                return Ok(Err((
                    ErrorCode::SourceNotFound,
                    format!(
                        "item {} has no value at version {}",
                        String::from(source.item_id.clone()),
                        source.version.get()
                    ),
                )));
            };
            if !within_source(source.range, &view.value) {
                return Ok(Err((
                    ErrorCode::RangeInvalid,
                    format!(
                        "the range does not lie in item {} at version {}",
                        String::from(source.item_id.clone()),
                        source.version.get()
                    ),
                )));
            }
        }
        Ok(Ok(()))
    }

    /// The model the batch is judged under.
    pub(crate) fn model(&self) -> &ActiveModel {
        &self.model
    }

    /// The domain's types, or the need for them.
    pub(crate) fn schema(&self) -> Result<&Schema, Wanted> {
        self.schema.as_ref().ok_or(Wanted::Schema)
    }

    /// The current node of a type and key, or the need for it.
    pub(crate) fn known_key(
        &self,
        type_number: u64,
        key: &str,
    ) -> Result<Option<&ItemView>, Wanted> {
        match self.by_key.get(&(type_number, key.to_owned())) {
            Some(view) => Ok(view.as_ref()),
            None => Err(Wanted::Key(type_number, key.to_owned())),
        }
    }

    /// The current edge of a type between two items, or the need for it.
    pub(crate) fn known_ends(
        &self,
        type_number: u64,
        from: &ItemId,
        to: &ItemId,
    ) -> Result<Option<&ItemView>, Wanted> {
        match self.by_ends.get(&(type_number, from.clone(), to.clone())) {
            Some(view) => Ok(view.as_ref()),
            None => Err(Wanted::Ends(type_number, from.clone(), to.clone())),
        }
    }

    /// The current item of an identifier, or the need for it.
    pub(crate) fn known_id(&self, item_id: &ItemId) -> Result<Option<&ItemView>, Wanted> {
        match self.by_id.get(item_id) {
            Some(view) => Ok(view.as_ref()),
            None => Err(Wanted::Id(item_id.clone())),
        }
    }

    /// The erasure mark of an item, or the need for it.
    pub(crate) fn erased_mark(&self, item_id: &ItemId) -> Result<Option<&ErasedAt>, Wanted> {
        match self.erased.get(item_id) {
            Some(mark) => Ok(mark.as_ref()),
            None => Err(Wanted::Erased(item_id.clone())),
        }
    }

    /// What an identifier names for an erase, or the need for it.
    fn erase_target(&self, item_id: &ItemId) -> Result<Option<&EraseView>, Wanted> {
        match self.erase_views.get(item_id) {
            Some(view) => Ok(view.as_ref()),
            None => Err(Wanted::EraseTarget(item_id.clone())),
        }
    }

    /// The current time the host gave, or the need for it.
    fn now(&self) -> Result<u64, Wanted> {
        self.now.ok_or(Wanted::Now)
    }

    /// What each version of a text after `after` changed, oldest first, or
    /// the need for it: the committed versions as the host answers, then
    /// the versions this batch wrote. `None` when the host no longer keeps
    /// the changes that far back.
    pub(crate) fn steps_since(
        &self,
        item_id: &ItemId,
        after: &Version,
    ) -> Result<Option<Vec<edit::Step>>, Wanted> {
        let Some(committed) = self.steps.get(&(item_id.clone(), after.get())) else {
            return Err(Wanted::Steps(item_id.clone(), after.clone()));
        };
        let Some(committed) = committed else {
            return Ok(None);
        };
        let made = self.made.get(item_id).map_or(&[][..], Vec::as_slice);
        Ok(Some(
            committed
                .iter()
                .chain(made.iter().filter(|step| step.version > after.get()))
                .cloned()
                .collect(),
        ))
    }

    /// How many current edges end at an item, or the need for the count:
    /// the committed ones the host counted, and this batch's own.
    pub(crate) fn edge_count(&self, item_id: &ItemId) -> Result<u64, Wanted> {
        let committed = self
            .edge_counts
            .get(item_id)
            .copied()
            .ok_or_else(|| Wanted::Count(item_id.clone()))?;
        let moved = self.edge_moves.get(item_id).copied().unwrap_or(0);
        Ok(committed.saturating_add_signed(moved))
    }

    /// The current edges of a type at an item one way, as this batch sees
    /// them: the committed ones the host answered, less those the batch took
    /// away, and those it added. Or the need for the committed ones.
    pub(crate) fn adjacent(
        &self,
        item_id: &ItemId,
        way: Way,
        type_number: u64,
    ) -> Result<Vec<Adjacent>, Wanted> {
        let key = (item_id.clone(), way, type_number);
        let committed = self
            .adjacency
            .get(&key)
            .ok_or_else(|| Wanted::Adjacent(item_id.clone(), way, type_number))?;
        Ok(committed
            .iter()
            .filter(|adjacent| !self.removed.contains(&adjacent.edge))
            .chain(self.added.get(&key).into_iter().flatten())
            .cloned()
            .collect())
    }

    /// Whether `target` can be reached from `start` along edges of a type,
    /// as this batch sees them, visiting at most the search bound of nodes;
    /// or the need for the next node's edges. The search keeps its place
    /// between the host's answers.
    pub(crate) fn reach(
        &self,
        type_number: u64,
        start: &ItemId,
        target: &ItemId,
    ) -> Result<Reach, Wanted> {
        let key = (self.index, type_number, start.clone(), target.clone());
        let mut searches = self.searches.borrow_mut();
        let search = searches
            .entry(key.clone())
            .or_insert_with(|| Search::from(start.clone()));
        let reached = search.run(target, |item| self.adjacent(item, Way::Out, type_number));
        // A search that came out is not asked again: what it visited goes.
        if reached.is_ok() {
            searches.remove(&key);
        }
        reached
    }

    /// Show this batch's added or removed edge at both of its ends.
    fn redraw(&mut self, edge: &ItemId, type_number: u64, from: &ItemId, to: &ItemId, turn: Edges) {
        let ends = [
            ((from.clone(), Way::Out, type_number), to),
            ((to.clone(), Way::In, type_number), from),
        ];
        for (key, peer) in ends {
            let added = self.added.entry(key).or_default();
            match turn {
                Edges::Gained => added.push(Adjacent {
                    edge: edge.clone(),
                    peer: peer.clone(),
                }),
                Edges::Lost => added.retain(|adjacent| adjacent.edge != *edge),
            }
        }
        if turn == Edges::Lost {
            self.removed.insert(edge.clone());
        }
    }

    /// Count one edge more or one fewer at an end, as this batch's doing.
    fn recount(&mut self, end: &ItemId, edges: Edges) {
        let moved = self.edge_moves.entry(end.clone()).or_insert(0);
        *moved = match edges {
            Edges::Gained => moved.saturating_add(1),
            Edges::Lost => moved.saturating_sub(1),
        };
    }

    /// Show a node or an edge as `view` in every view the batch has of it:
    /// its current version, or `None` once it is taken away. `value` says
    /// where it stands: its key, or its ends. `turn` says whether this makes
    /// one edge more or one fewer at those ends; another version of an edge
    /// that already stands makes neither.
    fn place(
        &mut self,
        item_id: &ItemId,
        value: &ItemValue,
        view: Option<ItemView>,
        turn: Option<Edges>,
    ) {
        match value {
            ItemValue::Node {
                type_number, key, ..
            } => {
                self.by_key
                    .insert((*type_number, key.clone()), view.clone());
            }
            ItemValue::Edge {
                type_number,
                from,
                to,
                ..
            } => {
                self.by_ends
                    .insert((*type_number, from.clone(), to.clone()), view.clone());
                if let Some(turn) = turn {
                    self.recount(from, turn);
                    if to != from {
                        self.recount(to, turn);
                    }
                    self.redraw(item_id, *type_number, from, to, turn);
                }
            }
            ItemValue::Text { .. } | ItemValue::Media { .. } => {}
        }
        self.by_id.insert(item_id.clone(), view);
    }

    /// Remember what a whole write of a text changed, so that an edit later
    /// in the batch, written against an earlier version, is placed across
    /// it. A write is one change: what is left of both bodies after their
    /// common ends are cut off.
    fn note_step(&mut self, node: &Node) {
        let ItemValue::Text { body: new, .. } = &node.value else {
            return;
        };
        let before = self.views.get(&node.path).and_then(Option::as_ref);
        let Some(ItemView {
            item_id,
            value: ItemValue::Text { body: old, .. },
            ..
        }) = before
        else {
            return;
        };
        if item_id != &node.item_id {
            return;
        }
        let Some(between) = edit::trim(old, new) else {
            return;
        };
        let step = edit::Step {
            version: node.version.get(),
            hunks: vec![edit::Hunk {
                start: between.span.start,
                old: between.span.end - between.span.start,
                new: u64::try_from(between.text.len()).unwrap_or(u64::MAX),
            }],
        };
        self.made
            .entry(node.item_id.clone())
            .or_default()
            .push(step);
    }

    /// Take an edit of a text in: the batch sees the new body by path and
    /// by identifier, and knows what this version changed.
    #[expect(
        clippy::too_many_arguments,
        reason = "the seven parts of one settled edit, taken apart at the one call site"
    )]
    fn settle_edit(
        &mut self,
        item_id: ItemId,
        path: Path,
        version: Version,
        placed: Vec<edit::Edit>,
        landed: Vec<edit::Span>,
        body: String,
        derivations: Vec<Derivation>,
    ) {
        let view = ItemView {
            item_id: item_id.clone(),
            path: Some(path.clone()),
            version: version.clone(),
            value: ItemValue::Text {
                body: body.clone(),
                derivations: derivations.clone(),
            },
        };
        self.by_id.insert(item_id.clone(), Some(view.clone()));
        self.views.insert(path.clone(), Some(view));
        self.made
            .entry(item_id.clone())
            .or_default()
            .push(edit::Step {
                version: version.get(),
                hunks: placed
                    .iter()
                    .map(|edit| edit::Hunk {
                        start: edit.span.start,
                        old: edit.span.end - edit.span.start,
                        new: u64::try_from(edit.text.len()).unwrap_or(u64::MAX),
                    })
                    .collect(),
            });
        self.settled.push(Settled {
            item_id: item_id.clone(),
            version: version.clone(),
        });
        self.effects.push(AtomicOp::EditText {
            item_id,
            path,
            version,
            placed,
            landed,
            body,
            derivations,
        });
    }

    /// Take a declaration into the schema the rest of the batch is judged
    /// against: one version on, the type under its name.
    fn declare(&mut self, decl: TypeDecl, next_type: u64, next_field: u64) {
        let schema = self.schema.get_or_insert_with(Schema::empty);
        schema.version += 1;
        schema.next_type = next_type;
        schema.next_field = next_field;
        schema.types.retain(|known| known.name != decl.name);
        schema.types.push(decl.clone());
        let schema_version = schema.version;
        self.declared.push(TypeStanding {
            decl: decl.clone(),
            schema_version,
        });
        self.effects.push(AtomicOp::PutType {
            decl,
            schema_version,
            next_type,
            next_field,
        });
    }

    /// Take what the covenant found of the current envelope: errors are
    /// the batch's violations, the rest its warnings.
    /// Whether the envelope stands: an envelope the covenant refuses leaves
    /// the batch's view as it was, as any refused envelope does.
    fn found(&mut self, findings: Vec<Violation>) -> bool {
        let mut stands = true;
        for mut finding in findings {
            finding.index = self.index;
            let severity = finding
                .rule
                .as_ref()
                .map_or(Severity::Error, |rule| rule.severity);
            if severity == Severity::Error {
                self.violations.push(finding);
                stands = false;
            } else {
                self.warned.push(finding);
            }
        }
        stands
    }

    /// Write a whole node or edge.
    fn put_struct(
        &mut self,
        item_id: ItemId,
        version: Version,
        schema_version: u64,
        value: ItemValue,
    ) {
        let view = ItemView {
            item_id: item_id.clone(),
            path: None,
            version: version.clone(),
            value: value.clone(),
        };
        // Versions run from 1 and a deleted item is never written again, so
        // the first version is the one that creates.
        let turn = (version.get() == 1).then_some(Edges::Gained);
        self.place(&item_id, &value, Some(view), turn);
        self.settled.push(Settled {
            item_id: item_id.clone(),
            version: version.clone(),
        });
        self.effects.push(AtomicOp::PutStruct {
            item_id,
            version,
            schema_version,
            value,
        });
    }

    /// The covenant writes are judged by.
    pub(crate) fn covenant(&self) -> &Covenant {
        &self.model.covenant
    }

    fn settle(&mut self, settles: Settles) {
        match settles {
            Settles::Put { node, vacates } => {
                if let Some(left) = vacates {
                    self.views.insert(left, None);
                }
                let view = ItemView {
                    item_id: node.item_id.clone(),
                    path: Some(node.path.clone()),
                    version: node.version.clone(),
                    value: item_value(&node.value),
                };
                self.note_step(&node);
                // An edge of this batch may name the item by its identifier.
                self.by_id.insert(node.item_id.clone(), Some(view.clone()));
                self.views.insert(node.path.clone(), Some(view));
                self.settled.push(Settled {
                    item_id: node.item_id.clone(),
                    version: node.version.clone(),
                });
                self.effects.push(AtomicOp::PutNode(node));
            }
            Settles::Delete {
                item_id,
                path,
                version,
            } => {
                self.views.insert(path.clone(), None);
                self.by_id.insert(item_id.clone(), None);
                self.settled.push(Settled {
                    item_id: item_id.clone(),
                    version: version.clone(),
                });
                self.effects.push(AtomicOp::DeleteNode {
                    item_id,
                    path,
                    version,
                });
            }
            Settles::Unchanged { item_id, version } => {
                self.settled.push(Settled { item_id, version });
            }
            Settles::Declared {
                decl,
                next_type,
                next_field,
            } => self.declare(decl, next_type, next_field),
            Settles::Standing(decl) => {
                let schema_version = self.schema.as_ref().map_or(0, |schema| schema.version);
                self.declared.push(TypeStanding {
                    decl,
                    schema_version,
                });
            }
            Settles::PutStruct {
                item_id,
                version,
                schema_version,
                value,
                findings,
            } => {
                if self.found(findings) {
                    self.put_struct(item_id, version, schema_version, value);
                }
            }
            Settles::Edit {
                item_id,
                path,
                version,
                placed,
                landed,
                body,
                derivations,
            } => self.settle_edit(item_id, path, version, placed, landed, body, derivations),
            Settles::DropStruct {
                item_id,
                version,
                value,
                findings,
            } => {
                if !self.found(findings) {
                    return;
                }
                self.place(&item_id, &value, None, Some(Edges::Lost));
                self.settled.push(Settled {
                    item_id: item_id.clone(),
                    version: version.clone(),
                });
                self.effects
                    .push(AtomicOp::DeleteStruct { item_id, version });
            }
            Settles::Erase {
                item_id,
                path,
                version,
                findings,
            } => self.settle_erase(item_id, path, version, findings),
        }
    }

    /// Leave an erased item as the batch leaves it: its path free, its
    /// identifier naming nothing, and an effect that carries no content.
    fn settle_erase(
        &mut self,
        item_id: ItemId,
        path: Option<Path>,
        version: Version,
        findings: Vec<Violation>,
    ) {
        if !self.found(findings) {
            return;
        }
        if let Some(path) = path {
            self.views.insert(path, None);
        }
        self.by_id.insert(item_id.clone(), None);
        self.settled.push(Settled {
            item_id: item_id.clone(),
            version,
        });
        self.effects.push(AtomicOp::Erase { item_id });
    }
}

/// Declare a type, or relax one, against the schema as this batch has left
/// it so far.
pub(crate) fn declare_type(session: &Session, read: &Read) -> Attempt {
    let Read::Type(asked) = read else {
        return Ok(Err(misread()));
    };
    let Some(schema) = session.schema.as_ref() else {
        return Err(Wanted::Schema);
    };
    Ok(match declare(schema, asked, session.evolving) {
        Ok(Change::Unchanged(decl)) => Ok(Settles::Standing(decl)),
        Ok(Change::Declared {
            decl,
            next_type,
            next_field,
        }) => Ok(Settles::Declared {
            decl,
            next_type,
            next_field,
        }),
        Err(refused) => Err(Violation {
            index: 0,
            code: refused.code,
            path: None,
            message: refused.message,
            details: refused.details,
            rule: None,
        }),
    })
}

/// Which way a count of edges moves.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Edges {
    Gained,
    Lost,
}

/// A kind was handed an envelope read as another kind's. The registry pairs
/// each entry with its own reading, so this is a defect, not a request.
pub(crate) fn misread() -> Violation {
    Violation {
        index: 0,
        code: ErrorCode::Internal,
        path: None,
        message: "an envelope was read as another kind's".to_owned(),
        details: Vec::new(),
        rule: None,
    }
}

/// Erase the item an address names, with all its versions.
///
/// The grant is judged before the writer sees the batch and the read scope
/// hides what the caller may not read, so what is left here is the order of
/// the rows the writer can answer: an item already erased is answered again
/// with where it was erased; a legal hold that still holds refuses naming
/// its basis and end; an effective retention other than erasure on request
/// refuses naming the value and where it comes from; an item that is a
/// shape's center or has edges still at it refuses as a delete does; the
/// rest is erased, whether its history is immutable or not.
pub(crate) fn erase_item(session: &Session, read: &Read) -> Attempt {
    if session.model.domain == crate::schema::SYSTEM_DOMAIN {
        return Ok(Err(no_item()));
    }
    let view = match erase_asked(session, read)? {
        Ok(EraseAsked::View(view)) => view,
        Ok(EraseAsked::Again { item_id, version }) => {
            return Ok(Ok(Settles::Unchanged { item_id, version }));
        }
        Ok(EraseAsked::Nothing) => return Ok(Err(no_item())),
        Err(violation) => return Ok(Err(violation)),
    };
    judge_the_erasure(session, view)
}

/// What an erase's address names: an item as it stands, an item that was
/// already erased, or nothing this batch may erase.
enum EraseAsked {
    View(EraseView),
    Again { item_id: ItemId, version: Version },
    Nothing,
}

/// What an erase's address names, as the host answered it.
fn erase_asked(session: &Session, read: &Read) -> Result<Result<EraseAsked, Violation>, Wanted> {
    Ok(match read {
        Read::Item(envelope) if matches!(envelope.payload, Payload::Erase) => {
            let Some(found) = session.known(&envelope.path)? else {
                return Ok(Ok(EraseAsked::Nothing));
            };
            let kind = match &found.value {
                ItemValue::Text { .. } => EraseKind::Text,
                ItemValue::Media { .. } => EraseKind::Media,
                ItemValue::Node { .. } | ItemValue::Edge { .. } => return Ok(Err(misread())),
            };
            Ok(EraseAsked::View(EraseView {
                item_id: found.item_id.clone(),
                kind,
                path: Some(envelope.path.clone()),
                version: found.version.clone(),
                deleted: false,
                key: None,
                from: None,
                to: None,
            }))
        }
        Read::Erase(write) => match session.erase_target(&write.item_id)? {
            Some(found) => Ok(EraseAsked::View(found.clone())),
            None => Ok(match session.erased_mark(&write.item_id)? {
                Some(mark) => EraseAsked::Again {
                    item_id: write.item_id.clone(),
                    version: mark.version.clone(),
                },
                None => EraseAsked::Nothing,
            }),
        },
        _ => Err(misread()),
    })
}

/// Judge an item's erasure: the retention that holds, the edges that keep
/// it, and what the covenant's shapes say of it.
fn judge_the_erasure(session: &Session, view: EraseView) -> Attempt {
    let Some(type_name) = erase_type_name(session, &view)? else {
        return Ok(Err(misread()));
    };
    if let Some(refused) = retention_refusal(session, &view, &type_name)? {
        return Ok(Err(refused));
    }
    if !matches!(view.kind, EraseKind::Edge { .. }) {
        let edges = session.edge_count(&view.item_id)?;
        if edges > 0 {
            return Ok(Err(held_by_edges(view.path.as_ref(), edges)));
        }
    }
    let findings = match erase_findings(session, &view)? {
        Ok(findings) => findings,
        Err(refused) => return Ok(Err(refused)),
    };
    Ok(Ok(Settles::Erase {
        item_id: view.item_id,
        path: view.path,
        version: view.version,
        findings,
    }))
}

/// The name of the type an erasure is judged under: `text` and `media`, or
/// the name the domain gives a node's or an edge's type. `None` when the
/// domain declares no type of that number.
fn erase_type_name(session: &Session, view: &EraseView) -> Result<Option<String>, Wanted> {
    Ok(match view.kind {
        EraseKind::Text => Some("text".to_owned()),
        EraseKind::Media => Some("media".to_owned()),
        EraseKind::Node { type_number } | EraseKind::Edge { type_number } => session
            .schema()?
            .types
            .iter()
            .find(|decl| decl.number == type_number)
            .map(|decl| decl.name.clone()),
    })
}

/// The refusal of a retention that does not let this item be erased: a
/// legal hold that still holds, or an effective retention other than
/// erasure on request.
fn retention_refusal(
    session: &Session,
    view: &EraseView,
    type_name: &str,
) -> Result<Option<Violation>, Wanted> {
    let path = view.path.as_ref().map(|path| path.as_str());
    let first = session
        .model
        .policy
        .effective_at(type_name, path, None)
        .retention;
    let (retention, source) = match &first.0 {
        policy::Retention::LegalHold { basis, until } => {
            let now = match until {
                Some(_) => Some(session.now()?),
                None => None,
            };
            let expired = matches!((until, now), (Some(end), Some(at)) if at >= *end);
            if expired {
                session
                    .model
                    .policy
                    .effective_at(type_name, path, now)
                    .retention
            } else {
                let mut details = vec![("basis".to_owned(), basis.clone())];
                let when = match (until, now) {
                    (Some(end), _) => format!("until {end}"),
                    (None, _) => "with no end".to_owned(),
                };
                if let Some(end) = until {
                    details.push(("until".to_owned(), end.to_string()));
                }
                return Ok(Some(Violation {
                    index: 0,
                    code: ErrorCode::UnderLegalHold,
                    path: view.path.clone(),
                    message: format!(
                        "the policy holds this item under legal hold: {basis}, {when}"
                    ),
                    details,
                    rule: None,
                }));
            }
        }
        _ => first,
    };
    if matches!(retention, policy::Retention::OnRequest) {
        return Ok(None);
    }
    let value = serde_json::to_string(&retention).unwrap_or_default();
    let from = policy_origin(&source);
    Ok(Some(Violation {
        index: 0,
        code: ErrorCode::ErasureNotDeclared,
        path: view.path.clone(),
        message: format!(
            "erasure on request is not declared here: the effective retention is {value} \
             from {from}"
        ),
        details: vec![
            ("retention".to_owned(), value),
            ("retention_from".to_owned(), from),
        ],
        rule: None,
    }))
}

/// What the covenant's shapes say of erasing this item, or the refusal a
/// shape makes of it.
fn erase_findings(
    session: &Session,
    view: &EraseView,
) -> Result<Result<Vec<Violation>, Violation>, Wanted> {
    Ok(match view.kind {
        EraseKind::Text | EraseKind::Media => Ok(Vec::new()),
        EraseKind::Node { type_number } => {
            let key = view.key.as_deref().unwrap_or("");
            Ok(shape::on_drop_node(session, type_number, key))
        }
        EraseKind::Edge { type_number } => {
            let schema = session.schema()?;
            match schema.types.iter().find(|decl| decl.number == type_number) {
                Some(decl) => {
                    let from = view.from.as_ref();
                    let to = view.to.as_ref();
                    match (from, to) {
                        (Some(from), Some(to)) => {
                            Ok(shape::on_drop_edge(session, decl, &view.item_id, from, to)?)
                        }
                        _ => Err(misread()),
                    }
                }
                None => Err(misread()),
            }
        }
    })
}

fn no_item() -> Violation {
    Violation {
        index: 0,
        code: ErrorCode::NotFound,
        path: None,
        message: "the address holds no item".to_owned(),
        details: Vec::new(),
        rule: None,
    }
}

/// Where an effective retention comes from, said for a refusal.
fn policy_origin(source: &policy::Source) -> String {
    match source {
        policy::Source::Default => "the default".to_owned(),
        policy::Source::Rule(on) => match on.parts() {
            ("domain", _) => "the domain".to_owned(),
            ("type", Some(name)) => format!("type `{name}`"),
            ("prefix", Some(prefix)) => format!("prefix `{prefix}`"),
            (layer, _) => layer.to_owned(),
        },
    }
}

/// Delete the item at the envelope's path, leaving its tombstone version.
pub(crate) fn delete_item(session: &Session, read: &Read) -> Attempt {
    let Read::Item(envelope) = read else {
        return Ok(Err(misread()));
    };
    let Some(view) = session.known(&envelope.path)? else {
        return Ok(Err(violation(
            envelope,
            ErrorCode::NotFound,
            "the path holds no item",
        )));
    };
    if let Err(conflict) = check_base(envelope, &view.item_id, &view.version) {
        return Ok(Err(conflict));
    }
    if let Some(kept) = kept_as_is(session, view, &envelope.path) {
        return Ok(Err(kept));
    }
    // A text or a media item can be an end of an edge; while it is, it stays.
    let edges = session.edge_count(&view.item_id)?;
    if edges > 0 {
        return Ok(Err(held_by_edges(Some(&envelope.path), edges)));
    }
    Ok(Ok(Settles::Delete {
        item_id: view.item_id.clone(),
        path: envelope.path.clone(),
        version: bump(&view.version),
    }))
}

/// The refusal of a write that would replace, move or delete a text or a
/// media item its domain's policy keeps immutable where it stands; `None`
/// when the policy lets it change.
pub(crate) fn kept_as_is(session: &Session, view: &ItemView, path: &Path) -> Option<Violation> {
    let type_name = match view.value {
        ItemValue::Text { .. } => "text",
        ItemValue::Media { .. } => "media",
        ItemValue::Node { .. } | ItemValue::Edge { .. } => return None,
    };
    kept(session, type_name, Some(path)).map(|from| Violation {
        index: 0,
        code: ErrorCode::ImmutableValue,
        path: Some(path.clone()),
        message: format!(
            "the policy keeps values {from} immutable: it is not replaced, moved or deleted; \
             append a correction with text_append"
        ),
        details: Vec::new(),
        rule: None,
    })
}

/// The refusal of a write that would replace or delete a node or an edge
/// of `type_name` its domain's policy keeps immutable; `None` when the
/// policy lets it change.
pub(crate) fn kept_unchanged(session: &Session, type_name: &str) -> Option<Violation> {
    kept(session, type_name, None).map(|from| Violation {
        index: 0,
        code: ErrorCode::ImmutableValue,
        path: None,
        message: format!(
            "the policy keeps values {from} immutable: a node or an edge is written once and \
             is not replaced or deleted"
        ),
        details: Vec::new(),
        rule: None,
    })
}

/// Where the policy that keeps values of `type_name` at `path` immutable
/// comes from, said for a refusal; `None` when it lets them change.
fn kept(session: &Session, type_name: &str, path: Option<&Path>) -> Option<String> {
    let (history, source) = session
        .model
        .policy
        .effective(type_name, path.map(|path| path.as_str()))
        .history;
    if history != policy::History::Immutable {
        return None;
    }
    let from = match source {
        policy::Source::Rule(policy::Layer::Prefix(prefix)) => format!("under `{prefix}`"),
        policy::Source::Rule(policy::Layer::Type(name)) => format!("for `{name}`"),
        policy::Source::Rule(policy::Layer::Domain) | policy::Source::Default => {
            "in this domain".to_owned()
        }
    };
    Some(from)
}

/// The refusal of a deletion of an item that current edges still end at.
pub(crate) fn held_by_edges(path: Option<&Path>, edges: u64) -> Violation {
    Violation {
        index: 0,
        code: ErrorCode::HasEdges,
        path: path.cloned(),
        message: format!(
            "{edges} current edge(s) end at this item; delete them first, then the item"
        ),
        details: vec![("edges".to_owned(), edges.to_string())],
        rule: None,
    }
}

/// Give the item at the envelope's path another path.
pub(crate) fn move_item(session: &Session, read: &Read) -> Attempt {
    let Read::Item(envelope) = read else {
        return Ok(Err(misread()));
    };
    let Payload::Move { to } = &envelope.payload else {
        return Ok(Err(mismatch(envelope)));
    };
    // The order of refusals is fixed: source, base, target.
    let Some(view) = session.known(&envelope.path)? else {
        return Ok(Err(violation(
            envelope,
            ErrorCode::NotFound,
            "the path holds no item",
        )));
    };
    if let Err(conflict) = check_base(envelope, &view.item_id, &view.version) {
        return Ok(Err(conflict));
    }
    if to != &envelope.path
        && let Some(kept) = kept_as_is(session, view, &envelope.path)
    {
        return Ok(Err(kept));
    }
    if to == &envelope.path {
        return Ok(Ok(Settles::Unchanged {
            item_id: view.item_id.clone(),
            version: view.version.clone(),
        }));
    }
    if session.known(to)?.is_some() {
        return Ok(Err(violation(
            envelope,
            ErrorCode::PathOccupied,
            format!(
                "the target path {} holds another item",
                String::from(to.clone())
            ),
        )));
    }
    Ok(Ok(Settles::Put {
        node: Node {
            item_id: view.item_id.clone(),
            path: to.clone(),
            value: node_value(&view.value),
            version: bump(&view.version),
        },
        vacates: Some(envelope.path.clone()),
    }))
}

/// Write the value the envelope carries at its path: a text, an addition to
/// a text, or media.
pub(crate) fn put_value(session: &Session, read: &Read) -> Attempt {
    let Read::Item(envelope) = read else {
        return Ok(Err(misread()));
    };
    let current = session.known(&envelope.path)?;
    if let (Some(view), false) = (
        current,
        matches!(envelope.payload, Payload::TextAppend { .. }),
    ) && let Some(kept) = kept_as_is(session, view, &envelope.path)
    {
        return Ok(Err(kept));
    }
    let node = match decide_one(&session.model, envelope, current.cloned()) {
        Ok(node) => node,
        Err(refused) => return Ok(Err(refused)),
    };
    if let Some(claim) = claim_of(&envelope.payload)
        && let Err((code, message)) = session.ground(claim)?
    {
        return Ok(Err(violation(envelope, code, message)));
    }
    Ok(Ok(Settles::Put {
        node,
        vacates: None,
    }))
}

fn mismatch(envelope: &Resolved) -> Violation {
    let item_id = String::from(envelope.item_id.clone());
    violation(
        envelope,
        ErrorCode::Internal,
        format!("payload does not match mutation kind for item {item_id}"),
    )
}

fn claim_of(payload: &Payload) -> Option<&DerivationClaim> {
    match payload {
        Payload::Text { derivation, .. } | Payload::TextAppend { derivation, .. } => {
            derivation.as_ref()
        }
        Payload::Media { .. } | Payload::Move { .. } | Payload::Delete | Payload::Erase => None,
    }
}

/// Whether a citation's range lies in the cited value. Text is addressed
/// only in bytes, on character boundaries; media in any unit, and only a
/// byte range is checked against its size, since media is not decoded.
pub(crate) fn within_source(range: Option<SourceRange>, value: &ItemValue) -> bool {
    let Some(range) = range else {
        return true;
    };
    match (value, range.unit()) {
        (ItemValue::Text { body, .. }, RangeUnit::Bytes) => range.span().slice(body).is_some(),
        (ItemValue::Media { size, .. }, RangeUnit::Bytes) => range.end() < *size,
        (ItemValue::Media { .. }, RangeUnit::Ms | RangeUnit::Pages) => true,
        // A text has no time or pages. A node or an edge is cited whole: it
        // has no bytes, time or pages.
        (ItemValue::Text { .. }, RangeUnit::Ms | RangeUnit::Pages)
        | (ItemValue::Node { .. } | ItemValue::Edge { .. }, _) => false,
    }
}

/// The provenance a text value leaves after this call. `kept` is what the
/// value keeps of the old provenance: nothing for a write, all of it for an
/// append. A claim adds one record over `text`, the text of this call, which
/// sits at byte `offset` of the new body. The count and each `at` are judged
/// here, in that order; the citations themselves are grounded later, against
/// committed state.
fn provenance(
    model: &ActiveModel,
    envelope: &Resolved,
    mut kept: Vec<Derivation>,
    claim: Option<&DerivationClaim>,
    text: &str,
    offset: usize,
) -> Result<Vec<Derivation>, Violation> {
    let Some(claim) = claim else {
        return Ok(kept);
    };
    let total = kept
        .iter()
        .map(|derivation| derivation.citations.len())
        .sum::<usize>()
        .saturating_add(claim.sources.len());
    let limit = model.limits.sources_per_item;
    if u64::try_from(total).map_or(true, |total| total > limit) {
        return Err(violation(
            envelope,
            ErrorCode::TooManySources,
            format!("the item would cite {total} sources; the limit is {limit}"),
        ));
    }
    let citations = claim
        .sources
        .iter()
        .map(|source| cited(envelope, source, text, offset))
        .collect::<Result<Vec<_>, _>>()?;
    kept.push(Derivation {
        kind: claim.kind.clone(),
        processor: claim.processor.clone(),
        span: ByteSpan::covering(text, offset),
        citations,
    });
    Ok(kept)
}

/// A citation as stored: its `at` checked against this call's text and
/// moved to the position that text takes in the whole body.
fn cited(
    envelope: &Resolved,
    source: &CitationClaim,
    text: &str,
    offset: usize,
) -> Result<Citation, Violation> {
    let at = match source.at {
        None => None,
        Some(at) => match at.slice(text).and_then(|_| at.shifted(offset)) {
            Some(placed) => Some(placed),
            None => {
                return Err(violation(
                    envelope,
                    ErrorCode::RangeInvalid,
                    format!(
                        "at {}..={} does not lie on this call's {}-byte text",
                        at.start(),
                        at.end(),
                        text.len()
                    ),
                ));
            }
        },
    };
    Ok(Citation {
        item_id: source.item_id.clone(),
        version: source.version.clone(),
        range: source.range,
        at,
    })
}

fn node_value(value: &ItemValue) -> NodeValue {
    value.clone()
}

fn item_value(value: &NodeValue) -> ItemValue {
    value.clone()
}

fn violation(envelope: &Resolved, code: ErrorCode, message: impl Into<String>) -> Violation {
    Violation {
        index: 0,
        code,
        path: Some(envelope.path.clone()),
        message: message.into(),
        details: Vec::new(),
        rule: None,
    }
}

pub(crate) fn bump(version: &Version) -> Version {
    Version::from(NonZeroU64::new(version.get() + 1).expect("versions do not overflow"))
}

/// A body over the declared limit is refused by name, never truncated.
fn within_limit(
    model: &ActiveModel,
    envelope: &Resolved,
    body: &str,
    what: &str,
) -> Result<(), Violation> {
    let limit = model.limits.text_body_bytes;
    let within = u64::try_from(body.len()).is_ok_and(|size| size <= limit);
    if !within {
        return Err(violation(
            envelope,
            ErrorCode::BodyTooLarge,
            format!("{what} {} bytes; the limit is {limit}", body.len()),
        ));
    }
    Ok(())
}

/// Decide one envelope against its current view.
fn decide_one(
    model: &ActiveModel,
    envelope: &Resolved,
    current: Option<ItemView>,
) -> Result<Node, Violation> {
    match (&envelope.kind, &envelope.payload, current) {
        (MutationKind::TextPut, Payload::Text { body, derivation }, current) => {
            put_text(model, envelope, body, derivation.as_ref(), current)
        }
        (
            MutationKind::TextAppend,
            Payload::TextAppend {
                addition,
                derivation,
            },
            current,
        ) => append_text(model, envelope, addition, derivation.as_ref(), current),
        (
            MutationKind::MediaPut,
            Payload::Media {
                media_type,
                size,
                digest,
                title,
            },
            current,
        ) => {
            if *size > model.limits.media_bytes {
                return Err(violation(
                    envelope,
                    ErrorCode::MediaTooLarge,
                    format!(
                        "media is {size} bytes; the limit is {}",
                        model.limits.media_bytes
                    ),
                ));
            }
            let value = NodeValue::Media {
                media_type: media_type.clone(),
                size: *size,
                digest: digest.clone(),
                title: title.clone(),
            };
            put_media(envelope, value, current)
        }
        _ => Err(mismatch(envelope)),
    }
}

/// Write a whole text on the envelope's path: a first version where the path
/// is free, the next version over text, a refusal over media. The value is
/// replaced, provenance included.
fn put_text(
    model: &ActiveModel,
    envelope: &Resolved,
    body: &str,
    claim: Option<&DerivationClaim>,
    current: Option<ItemView>,
) -> Result<Node, Violation> {
    let (item_id, version) = match current {
        None if envelope.expects.is_some() => {
            return Err(violation(
                envelope,
                ErrorCode::NotFound,
                "the path holds no item; the item this write names is not there",
            ));
        }
        None => (envelope.item_id.clone(), Version::from(NonZeroU64::MIN)),
        Some(view) => match view.value {
            ItemValue::Media { .. } => {
                return Err(violation(
                    envelope,
                    ErrorCode::PathOccupied,
                    "the path holds media",
                ));
            }
            ItemValue::Node { .. } | ItemValue::Edge { .. } => return Err(off_path(envelope)),
            ItemValue::Text { .. } => {
                check_base(envelope, &view.item_id, &view.version)?;
                (view.item_id, bump(&view.version))
            }
        },
    };
    within_limit(model, envelope, body, "body is")?;
    let derivations = provenance(model, envelope, Vec::new(), claim, body, 0)?;
    Ok(Node {
        item_id,
        path: envelope.path.clone(),
        value: NodeValue::Text {
            body: body.to_owned(),
            derivations,
        },
        version,
    })
}

/// Add text to the end of the text on the envelope's path. The provenance it
/// found stays; a claim adds a record over the addition.
fn append_text(
    model: &ActiveModel,
    envelope: &Resolved,
    addition: &str,
    claim: Option<&DerivationClaim>,
    current: Option<ItemView>,
) -> Result<Node, Violation> {
    let Some(view) = current else {
        return Err(violation(
            envelope,
            ErrorCode::NotFound,
            "the path does not exist; text_append only adds to existing text, create it with text_write",
        ));
    };
    let ItemValue::Text { body, derivations } = view.value else {
        return Err(violation(
            envelope,
            ErrorCode::WrongKind,
            "the path holds media, not text",
        ));
    };
    let appended = format!("{body}{addition}");
    within_limit(model, envelope, &appended, "the appended body would be")?;
    let derivations = provenance(model, envelope, derivations, claim, addition, body.len())?;
    Ok(Node {
        item_id: view.item_id,
        path: envelope.path.clone(),
        value: NodeValue::Text {
            body: appended,
            derivations,
        },
        version: bump(&view.version),
    })
}

/// Place a media value on the envelope's path: a first version where the path
/// is free, the next version over media, a refusal over text.
fn put_media(
    envelope: &Resolved,
    value: NodeValue,
    current: Option<ItemView>,
) -> Result<Node, Violation> {
    match current {
        None => Ok(Node {
            item_id: envelope.item_id.clone(),
            path: envelope.path.clone(),
            value,
            version: Version::from(NonZeroU64::MIN),
        }),
        Some(view) => match view.value {
            ItemValue::Text { .. } => Err(violation(
                envelope,
                ErrorCode::PathOccupied,
                "the path holds text",
            )),
            ItemValue::Node { .. } | ItemValue::Edge { .. } => Err(off_path(envelope)),
            ItemValue::Media { .. } => {
                check_base(envelope, &view.item_id, &view.version)?;
                Ok(Node {
                    item_id: view.item_id.clone(),
                    path: envelope.path.clone(),
                    value,
                    version: bump(&view.version),
                })
            }
        },
    }
}

/// A node or an edge has no path, so a path never holds one; a host that
/// answers a path with one has answered wrongly.
fn off_path(envelope: &Resolved) -> Violation {
    violation(
        envelope,
        ErrorCode::Internal,
        "the host answered a path with a node or an edge",
    )
}

/// Refuse a write whose base is not what the path holds: another item than
/// the one the write names, or another version than the one it was based
/// on. An item deleted and another created at its path can come to the same
/// version number; the identifier tells the two apart.
fn check_base(envelope: &Resolved, item_id: &ItemId, current: &Version) -> Result<(), Violation> {
    if let Some(named) = &envelope.expects
        && named != item_id
    {
        let mut another = violation(
            envelope,
            ErrorCode::VersionConflict,
            "the path holds another item than the one this write names; read the path again",
        );
        another.details = vec![
            ("item_id".to_owned(), String::from(item_id.clone())),
            ("current_version".to_owned(), current.get().to_string()),
        ];
        return Err(another);
    }
    match &envelope.based_on {
        None => Ok(()),
        Some(base) if base.get() == current.get() => Ok(()),
        Some(base) => Err(violation(
            envelope,
            ErrorCode::VersionConflict,
            format!(
                "based on version {}; the current version is {}",
                base.get(),
                current.get()
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use engram_contract::{Digest, ItemId};

    use super::*;
    use crate::{Attribution, ItemValue, Limits, MutationKind, Payload, Supplied, Verdict};

    fn model(text_bytes: u64) -> ActiveModel {
        ActiveModel {
            domain: "default".to_owned(),
            limits: Limits {
                text_body_bytes: text_bytes,
                media_bytes: 1024,
                sources_per_item: 1024,
            },
            policy: crate::policy::Policy::default(),
            covenant: crate::constraint::Covenant::default(),
        }
    }

    fn path(value: &str) -> Path {
        Path::try_from(value).unwrap()
    }

    fn version(value: u64) -> Version {
        Version::from(NonZeroU64::new(value).unwrap())
    }

    fn attribution() -> Attribution {
        Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "test".to_owned(),
            occurred_at: "2026-01-01T00:00:00Z".to_owned(),
            parent_tx: None,
        }
    }

    fn envelope(kind: MutationKind, payload: Payload, based_on: Option<Version>) -> Resolved {
        Resolved {
            kind,
            item_id: ItemId::try_from("item-1").unwrap(),
            path: path("notes/a.md"),
            expects: None,
            payload,
            based_on,
            attribution: attribution(),
        }
    }

    fn put(body: &str, based_on: Option<Version>) -> Resolved {
        envelope(
            MutationKind::TextPut,
            Payload::Text {
                body: body.to_owned(),
                derivation: None,
            },
            based_on,
        )
    }

    fn append(addition: &str) -> Resolved {
        envelope(
            MutationKind::TextAppend,
            Payload::TextAppend {
                addition: addition.to_owned(),
                derivation: None,
            },
            None,
        )
    }

    fn media(size: u64) -> Resolved {
        envelope(
            MutationKind::MediaPut,
            Payload::Media {
                media_type: "image/png".to_owned(),
                size,
                digest: Digest::try_from(format!("sha256:{}", "a".repeat(64)).as_str()).unwrap(),
                title: None,
            },
            None,
        )
    }

    /// These tests judge envelopes that are already read: reading a payload
    /// is the registry's business and has tests of its own.
    struct Batch {
        envelopes: Vec<Resolved>,
    }

    fn start(model: &ActiveModel, batch: &Batch) -> Session {
        let read = |envelope: &Resolved| {
            let kind = kinds::of(envelope.kind).unwrap();
            Ok((kind, Read::Item(envelope.clone())))
        };
        begin(model, batch.envelopes.iter().map(read).collect())
    }

    fn case(envelopes: Vec<Resolved>) -> Batch {
        Batch { envelopes }
    }

    fn item(version: Version, value: ItemValue) -> Supplied {
        Supplied::Item(Some(ItemView {
            item_id: ItemId::try_from("item-1").unwrap(),
            path: None,
            version,
            value,
        }))
    }

    fn media_value() -> ItemValue {
        ItemValue::Media {
            media_type: "image/png".to_owned(),
            size: 4,
            digest: Digest::try_from(format!("sha256:{}", "a".repeat(64)).as_str()).unwrap(),
            title: None,
        }
    }

    fn text(body: &str) -> ItemValue {
        ItemValue::Text {
            body: body.to_owned(),
            derivations: Vec::new(),
        }
    }

    /// Run the session the way a host does: take the first need, answer it,
    /// and return the verdict.
    fn finish(model: &ActiveModel, batch: &Batch, supplied: Supplied) -> Step {
        let mut session = start(model, batch);
        match session.step(Supplied::Missing) {
            Step::Need(_) => session.step(supplied),
            other @ Step::Done(_) => other,
        }
    }

    fn accept(step: Step) -> (Vec<AtomicOp>, Vec<engram_contract::Warning>) {
        match step {
            Step::Done(Verdict::Accept {
                effects, warnings, ..
            }) => (effects, warnings),
            other => panic!("expected accept, got {other:?}"),
        }
    }

    fn reject(step: Step) -> Vec<Violation> {
        match step {
            Step::Done(Verdict::Reject { violations }) => violations,
            other => panic!("expected reject, got {other:?}"),
        }
    }

    fn put_node(effects: &[AtomicOp]) -> &Node {
        match effects {
            [AtomicOp::PutNode(node)] => node,
            other => panic!("expected exactly one put, got {other:?}"),
        }
    }

    #[test]
    fn first_write_creates_version_one_without_a_declaration() {
        let (effects, warnings) = accept(finish(
            &model(1024),
            &case(vec![put("hello", None)]),
            Supplied::Item(None),
        ));
        let node = put_node(&effects);
        assert_eq!(node.version.get(), 1);
        assert_eq!(node.item_id.to_string(), "item-1");
        assert_eq!(
            node.value,
            NodeValue::Text {
                body: "hello".to_owned(),
                derivations: Vec::new(),
            }
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn the_first_step_is_a_need_for_the_path() {
        let mut session = start(&model(1024), &case(vec![put("hello", None)]));
        match session.step(Supplied::Missing) {
            Step::Need(needs) => match needs.as_slice() {
                [Need::ItemByPath { domain, path }] => {
                    assert_eq!(domain, "default");
                    assert_eq!(path.to_string(), "notes/a.md");
                }
                other => panic!("expected one need, got {other:?}"),
            },
            other @ Step::Done(_) => panic!("expected a need, got {other:?}"),
        }
    }

    #[test]
    fn empty_batch_accepts_with_no_effects() {
        let (effects, warnings) = accept(finish(&model(1024), &case(vec![]), Supplied::Missing));
        assert_eq!(effects, Vec::<AtomicOp>::new());
        assert!(warnings.is_empty());
    }

    #[test]
    fn blind_overwrite_keeps_item_id_and_bumps_version() {
        let (effects, _) = accept(finish(
            &model(1024),
            &case(vec![put("new", None)]),
            item(version(2), text("old")),
        ));
        let node = put_node(&effects);
        assert_eq!(node.version.get(), 3);
        assert_eq!(node.item_id.to_string(), "item-1");
        assert_eq!(
            node.value,
            NodeValue::Text {
                body: "new".to_owned(),
                derivations: Vec::new(),
            }
        );
    }

    #[test]
    fn stale_base_is_a_version_conflict_and_writes_nothing() {
        let violations = reject(finish(
            &model(1024),
            &case(vec![put("new", Some(version(1)))]),
            item(version(2), text("old")),
        ));
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].code, ErrorCode::VersionConflict);
    }

    #[test]
    fn matching_base_overwrites() {
        let (effects, _) = accept(finish(
            &model(1024),
            &case(vec![put("new", Some(version(2)))]),
            item(version(2), text("old")),
        ));
        assert_eq!(put_node(&effects).version.get(), 3);
    }

    #[test]
    fn append_keeps_the_old_body() {
        let (effects, _) = accept(finish(
            &model(1024),
            &case(vec![append(" world")]),
            item(version(1), text("hello")),
        ));
        let node = put_node(&effects);
        assert_eq!(
            node.value,
            NodeValue::Text {
                body: "hello world".to_owned(),
                derivations: Vec::new(),
            }
        );
        assert_eq!(node.version.get(), 2);
    }

    #[test]
    fn append_to_a_missing_path_is_not_found() {
        let violations = reject(finish(
            &model(1024),
            &case(vec![append("x")]),
            Supplied::Item(None),
        ));
        assert_eq!(violations[0].code, ErrorCode::NotFound);
    }

    #[test]
    fn append_to_a_media_path_is_wrong_kind() {
        let violations = reject(finish(
            &model(1024),
            &case(vec![append("x")]),
            item(version(1), media_value()),
        ));
        assert_eq!(violations[0].code, ErrorCode::WrongKind);
    }

    #[test]
    fn text_on_a_media_path_is_path_occupied() {
        let violations = reject(finish(
            &model(1024),
            &case(vec![put("x", None)]),
            item(version(1), media_value()),
        ));
        assert_eq!(violations[0].code, ErrorCode::PathOccupied);
    }

    #[test]
    fn media_on_a_text_path_is_path_occupied() {
        let violations = reject(finish(
            &model(1024),
            &case(vec![media(1)]),
            item(version(1), text("x")),
        ));
        assert_eq!(violations[0].code, ErrorCode::PathOccupied);
    }

    #[test]
    fn body_over_the_limit_is_refused_not_truncated() {
        let violations = reject(finish(
            &model(5),
            &case(vec![put("123456", None)]),
            Supplied::Item(None),
        ));
        assert_eq!(violations[0].code, ErrorCode::BodyTooLarge);
        assert!(violations[0].message.contains("6 bytes"));
    }

    #[test]
    fn append_past_the_limit_is_refused_not_truncated() {
        let violations = reject(finish(
            &model(8),
            &case(vec![append("defg")]),
            item(version(1), text("abcde")),
        ));
        assert_eq!(violations[0].code, ErrorCode::BodyTooLarge);
    }

    /// The limits are inclusive: exactly at the limit is accepted. Making
    /// either comparison strict turns this red.
    #[test]
    fn exactly_at_the_limit_is_accepted() {
        let (effects, _) = accept(finish(
            &model(5),
            &case(vec![put("12345", None)]),
            Supplied::Item(None),
        ));
        assert_eq!(effects.len(), 1);
        let (effects, _) = accept(finish(
            &model(1024),
            &case(vec![media(1024)]),
            Supplied::Item(None),
        ));
        assert_eq!(effects.len(), 1);
    }

    #[test]
    fn media_over_the_limit_is_media_too_large() {
        let violations = reject(finish(
            &model(1024),
            &case(vec![media(2048)]),
            Supplied::Item(None),
        ));
        assert_eq!(violations[0].code, ErrorCode::MediaTooLarge);
    }

    #[test]
    fn two_envelopes_on_one_path_share_a_single_need() {
        let case = case(vec![put("a", None), append("b")]);
        let mut session = start(&model(1024), &case);
        let _ = session.step(Supplied::Missing);
        let (effects, _) = accept(session.step(Supplied::Item(None)));
        assert_eq!(effects.len(), 2);
        assert_eq!(
            put_node(&effects[1..]).value,
            NodeValue::Text {
                body: "ab".to_owned(),
                derivations: Vec::new(),
            }
        );
    }

    #[test]
    fn a_reject_in_one_envelope_rejects_the_whole_batch() {
        // The first body ("a") is within the limit; the reject must come
        // from the second envelope's oversized body.
        let mut second = put("12345", None);
        second.path = path("notes/b.md");
        let case = case(vec![put("a", None), second]);
        let mut session = start(&model(4), &case);
        let _ = session.step(Supplied::Missing);
        let _ = session.step(Supplied::Item(None));
        let violations = reject(session.step(Supplied::Item(None)));
        assert_eq!(violations[0].code, ErrorCode::BodyTooLarge);
    }

    #[test]
    fn the_same_inputs_produce_the_same_effects() {
        let run = || {
            accept(finish(
                &model(1024),
                &case(vec![put("hello", None)]),
                Supplied::Item(None),
            ))
            .0
        };
        assert_eq!(run(), run());
    }
}
