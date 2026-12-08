//! The session that turns a batch into a verdict.
//!
//! A session asks the host for the current view of each path it has not yet
//! seen, decides each envelope against a model, and returns one verdict for
//! the whole batch: every accepted effect or every named violation.
//!
//! The session keeps one view per path: the host's answer first, then what
//! this batch's own effects left there. A path a delete or a move vacated is
//! known to be empty, so a later envelope in the batch sees it free.

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Path, Version};

use crate::{
    ActiveModel, AtomicOp, Batch, Envelope, ItemValue, ItemView, MutationKind, Need, Node,
    NodeValue, Payload, Settled, Step, Supplied, Verdict, Violation,
};

/// Open a decision session over a batch.
pub fn start(model: &ActiveModel, batch: &Batch) -> Session {
    Session {
        model: model.clone(),
        envelopes: batch.envelopes.clone(),
        index: 0,
        awaiting: None,
        views: BTreeMap::new(),
        effects: Vec::new(),
        settled: Vec::new(),
        violations: Vec::new(),
    }
}

#[derive(Debug)]
pub struct Session {
    model: ActiveModel,
    envelopes: Vec<Envelope>,
    /// Next envelope that still needs a decision.
    index: usize,
    /// The path whose view the host has been asked for, if any.
    awaiting: Option<Path>,
    /// What each known path holds now; `None` is an empty path.
    views: BTreeMap<Path, Option<ItemView>>,
    effects: Vec<AtomicOp>,
    settled: Vec<Settled>,
    violations: Vec<Violation>,
}

/// What one admissible envelope comes to.
enum Settles {
    /// Write a whole node. A move also vacates the path it left.
    Put { node: Node, vacates: Option<Path> },
    Delete {
        item_id: ItemId,
        path: Path,
        version: Version,
    },
    /// The requested state already holds.
    Unchanged { item_id: ItemId, version: Version },
}

/// Deciding an envelope either settles, is refused, or first needs the view
/// of one more path.
type Attempt = Result<Result<Settles, Violation>, Path>;

impl Session {
    /// Advance the session. Returns one more need, or the final verdict.
    pub fn step(&mut self, supplied: Supplied) -> Step {
        if let Some(path) = self.awaiting.take() {
            match supplied {
                Supplied::Item(view) => {
                    self.views.insert(path, view);
                }
                Supplied::Missing => {
                    self.violations.push(Violation {
                        code: ErrorCode::Internal,
                        path: self.envelopes[self.index].path.clone(),
                        message: "the host could not supply the current item".to_owned(),
                    });
                    self.index += 1;
                }
            }
        }
        self.advance()
    }

    fn advance(&mut self) -> Step {
        while self.index < self.envelopes.len() {
            match self.attempt(&self.envelopes[self.index]) {
                Err(path) => {
                    self.awaiting = Some(path.clone());
                    return Step::Need(vec![Need::ItemByPath {
                        domain: self.model.domain.clone(),
                        path,
                    }]);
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
            })
        } else {
            Step::Done(Verdict::Reject {
                violations: std::mem::take(&mut self.violations),
            })
        }
    }

    /// The view of a path, or the path itself when the host must be asked.
    fn known(&self, path: &Path) -> Result<Option<&ItemView>, Path> {
        match self.views.get(path) {
            Some(view) => Ok(view.as_ref()),
            None => Err(path.clone()),
        }
    }

    fn attempt(&self, envelope: &Envelope) -> Attempt {
        let current = self.known(&envelope.path)?;
        Ok(match (envelope.kind, &envelope.payload) {
            (MutationKind::ItemDelete, Payload::Delete) => {
                let Some(view) = current else {
                    return Ok(Err(violation(
                        envelope,
                        ErrorCode::NotFound,
                        "the path holds no item",
                    )));
                };
                check_base(envelope, &view.version).map(|()| Settles::Delete {
                    item_id: view.item_id.clone(),
                    path: envelope.path.clone(),
                    version: bump(&view.version),
                })
            }
            (MutationKind::ItemMove, Payload::Move { to }) => {
                // The order of refusals is fixed: source, base, target.
                let Some(view) = current else {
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
                if self.known(to)?.is_some() {
                    return Ok(Err(violation(
                        envelope,
                        ErrorCode::PathOccupied,
                        format!(
                            "the target path {} holds another item",
                            String::from(to.clone())
                        ),
                    )));
                }
                Ok(Settles::Put {
                    node: Node {
                        item_id: view.item_id.clone(),
                        path: to.clone(),
                        value: node_value(&view.value),
                        version: bump(&view.version),
                    },
                    vacates: Some(envelope.path.clone()),
                })
            }
            _ => decide_one(&self.model, envelope, current.cloned()).map(|node| Settles::Put {
                node,
                vacates: None,
            }),
        })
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
        }
    }
}

fn node_value(value: &ItemValue) -> NodeValue {
    match value {
        ItemValue::Text { body } => NodeValue::Text { body: body.clone() },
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
        NodeValue::Text { body } => ItemValue::Text { body: body.clone() },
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

fn violation(envelope: &Envelope, code: ErrorCode, message: impl Into<String>) -> Violation {
    Violation {
        code,
        path: envelope.path.clone(),
        message: message.into(),
    }
}

fn bump(version: &Version) -> Version {
    Version::from(NonZeroU64::new(version.get() + 1).expect("versions do not overflow"))
}

/// A body over the declared limit is refused by name, never truncated.
fn within_limit(
    model: &ActiveModel,
    envelope: &Envelope,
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
pub fn decide_one(
    model: &ActiveModel,
    envelope: &Envelope,
    current: Option<ItemView>,
) -> Result<Node, Violation> {
    match (&envelope.kind, &envelope.payload, current) {
        (MutationKind::TextPut, Payload::Text { body }, None) => {
            within_limit(model, envelope, body, "body is")?;
            Ok(Node {
                item_id: envelope.item_id.clone(),
                path: envelope.path.clone(),
                value: NodeValue::Text { body: body.clone() },
                version: Version::from(NonZeroU64::MIN),
            })
        }
        (MutationKind::TextPut, Payload::Text { body }, Some(view)) => match view.value {
            ItemValue::Media { .. } => Err(violation(
                envelope,
                ErrorCode::PathOccupied,
                "the path holds media",
            )),
            ItemValue::Text { .. } => {
                check_base(envelope, &view.version)?;
                within_limit(model, envelope, body, "body is")?;
                Ok(Node {
                    item_id: view.item_id.clone(),
                    path: envelope.path.clone(),
                    value: NodeValue::Text { body: body.clone() },
                    version: bump(&view.version),
                })
            }
        },
        (MutationKind::TextAppend, Payload::TextAppend { addition: _ }, None) => Err(violation(
            envelope,
            ErrorCode::NotFound,
            "the path does not exist",
        )),
        (MutationKind::TextAppend, Payload::TextAppend { addition }, Some(view)) => {
            match view.value {
                ItemValue::Media { .. } => Err(violation(
                    envelope,
                    ErrorCode::WrongKind,
                    "the path holds media, not text",
                )),
                ItemValue::Text { body } => {
                    let appended = format!("{body}{addition}");
                    within_limit(model, envelope, &appended, "the appended body would be")?;
                    Ok(Node {
                        item_id: view.item_id.clone(),
                        path: envelope.path.clone(),
                        value: NodeValue::Text { body: appended },
                        version: bump(&view.version),
                    })
                }
            }
        }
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
        _ => {
            let item_id = String::from(envelope.item_id.clone());
            Err(violation(
                envelope,
                ErrorCode::Internal,
                format!("payload does not match mutation kind for item {item_id}"),
            ))
        }
    }
}

/// Place a media value on the envelope's path: a first version where the path
/// is free, the next version over media, a refusal over text.
fn put_media(
    envelope: &Envelope,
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

fn check_base(envelope: &Envelope, current: &Version) -> Result<(), Violation> {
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

    fn envelope(kind: MutationKind, payload: Payload, based_on: Option<Version>) -> Envelope {
        Envelope {
            kind,
            item_id: ItemId::try_from("item-1").unwrap(),
            path: path("notes/a.md"),
            payload,
            based_on,
            attribution: attribution(),
        }
    }

    fn put(body: &str, based_on: Option<Version>) -> Envelope {
        envelope(
            MutationKind::TextPut,
            Payload::Text {
                body: body.to_owned(),
            },
            based_on,
        )
    }

    fn append(addition: &str) -> Envelope {
        envelope(
            MutationKind::TextAppend,
            Payload::TextAppend {
                addition: addition.to_owned(),
            },
            None,
        )
    }

    fn media(size: u64) -> Envelope {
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

    fn case(envelopes: Vec<Envelope>) -> Batch {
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
                body: "hello".to_owned()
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
                body: "new".to_owned()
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
                body: "hello world".to_owned()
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
                body: "ab".to_owned()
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
