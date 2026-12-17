//! The kernel's judgment of a range edit, row by row of its totalization
//! table, and against the reference model's histories.
//!
//! Property guarded: an edit is read against the version it names, placed
//! on the current one, and either lands whole or leaves the item as it
//! was, with the one reason the table gives first. What the item keeps of
//! its provenance follows the change: a part nobody touched moves, a part
//! that is gone takes its record with it.
//!
//! The host here is a small world of texts that answers the kernel's needs
//! from what it holds. Removing the conflict check, the unchanged check or
//! the carrying of provenance in the handler turns cases here red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use engram_contract::{Digest, ErrorCode, ItemId, Path, Version};
use engram_kernel::decide::start;
use engram_kernel::edit::{Edit, Hunk, Span, Step as Changed, trim};
use engram_kernel::{
    ActiveModel, AtomicOp, Attribution, Batch, ByteSpan, Citation, Derivation, Envelope, ItemValue,
    ItemView, Limits, Need, Settled, Step, Supplied, Target, Verdict, Violation,
};
use serde_json::{Value, json};

const VECTORS: &str = include_str!("fixtures/range_edit_vectors.json");

fn id(value: &str) -> ItemId {
    ItemId::try_from(value).unwrap()
}

fn version(value: u64) -> Version {
    Version::from(NonZeroU64::new(value).unwrap())
}

fn path(value: &str) -> Path {
    Path::try_from(value).unwrap()
}

fn attribution() -> Attribution {
    Attribution {
        initiated_by: "agent-a".to_owned(),
        intent: "test".to_owned(),
        occurred_at: "unix:1".to_owned(),
        parent_tx: None,
    }
}

/// An edit of `item` written against `based_on`; `edits` is the request's
/// list as a payload carries it.
fn edit(item: &str, based_on: u64, edits: Value) -> Envelope {
    let mut payload = json!({"form": "text_edit"});
    payload["edits"] = edits;
    Envelope {
        kind: "text_edit".to_owned(),
        target: Target::Item { item_id: id(item) },
        payload,
        based_on: Some(version(based_on)),
        attribution: attribution(),
    }
}

fn replace(old_text: &str, new_text: &str) -> Value {
    json!({"old_text": old_text, "new_text": new_text})
}

fn range(start: u64, end: u64, new_text: &str) -> Value {
    json!({"range": {"start": start, "end": end}, "new_text": new_text})
}

fn before(at: u64, new_text: &str) -> Value {
    json!({"before": at, "new_text": new_text})
}

fn put(at: &str, body: &str, based_on: Option<u64>) -> Envelope {
    Envelope {
        kind: "text_put".to_owned(),
        target: Target::Path {
            path: path(at),
            item_id: id("minted"),
        },
        payload: json!({"form": "text", "body": body}),
        based_on: based_on.map(version),
        attribution: attribution(),
    }
}

fn append(at: &str, addition: &str) -> Envelope {
    Envelope {
        kind: "text_append".to_owned(),
        target: Target::Path {
            path: path(at),
            item_id: id("minted"),
        },
        payload: json!({"form": "text_append", "addition": addition}),
        based_on: None,
        attribution: attribution(),
    }
}

fn claim(mut envelope: Envelope, sources: Value) -> Envelope {
    let mut derivation = json!({"kind": "summary", "processor": "agent-a"});
    derivation["sources"] = sources;
    envelope.payload["derivation"] = derivation;
    envelope
}

/// One text as the host holds it: every version's body, what each version
/// after the first changed, and the provenance of the current one.
#[derive(Clone)]
struct Text {
    path: String,
    bodies: Vec<String>,
    changed: Vec<Changed>,
    derivations: Vec<Derivation>,
    deleted: bool,
}

/// What the host holds: texts by identifier, and a few things that are not
/// texts.
#[derive(Clone)]
struct World {
    texts: BTreeMap<String, Text>,
    limits: Limits,
    /// How many versions back the host keeps what each changed.
    window: Option<u64>,
    /// A version whose value the host cannot read.
    unreadable: Option<(String, u64)>,
}

impl World {
    fn new() -> Self {
        Self {
            texts: BTreeMap::new(),
            limits: Limits {
                text_body_bytes: 1024,
                media_bytes: 1024,
                sources_per_item: 3,
            },
            window: None,
            unreadable: None,
        }
    }

    fn with(mut self, item: &str, at: &str, body: &str) -> Self {
        self.texts.insert(
            item.to_owned(),
            Text {
                path: at.to_owned(),
                bodies: vec![body.to_owned()],
                changed: Vec::new(),
                derivations: Vec::new(),
                deleted: false,
            },
        );
        self
    }

    fn model(&self) -> ActiveModel {
        ActiveModel {
            domain: "default".to_owned(),
            limits: self.limits.clone(),
            policy: engram_kernel::policy::Policy::default(),
            covenant: engram_kernel::constraint::Covenant::default(),
        }
    }

    fn text(&self, item: &str) -> &Text {
        &self.texts[item]
    }

    fn body(&self, item: &str) -> &str {
        self.text(item).bodies.last().unwrap()
    }

    fn latest(&self, item: &str) -> u64 {
        u64::try_from(self.text(item).bodies.len()).unwrap()
    }

    fn view(&self, item: &str, at: u64) -> Option<ItemView> {
        let text = self.texts.get(item)?;
        let body = text.bodies.get(usize::try_from(at).ok()?.checked_sub(1)?)?;
        let current = at == u64::try_from(text.bodies.len()).unwrap();
        Some(ItemView {
            item_id: id(item),
            path: Some(path(&text.path)),
            version: version(at),
            value: ItemValue::Text {
                body: body.clone(),
                derivations: if current {
                    text.derivations.clone()
                } else {
                    Vec::new()
                },
            },
        })
    }

    fn current(&self, item: &str) -> Option<ItemView> {
        let text = self.texts.get(item).filter(|text| !text.deleted)?;
        self.view(item, u64::try_from(text.bodies.len()).unwrap())
    }

    fn supply(&self, need: &Need) -> Supplied {
        match need {
            Need::ItemById { item_id } if item_id.as_str() == "media-1" => {
                Supplied::Item(Some(ItemView {
                    item_id: item_id.clone(),
                    path: Some(path("media/a.bin")),
                    version: version(1),
                    value: ItemValue::Media {
                        media_type: "image/png".to_owned(),
                        size: 4,
                        digest: Digest::try_from(format!("sha256:{}", "a".repeat(64)).as_str())
                            .unwrap(),
                        title: None,
                    },
                }))
            }
            Need::ItemById { item_id } => Supplied::Item(self.current(item_id.as_str())),
            Need::ItemVersion { item_id, version } => {
                if self.unreadable == Some((item_id.to_string(), version.get())) {
                    return Supplied::Unreadable("the log has no record there".to_owned());
                }
                Supplied::Item(self.view(item_id.as_str(), version.get()))
            }
            Need::Steps { item_id, after } => {
                let text = &self.texts[item_id.as_str()];
                let latest = u64::try_from(text.bodies.len()).unwrap();
                let kept = self
                    .window
                    .is_none_or(|window| latest.saturating_sub(after.get()) <= window);
                Supplied::Steps(kept.then(|| {
                    text.changed
                        .iter()
                        .filter(|step| step.version > after.get())
                        .cloned()
                        .collect()
                }))
            }
            Need::ItemByPath { path: at, .. } => Supplied::Item(
                self.texts
                    .iter()
                    .find(|(_, text)| text.path == at.as_str() && !text.deleted)
                    .and_then(|(item, _)| self.current(item)),
            ),
            // Nothing here was erased: an item nobody has is simply not
            // there.
            Need::Erased { .. } => Supplied::Erased(None),
            other => panic!("these tests answer no {other:?}"),
        }
    }

    fn judge(&self, envelopes: Vec<Envelope>) -> Verdict {
        let mut session = start(&self.model(), &Batch { envelopes });
        let mut step = session.step(Supplied::Missing);
        loop {
            match step {
                Step::Need(needs) => step = session.step(self.supply(&needs[0])),
                Step::Done(verdict) => return verdict,
            }
        }
    }

    /// Judge a batch and, when it is accepted, take its effects in.
    fn accept(&mut self, envelopes: Vec<Envelope>) -> (Vec<AtomicOp>, Vec<Settled>) {
        match self.judge(envelopes) {
            Verdict::Accept {
                effects, settled, ..
            } => {
                for effect in &effects {
                    self.take(effect);
                }
                (effects, settled)
            }
            Verdict::Reject { violations } => panic!("expected accept, got {violations:?}"),
        }
    }

    fn take(&mut self, effect: &AtomicOp) {
        match effect {
            AtomicOp::EditText {
                item_id,
                version,
                placed,
                body,
                derivations,
                ..
            } => {
                let text = self.texts.get_mut(item_id.as_str()).unwrap();
                assert_eq!(
                    version.get(),
                    u64::try_from(text.bodies.len()).unwrap() + 1,
                    "an edit makes the version after the latest"
                );
                text.changed.push(Changed {
                    version: version.get(),
                    hunks: placed
                        .iter()
                        .map(|edit| Hunk {
                            start: edit.span.start,
                            old: edit.span.end - edit.span.start,
                            new: u64::try_from(edit.text.len()).unwrap(),
                        })
                        .collect(),
                });
                text.bodies.push(body.clone());
                text.derivations.clone_from(derivations);
            }
            AtomicOp::PutNode(node) => {
                let ItemValue::Text { body, derivations } = &node.value else {
                    panic!("these tests write no media");
                };
                let text = self.texts.get_mut(node.item_id.as_str()).unwrap();
                let hunks = trim(text.bodies.last().unwrap(), body)
                    .map(|between| Hunk {
                        start: between.span.start,
                        old: between.span.end - between.span.start,
                        new: u64::try_from(between.text.len()).unwrap(),
                    })
                    .into_iter()
                    .collect();
                text.changed.push(Changed {
                    version: node.version.get(),
                    hunks,
                });
                text.bodies.push(body.clone());
                text.derivations.clone_from(derivations);
            }
            other => panic!("these tests expect no {other:?}"),
        }
    }

    fn refused(&self, envelopes: Vec<Envelope>) -> Violation {
        match self.judge(envelopes) {
            Verdict::Reject { mut violations } => {
                assert_eq!(violations.len(), 1, "{violations:?}");
                violations.remove(0)
            }
            Verdict::Accept { effects, .. } => panic!("expected a refusal, got {effects:?}"),
        }
    }
}

fn detail<'a>(violation: &'a Violation, key: &str) -> &'a str {
    &violation
        .details
        .iter()
        .find(|(name, _)| name == key)
        .unwrap_or_else(|| panic!("no detail `{key}` in {violation:?}"))
        .1
}

fn span(start: u64, end: u64) -> Span {
    Span { start, end }
}

/// "one two three" at notes/a.md, as item t.
fn notes() -> World {
    World::new().with("t", "notes/a.md", "one two three")
}

// --- the table, row by row ---------------------------------------------------------

#[test]
fn an_identifier_nobody_has_is_not_found() {
    let world = notes();
    let refused = world.refused(vec![edit("nobody", 1, json!([before(0, "x")]))]);
    assert_eq!(refused.code, ErrorCode::NotFound);
    assert!(
        refused.path.is_none(),
        "an unknown identifier has no path to give away"
    );
}

#[test]
fn a_media_item_has_no_parts_to_edit() {
    let world = notes();
    let refused = world.refused(vec![edit("media-1", 1, json!([before(0, "x")]))]);
    assert_eq!(refused.code, ErrorCode::WrongKind);
}

#[test]
fn a_deleted_item_is_not_found_and_the_reason_says_it_was_deleted() {
    let mut world = notes();
    world.texts.get_mut("t").unwrap().deleted = true;
    let refused = world.refused(vec![edit("t", 1, json!([before(0, "x")]))]);
    assert_eq!(refused.code, ErrorCode::NotFound);
    assert!(refused.message.contains("deleted"), "{}", refused.message);
    let never = world.refused(vec![edit("nobody", 1, json!([before(0, "x")]))]);
    assert!(!never.message.contains("deleted"), "{}", never.message);
}

#[test]
fn a_base_version_past_the_latest_is_not_found() {
    let world = notes();
    let refused = world.refused(vec![edit("t", 2, json!([before(0, "x")]))]);
    assert_eq!(refused.code, ErrorCode::NotFound);
    assert!(
        refused.message.contains("latest is 1"),
        "{}",
        refused.message
    );
    assert_eq!(refused.path, Some(path("notes/a.md")));
}

#[test]
fn an_edit_without_a_base_version_has_no_coordinates() {
    let world = notes();
    let mut without = edit("t", 1, json!([before(0, "x")]));
    without.based_on = None;
    assert_eq!(world.refused(vec![without]).code, ErrorCode::InvalidRequest);
}

#[test]
fn a_base_the_host_keeps_no_changes_back_to_is_too_old_and_says_the_current_version() {
    let mut world = notes();
    for word in ["1", "2", "3"] {
        world.accept(vec![append("notes/a.md", word)]);
    }
    world.window = Some(2);
    let refused = world.refused(vec![edit("t", 1, json!([before(0, "x")]))]);
    assert_eq!(refused.code, ErrorCode::BaseTooOld);
    assert_eq!(detail(&refused, "current_version"), "4");
    // Two versions back is still inside the window.
    world.accept(vec![edit("t", 2, json!([before(0, "x")]))]);
    assert_eq!(world.body("t"), "xone two three123");
}

#[test]
fn a_base_version_the_store_cannot_read_is_a_maintenance_refusal() {
    let mut world = notes();
    world.accept(vec![append("notes/a.md", "!")]);
    world.unreadable = Some(("t".to_owned(), 1));
    let refused = world.refused(vec![edit("t", 1, json!([before(0, "x")]))]);
    assert_eq!(refused.code, ErrorCode::Maintenance);
}

#[test]
fn text_to_replace_occurs_exactly_once_or_the_edit_is_refused_by_name() {
    let world = World::new().with("t", "a.md", "aaa bbb aaa");
    let none = world.refused(vec![edit(
        "t",
        1,
        json!([replace("bbb", "B"), replace("ccc", "C")]),
    )]);
    assert_eq!(none.code, ErrorCode::TextNotFound);
    assert_eq!(detail(&none, "edit"), "1");

    let twice = world.refused(vec![edit("t", 1, json!([replace("aaa", "A")]))]);
    assert_eq!(twice.code, ErrorCode::TextAmbiguous);
    assert_eq!(
        (detail(&twice, "edit"), detail(&twice, "occurrences")),
        ("0", "2")
    );
    // Occurrences that overlap are occurrences: `aa` is in `aaa` twice.
    let overlapping = world.refused(vec![edit("t", 1, json!([replace("aa", "A")]))]);
    assert_eq!(detail(&overlapping, "occurrences"), "4");
    // The text is looked for in the base version, not in the current one.
    let mut later = world;
    later.accept(vec![edit("t", 1, json!([before(11, " bbb")]))]);
    later.accept(vec![edit("t", 1, json!([replace("bbb", "B")]))]);
    assert_eq!(later.body("t"), "aaa B aaa bbb");
}

#[test]
fn edits_lie_inside_the_base_on_boundaries_and_apart() {
    let world = World::new().with("t", "a.md", "aé中b");
    for (label, edits) in [
        ("past the end", json!([range(0, 7, "x")])),
        ("an insert past the end", json!([before(8, "x")])),
        ("a reversed range", json!([range(3, 2, "x")])),
        ("inside a character", json!([range(1, 1, "x")])),
        ("an insert inside a character", json!([before(2, "x")])),
        ("overlapping", json!([range(0, 2, "x"), range(1, 5, "y")])),
        (
            "overlapping, given the other way round",
            json!([range(1, 5, "y"), range(0, 2, "x")]),
        ),
        (
            "two inserts at one point",
            json!([before(3, "x"), before(3, "y")]),
        ),
    ] {
        let refused = world.refused(vec![edit("t", 1, edits)]);
        assert_eq!(refused.code, ErrorCode::RangeInvalid, "{label}");
    }
    // The last byte and the end of the body are inside.
    let mut edge = world;
    edge.accept(vec![edit(
        "t",
        1,
        json!([range(6, 6, "B"), before(7, "!")]),
    )]);
    assert_eq!(edge.body("t"), "aé中B!");
}

#[test]
fn a_version_that_touched_a_named_part_refuses_the_whole_edit() {
    let mut world = notes();
    world.accept(vec![edit("t", 1, json!([replace("two", "2")]))]);
    world.accept(vec![append("notes/a.md", "!")]);
    // Given out of body order: the conflict names the request's own index.
    let refused = world.refused(vec![edit(
        "t",
        1,
        json!([replace("three", "3"), before(5, "x"), replace("one", "1")]),
    )]);
    assert_eq!(refused.code, ErrorCode::EditConflict);
    assert_eq!(
        (detail(&refused, "edit"), detail(&refused, "by_version")),
        ("1", "2")
    );
    assert_eq!(
        world.body("t"),
        "one 2 three!",
        "nothing of a refused edit is applied"
    );
    assert_eq!(world.latest("t"), 3);
}

#[test]
fn an_edit_whose_text_is_already_there_changes_nothing() {
    let mut world = notes();
    world.accept(vec![edit("t", 1, json!([replace("two", "2")]))]);
    let (effects, settled) = world.accept(vec![edit(
        "t",
        2,
        json!([replace("2", "2"), range(0, 2, "one")]),
    )]);
    assert!(effects.is_empty(), "{effects:?}");
    assert_eq!(
        settled,
        [Settled {
            item_id: id("t"),
            version: version(2)
        }]
    );
    assert_eq!(world.latest("t"), 2);
}

#[test]
fn an_edit_that_would_leave_too_large_a_body_is_refused() {
    let mut world = notes();
    world.limits.text_body_bytes = 16;
    let refused = world.refused(vec![edit("t", 1, json!([before(13, "!!!!")]))]);
    assert_eq!(refused.code, ErrorCode::BodyTooLarge);
    world.accept(vec![edit("t", 1, json!([before(13, "!!!")]))]);
    assert_eq!(world.body("t").len(), 16);
}

/// The three ways of naming a part, in one request and out of body order:
/// one version, the body both asked for, and where each replacement landed
/// in the order the request gave them.
#[test]
fn an_accepted_edit_is_one_version_and_says_where_each_replacement_landed() {
    let mut world = notes();
    let (effects, settled) = world.accept(vec![edit(
        "t",
        1,
        json!([
            replace("three", "3"),
            range(4, 6, "zwei"),
            before(0, "> "),
            range(0, 3, "")
        ]),
    )]);
    assert_eq!(
        settled,
        [Settled {
            item_id: id("t"),
            version: version(2)
        }]
    );
    let [
        AtomicOp::EditText {
            item_id,
            path: at,
            version: made,
            placed,
            landed,
            body,
            derivations,
        },
    ] = &effects[..]
    else {
        panic!("an edit is one effect, got {effects:?}");
    };
    assert_eq!(
        (item_id, at, made.get()),
        (&id("t"), &path("notes/a.md"), 2)
    );
    assert_eq!(body, "> zwei 3");
    assert_eq!(derivations.as_slice(), []);
    // As placed on the version before, in body order.
    assert_eq!(
        placed,
        &[
            Edit {
                span: span(0, 0),
                text: "> ".to_owned()
            },
            Edit {
                span: span(0, 4),
                text: String::new()
            },
            Edit {
                span: span(4, 7),
                text: "zwei".to_owned()
            },
            Edit {
                span: span(8, 13),
                text: "3".to_owned()
            },
        ]
    );
    // In the new body, in request order; a removal lands on a point.
    assert_eq!(landed, &[span(7, 8), span(2, 6), span(0, 2), span(2, 2)]);
    assert_eq!(world.body("t"), "> zwei 3");
}

#[test]
fn an_edit_written_against_an_older_version_is_placed_on_the_current_one() {
    let mut world = notes();
    world.accept(vec![edit("t", 1, json!([before(0, "zero ")]))]);
    world.accept(vec![append("notes/a.md", " four")]);
    world.accept(vec![put("notes/a.md", "zero one two three FOUR", None)]);
    let (effects, _) = world.accept(vec![edit("t", 1, json!([replace("two", "2")]))]);
    let [AtomicOp::EditText { placed, landed, .. }] = &effects[..] else {
        panic!("{effects:?}");
    };
    assert_eq!(
        placed,
        &[Edit {
            span: span(9, 12),
            text: "2".to_owned()
        }]
    );
    assert_eq!(landed, &[span(9, 10)]);
    assert_eq!(world.body("t"), "zero one 2 three FOUR");
    // Two inserts at one point, both written against version 1, keep the
    // order they were committed in.
    let mut brackets = World::new().with("b", "b.md", "[]");
    brackets.accept(vec![edit("b", 1, json!([before(1, "first")]))]);
    brackets.accept(vec![edit("b", 1, json!([before(1, "second")]))]);
    assert_eq!(brackets.body("b"), "[firstsecond]");
}

/// When several rows apply, the one the table lists first is the answer.
#[test]
fn the_first_reason_in_the_order_of_the_table_is_the_one_reported() {
    let mut world = notes();
    world.accept(vec![edit("t", 1, json!([replace("two", "2")]))]);
    world.limits.text_body_bytes = 12;
    // Text not found comes before a malformed range.
    let refused = world.refused(vec![edit(
        "t",
        1,
        json!([range(50, 60, "x"), replace("nowhere", "y")]),
    )]);
    assert_eq!(refused.code, ErrorCode::TextNotFound);
    // A malformed range comes before a claim that does not hold.
    let unfounded = json!([{"item_id": "nobody", "version": 1, "range": null, "at": null}]);
    let refused = world.refused(vec![claim(
        edit("t", 1, json!([range(50, 60, "x")])),
        unfounded.clone(),
    )]);
    assert_eq!(refused.code, ErrorCode::RangeInvalid);
    // A claim that does not hold comes before a conflict.
    let refused = world.refused(vec![claim(
        edit("t", 1, json!([before(5, "x")])),
        unfounded,
    )]);
    assert_eq!(refused.code, ErrorCode::SourceNotFound);
    // A conflict comes before the size of what the edit would leave.
    let refused = world.refused(vec![edit("t", 1, json!([before(5, "xxxxxxxxxxxx")]))]);
    assert_eq!(refused.code, ErrorCode::EditConflict);
    // Too old comes before everything about the edits themselves.
    world.window = Some(0);
    let refused = world.refused(vec![edit("t", 1, json!([replace("nowhere", "y")]))]);
    assert_eq!(refused.code, ErrorCode::BaseTooOld);
}

// --- provenance follows the change ---------------------------------------------------

fn record(first: u64, last: u64, at: Option<(u64, u64)>) -> Derivation {
    Derivation {
        kind: "summary".to_owned(),
        processor: "agent-a".to_owned(),
        span: ByteSpan::new(first, last),
        citations: vec![Citation {
            item_id: id("src"),
            version: version(1),
            range: None,
            at: at.and_then(|(first, last)| ByteSpan::new(first, last)),
        }],
    }
}

/// A record as these tests compare it: the part it covers, and the part
/// each of its citations supports.
type Covered = (Option<(u64, u64)>, Vec<Option<(u64, u64)>>);

fn spans(world: &World, item: &str) -> Vec<Covered> {
    let pair = |span: ByteSpan| (span.start(), span.end());
    world
        .text(item)
        .derivations
        .iter()
        .map(|record| {
            (
                record.span.map(pair),
                record
                    .citations
                    .iter()
                    .map(|citation| citation.at.map(pair))
                    .collect(),
            )
        })
        .collect()
}

/// "aaaa bbbb cccc dddd": one record covers "bbbb" (5..=8), one "cccc dddd"
/// (10..=18) with its citation on "dddd" (15..=18).
fn derived() -> World {
    let mut world =
        World::new()
            .with("t", "a.md", "aaaa bbbb cccc dddd")
            .with("src", "src.md", "the source");
    world.texts.get_mut("t").unwrap().derivations =
        vec![record(5, 8, None), record(10, 18, Some((15, 18)))];
    world
}

#[test]
fn a_part_nobody_touched_moves_with_the_text_around_it() {
    let mut world = derived();
    world.accept(vec![edit(
        "t",
        1,
        json!([before(0, ">> "), replace("aaaa", "a")]),
    )]);
    assert_eq!(world.body("t"), ">> a bbbb cccc dddd");
    assert_eq!(
        spans(&world, "t"),
        [
            (Some((5, 8)), vec![None]),
            (Some((10, 18)), vec![Some((15, 18))])
        ]
    );
    // An insert right at a part's start or end is outside it.
    world.accept(vec![edit("t", 2, json!([before(5, "["), before(9, "]")]))]);
    assert_eq!(world.body("t"), ">> a [bbbb] cccc dddd");
    assert_eq!(spans(&world, "t")[0].0, Some((6, 9)));
}

#[test]
fn a_part_that_was_touched_keeps_what_is_left_of_it() {
    let mut world = derived();
    // Inside the first part; across the start of the second.
    world.accept(vec![edit(
        "t",
        1,
        json!([range(6, 7, "XXXX"), range(9, 11, "-")]),
    )]);
    assert_eq!(world.body("t"), "aaaa bXXXXb-cc dddd");
    assert_eq!(
        spans(&world, "t"),
        [
            (Some((5, 10)), vec![None]),
            (Some((12, 18)), vec![Some((15, 18))])
        ],
        "text put between survivors is inside; text put at an edge is not"
    );
}

#[test]
fn a_part_that_is_gone_takes_its_record_or_its_citation_with_it() {
    let mut world = derived();
    // All of "bbbb" goes: its record goes. "dddd" goes: the citation that
    // stood on it goes, and the record it was the only citation of with it.
    world.accept(vec![edit(
        "t",
        1,
        json!([replace("bbbb", "B"), replace("dddd", "")]),
    )]);
    assert_eq!(world.body("t"), "aaaa B cccc ");
    assert_eq!(spans(&world, "t"), []);

    let mut partly = derived();
    partly.texts.get_mut("t").unwrap().derivations[1]
        .citations
        .push(Citation {
            item_id: id("src"),
            version: version(1),
            range: None,
            at: ByteSpan::new(10, 13),
        });
    partly.accept(vec![edit("t", 1, json!([replace("dddd", "")]))]);
    assert_eq!(
        spans(&partly, "t")[1],
        (Some((10, 14)), vec![Some((10, 13))]),
        "the record stays with the citation that still has its part"
    );
}

/// An edit may say where what it wrote came from: one record over what it
/// wrote, each citation's part placed where its replacement landed.
#[test]
fn an_edit_records_where_what_it_wrote_came_from() {
    let mut world = derived();
    let sources = json!([
        {"item_id": "src", "version": 1, "range": {"unit": "bytes", "start": 0, "end": 2}, "at": {"start": 0, "end": 2}},
        {"item_id": "src", "version": 1, "range": null, "at": {"start": 3, "end": 3}},
        {"item_id": "src", "version": 1, "range": null, "at": null}
    ]);
    world.limits.sources_per_item = 5;
    // What the edit wrote is "ONE" then "TWO!": the first is bytes 0..=2
    // of it, and byte 3 is the first byte of the second.
    world.accept(vec![claim(
        edit(
            "t",
            1,
            json!([replace("dddd", "ONE"), replace("aaaa", "TWO!")]),
        ),
        sources,
    )]);
    assert_eq!(world.body("t"), "TWO! bbbb cccc ONE");
    let added = spans(&world, "t").pop().unwrap();
    assert_eq!(
        added,
        (Some((0, 17)), vec![Some((15, 17)), Some((0, 0)), None]),
        "from the first text the edit wrote to the last"
    );

    // A part that is no part of one replacement's text is refused.
    for at in [json!({"start": 2, "end": 3}), json!({"start": 0, "end": 9})] {
        let refused = world.refused(vec![claim(
            edit(
                "t",
                2,
                json!([replace("ONE", "one"), replace("TWO!", "two")]),
            ),
            json!([{"item_id": "src", "version": 1, "range": null, "at": at}]),
        )]);
        assert_eq!(refused.code, ErrorCode::RangeInvalid);
    }
    // The item's citations, old and new together, stay within the limit:
    // it holds four now (the record on "cccc dddd" went with "dddd").
    assert_eq!(spans(&world, "t").len(), 2);
    let three = json!([
        {"item_id": "src", "version": 1, "range": null, "at": null},
        {"item_id": "src", "version": 1, "range": null, "at": null},
        {"item_id": "src", "version": 1, "range": null, "at": null}
    ]);
    world.limits.sources_per_item = 6;
    let refused = world.refused(vec![claim(
        edit("t", 2, json!([before(0, "x")])),
        three.clone(),
    )]);
    assert_eq!(refused.code, ErrorCode::TooManySources);
    world.limits.sources_per_item = 7;
    world.accept(vec![claim(edit("t", 2, json!([before(0, "x")])), three)]);
    // An edit that only removes covers nothing.
    let mut bare = derived();
    bare.accept(vec![claim(
        edit("t", 1, json!([replace("aaaa ", "")])),
        json!([{"item_id": "src", "version": 1, "range": null, "at": null}]),
    )]);
    assert_eq!(spans(&bare, "t").pop().unwrap(), (None, vec![None]));
}

// --- a batch is judged as one ---------------------------------------------------------

/// An edit later in a batch is placed across what an earlier envelope of
/// the same batch did, by path or by identifier, and a write by path later
/// in the batch sees what an earlier edit left.
#[test]
fn an_edit_sees_what_earlier_envelopes_of_its_batch_did() {
    let mut world = notes();
    // A whole write, then an edit written against the version before it.
    world.accept(vec![
        put("notes/a.md", "zero one two three", None),
        edit("t", 1, json!([replace("three", "3")])),
    ]);
    assert_eq!((world.body("t"), world.latest("t")), ("zero one two 3", 3));
    // Two edits against the same version, and an append between them.
    world.accept(vec![
        edit("t", 3, json!([replace("one", "1")])),
        append("notes/a.md", "!"),
        edit("t", 3, json!([replace("two", "2")])),
    ]);
    assert_eq!((world.body("t"), world.latest("t")), ("zero 1 2 3!", 6));
    // What the batch itself changed is a conflict like any other.
    let refused = world.refused(vec![
        edit("t", 6, json!([replace("zero", "0")])),
        edit("t", 6, json!([replace("zero", "nil")])),
    ]);
    assert_eq!(refused.code, ErrorCode::EditConflict);
    assert_eq!((refused.index, detail(&refused, "by_version")), (1, "7"));
    // A write by path that names the version before the edit is stale.
    let stale = world.refused(vec![
        edit("t", 6, json!([replace("zero", "0")])),
        put("notes/a.md", "over", Some(6)),
    ]);
    assert_eq!((stale.code, stale.index), (ErrorCode::VersionConflict, 1));
    assert_eq!(world.latest("t"), 6, "a refused batch leaves nothing");
    // An edit written against a version this batch made reads that version
    // as it is: nothing lies between the two.
    world.accept(vec![
        put("notes/a.md", "a longer start: zero 1 2 3!", None),
        edit("t", 7, json!([replace("zero", "0")])),
    ]);
    assert_eq!(
        (world.body("t"), world.latest("t")),
        ("a longer start: 0 1 2 3!", 8)
    );
}

// --- the reference model's histories, through the handler ------------------------------

/// The reference model's edits, as the kernel holds them.
fn model_edits(edits: &Value) -> Vec<Edit> {
    edits
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| Edit {
            span: span(
                edit["start"].as_u64().unwrap(),
                edit["end"].as_u64().unwrap(),
            ),
            text: edit["text"].as_str().unwrap().to_owned(),
        })
        .collect()
}

/// One write of a reference history, as the envelope that asks for it. The
/// model's spans are half open; the wire names a closed range or a point.
fn asked_by(write: &Value) -> Envelope {
    match write["write"].as_str().unwrap() {
        "edit" => {
            let edits: Vec<Value> = model_edits(&write["edits"])
                .iter()
                .map(|edit| {
                    if edit.span.is_point() {
                        before(edit.span.start, &edit.text)
                    } else {
                        range(edit.span.start, edit.span.end - 1, &edit.text)
                    }
                })
                .collect();
            edit(
                "t",
                write["based_on"].as_u64().unwrap(),
                Value::Array(edits),
            )
        }
        "put" => put("a.md", write["body"].as_str().unwrap(), None),
        "append" => append("a.md", write["addition"].as_str().unwrap()),
        other => panic!("the vectors hold a write this test does not know: {other}"),
    }
}

/// Each history of the reference model, committed through the kernel:
/// every write comes to the outcome, the body and the placed edits the
/// model gave.
#[test]
fn the_handler_comes_to_what_the_reference_model_says() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let mut seen = BTreeMap::<String, usize>::new();
    for history in vectors["history"].as_array().unwrap() {
        let mut world = World::new().with("t", "a.md", history["first"].as_str().unwrap());
        world.limits.text_body_bytes = history["limit"].as_u64().unwrap();
        world.window = history["window"].as_u64();
        for write in history["writes"].as_array().unwrap() {
            let envelope = asked_by(write);
            let said = &write["came"];
            let outcome = said["outcome"].as_str().unwrap();
            *seen
                .entry(format!("{outcome}:{}", said["code"].as_str().unwrap_or("")))
                .or_default() += 1;
            match (world.judge(vec![envelope.clone()]), outcome) {
                (Verdict::Reject { violations }, "rejected") => {
                    let code = match said["code"].as_str().unwrap() {
                        "base_unknown" => "not_found",
                        code => code,
                    };
                    assert_eq!(violations[0].code.to_string(), code, "{write}");
                    if code == "edit_conflict" {
                        assert_eq!(
                            (
                                detail(&violations[0], "edit"),
                                detail(&violations[0], "by_version")
                            ),
                            (
                                said["edit"].to_string().as_str(),
                                said["by_version"].to_string().as_str()
                            ),
                            "{write}"
                        );
                    }
                }
                (Verdict::Accept { effects, .. }, "unchanged") => {
                    assert!(effects.is_empty(), "{write}");
                }
                (Verdict::Accept { effects, .. }, "applied") => {
                    if let [AtomicOp::EditText { placed, .. }] = &effects[..] {
                        assert_eq!(placed, &model_edits(&said["placed"]), "{write}");
                    }
                    world.accept(vec![envelope]);
                }
                (verdict, _) => panic!("the kernel came to {verdict:?}; the model to {said}"),
            }
            if outcome != "rejected" {
                assert_eq!(
                    world.latest("t"),
                    said["version"].as_u64().unwrap(),
                    "{write}"
                );
                assert_eq!(world.body("t"), said["body"].as_str().unwrap(), "{write}");
            }
        }
    }
    for answer in [
        "applied:",
        "unchanged:",
        "rejected:edit_conflict",
        "rejected:range_invalid",
        "rejected:base_too_old",
        "rejected:base_unknown",
        "rejected:body_too_large",
    ] {
        assert!(
            seen.get(answer).copied().unwrap_or(0) >= 5,
            "{answer}: {seen:?}"
        );
    }
}
