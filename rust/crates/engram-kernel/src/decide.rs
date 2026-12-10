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

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Path, Version};

use crate::kinds::{self, Kind, Read};
use crate::schema::{Change, declare};
use crate::{
    ActiveModel, AtomicOp, Batch, ByteSpan, Citation, CitationClaim, Derivation, DerivationClaim,
    ItemValue, ItemView, MutationKind, Need, Node, NodeValue, Payload, RangeUnit, Resolved, Schema,
    Settled, SourceRange, Step, Supplied, TypeDecl, TypeStanding, Verdict, Violation,
};

/// Open a decision session over a batch.
pub fn start(model: &ActiveModel, batch: &Batch) -> Session {
    begin(model, batch.envelopes.iter().map(kinds::resolve).collect())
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
        schema: None,
        effects: Vec::new(),
        settled: Vec::new(),
        declared: Vec::new(),
        violations: Vec::new(),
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
    /// The domain's types: the host's answer first, then what this batch's
    /// own declarations made of it.
    schema: Option<Schema>,
    effects: Vec<AtomicOp>,
    settled: Vec<Settled>,
    declared: Vec<TypeStanding>,
    violations: Vec<Violation>,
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
}

/// What the session waits on the host for.
#[derive(Clone, Debug)]
pub(crate) enum Wanted {
    Path(Path),
    Version(ItemId, Version),
    Schema,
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
        }
    }
}

/// Deciding an envelope either settles, is refused, or first needs one
/// more answer from the host.
pub(crate) type Attempt = Result<Result<Settles, Violation>, Wanted>;

impl Session {
    /// Advance the session. Returns one more need, or the final verdict.
    pub fn step(&mut self, supplied: Supplied) -> Step {
        if let Some(wanted) = self.awaiting.take() {
            let refusal = match (supplied, wanted) {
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
                (Supplied::Missing, _)
                | (Supplied::Item(_), Wanted::Schema)
                | (Supplied::Schema(_), Wanted::Path(_) | Wanted::Version(..)) => Some((
                    ErrorCode::Internal,
                    "the host could not supply what this write depends on".to_owned(),
                )),
                (Supplied::Unreadable(reason), _) => Some((
                    ErrorCode::Maintenance,
                    format!("the store could not read what this write depends on: {reason}"),
                )),
            };
            if let Some((code, message)) = refusal {
                let path = match &self.envelopes[self.index] {
                    Ok((_, Read::Item(envelope))) => Some(envelope.path.clone()),
                    Ok((_, Read::Type(_))) => None,
                    Err(refused) => refused.path.clone(),
                };
                self.violations.push(Violation {
                    code,
                    path,
                    message,
                    details: Vec::new(),
                });
                self.index += 1;
            }
        }
        self.advance()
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
                Ok(Err(violation)) => self.violations.push(violation),
            }
            self.index += 1;
        }
        if self.violations.is_empty() {
            Step::Done(Verdict::Accept {
                effects: std::mem::take(&mut self.effects),
                warnings: Vec::new(),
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
    fn committed(&self, item_id: &ItemId, version: &Version) -> Result<Option<&ItemView>, Wanted> {
        match self.cited.get(&(item_id.clone(), version.get())) {
            Some(view) => Ok(view.as_ref()),
            None => Err(Wanted::Version(item_id.clone(), version.clone())),
        }
    }

    /// Check each citation of a claim against committed state, in request
    /// order: first that the version has a value, then that its range lies
    /// in it. The first failure is the answer.
    fn ground(
        &self,
        envelope: &Resolved,
        claim: &DerivationClaim,
    ) -> Result<Result<(), Violation>, Wanted> {
        for source in &claim.sources {
            let Some(view) = self.committed(&source.item_id, &source.version)? else {
                return Ok(Err(violation(
                    envelope,
                    ErrorCode::SourceNotFound,
                    format!(
                        "item {} has no value at version {}",
                        String::from(source.item_id.clone()),
                        source.version.get()
                    ),
                )));
            };
            if !within_source(source.range, &view.value) {
                return Ok(Err(violation(
                    envelope,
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

    fn settle(&mut self, settles: Settles) {
        match settles {
            Settles::Put { node, vacates } => {
                if let Some(left) = vacates {
                    self.views.insert(left, None);
                }
                self.views.insert(
                    node.path.clone(),
                    Some(ItemView {
                        item_id: node.item_id.clone(),
                        version: node.version.clone(),
                        value: item_value(&node.value),
                    }),
                );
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
            } => {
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
            Settles::Standing(decl) => {
                let schema_version = self.schema.as_ref().map_or(0, |schema| schema.version);
                self.declared.push(TypeStanding {
                    decl,
                    schema_version,
                });
            }
        }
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
    Ok(match declare(schema, asked) {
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
            code: refused.code,
            path: None,
            message: refused.message,
            details: refused.details,
        }),
    })
}

/// A kind was handed an envelope read as another kind's. The registry pairs
/// each entry with its own reading, so this is a defect, not a request.
fn misread() -> Violation {
    Violation {
        code: ErrorCode::Internal,
        path: None,
        message: "an envelope was read as another kind's".to_owned(),
        details: Vec::new(),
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
    Ok(
        check_base(envelope, &view.version).map(|()| Settles::Delete {
            item_id: view.item_id.clone(),
            path: envelope.path.clone(),
            version: bump(&view.version),
        }),
    )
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
    if let Err(conflict) = check_base(envelope, &view.version) {
        return Ok(Err(conflict));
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
    let node = match decide_one(&session.model, envelope, current.cloned()) {
        Ok(node) => node,
        Err(refused) => return Ok(Err(refused)),
    };
    if let Some(claim) = claim_of(&envelope.payload)
        && let Err(refused) = session.ground(envelope, claim)?
    {
        return Ok(Err(refused));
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
        Payload::Media { .. } | Payload::Move { .. } | Payload::Delete => None,
    }
}

/// Whether a citation's range lies in the cited value. Text is addressed
/// only in bytes, on character boundaries; media in any unit, and only a
/// byte range is checked against its size, since media is not decoded.
fn within_source(range: Option<SourceRange>, value: &ItemValue) -> bool {
    let Some(range) = range else {
        return true;
    };
    match (value, range.unit()) {
        (ItemValue::Text { body, .. }, RangeUnit::Bytes) => range.span().slice(body).is_some(),
        (ItemValue::Text { .. }, RangeUnit::Ms | RangeUnit::Pages) => false,
        (ItemValue::Media { size, .. }, RangeUnit::Bytes) => range.end() < *size,
        (ItemValue::Media { .. }, RangeUnit::Ms | RangeUnit::Pages) => true,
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
    match value {
        ItemValue::Text { body, derivations } => NodeValue::Text {
            body: body.clone(),
            derivations: derivations.clone(),
        },
        ItemValue::Media {
            media_type,
            size,
            digest,
            title,
        } => NodeValue::Media {
            media_type: media_type.clone(),
            size: *size,
            digest: digest.clone(),
            title: title.clone(),
        },
    }
}

fn item_value(value: &NodeValue) -> ItemValue {
    match value {
        NodeValue::Text { body, derivations } => ItemValue::Text {
            body: body.clone(),
            derivations: derivations.clone(),
        },
        NodeValue::Media {
            media_type,
            size,
            digest,
            title,
        } => ItemValue::Media {
            media_type: media_type.clone(),
            size: *size,
            digest: digest.clone(),
            title: title.clone(),
        },
    }
}

fn violation(envelope: &Resolved, code: ErrorCode, message: impl Into<String>) -> Violation {
    Violation {
        code,
        path: Some(envelope.path.clone()),
        message: message.into(),
        details: Vec::new(),
    }
}

fn bump(version: &Version) -> Version {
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
        None => (envelope.item_id.clone(), Version::from(NonZeroU64::MIN)),
        Some(view) => match view.value {
            ItemValue::Media { .. } => {
                return Err(violation(
                    envelope,
                    ErrorCode::PathOccupied,
                    "the path holds media",
                ));
            }
            ItemValue::Text { .. } => {
                check_base(envelope, &view.version)?;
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
            ItemValue::Media { .. } => {
                check_base(envelope, &view.version)?;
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

fn check_base(envelope: &Resolved, current: &Version) -> Result<(), Violation> {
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
    use crate::{
        Attribution, History, ItemValue, Limits, MutationKind, Payload, Policy, Supplied, Verdict,
    };

    fn model(text_bytes: u64) -> ActiveModel {
        ActiveModel {
            domain: "default".to_owned(),
            limits: Limits {
                text_body_bytes: text_bytes,
                media_bytes: 1024,
                sources_per_item: 1024,
            },
            policy: Policy {
                text_history: History::Versioned,
                media_bytes_immutable: true,
            },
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
