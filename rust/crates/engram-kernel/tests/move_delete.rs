//! Moving and deleting items, decided by the kernel.
//!
//! Properties guarded: V-2 (a deleted item's path takes a new item, never
//! the old id), V-3 (a move keeps the item's id and value and never lands on
//! an occupied path), V-5 (a stale base refuses the move or delete and
//! changes nothing), V-9 (moving an item to the path it has is accepted with
//! no effect), T-5 (a versioned write that names its item tells an item
//! created at a freed path from the one that was there). The cells follow
//! the totalization table of moves and deletes; each test names what turns
//! it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use engram_contract::{Digest, ErrorCode, ItemId, Path, Version};
use engram_kernel::{
    ActiveModel, AtomicOp, Attribution, Batch, Envelope, History, ItemValue, ItemView, Limits,
    Need, NodeValue, Policy, Settled, Step, Supplied, Target, Verdict, Violation,
    canonical_request, start,
};
use serde_json::{Value, json};

fn model() -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item: 1024,
        },
        policy: Policy {
            text_history: History::Versioned,
            media_bytes_immutable: true,
        },
        covenant: engram_kernel::constraint::Covenant::default(),
    }
}

fn path(value: &str) -> Path {
    Path::try_from(value).unwrap()
}

fn version(value: u64) -> Version {
    Version::from(NonZeroU64::new(value).unwrap())
}

fn envelope(kind: &str, at: &str, payload: Value, based_on: Option<u64>) -> Envelope {
    Envelope {
        kind: kind.to_owned(),
        target: Target::Path {
            path: path(at),
            item_id: ItemId::try_from(format!("minted-for-{at}")).unwrap(),
        },
        payload,
        based_on: based_on.map(version),
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "test".to_owned(),
            occurred_at: "unix:1".to_owned(),
            parent_tx: None,
        },
    }
}

fn move_item(from: &str, to: &str, based_on: Option<u64>) -> Envelope {
    envelope(
        "item_move",
        from,
        json!({"form": "move", "to": to}),
        based_on,
    )
}

fn delete(at: &str, based_on: Option<u64>) -> Envelope {
    envelope("item_delete", at, json!({"form": "delete"}), based_on)
}

fn write(at: &str, body: &str) -> Envelope {
    envelope("text_put", at, json!({"form": "text", "body": body}), None)
}

fn text_item(id: &str, at: u64, body: &str) -> ItemView {
    ItemView {
        item_id: ItemId::try_from(id).unwrap(),
        path: None,
        version: version(at),
        value: ItemValue::Text {
            body: body.to_owned(),
            derivations: Vec::new(),
        },
    }
}

/// The paths a host knows, and the order the session asked for them.
struct Run {
    verdict: Verdict,
    asked: Vec<String>,
}

/// Run a batch the way the commit coordinator does: answer every need from
/// `world`, one at a time, until the verdict.
fn run(envelopes: Vec<Envelope>, world: &[(&str, ItemView)]) -> Run {
    let world: BTreeMap<String, ItemView> = world
        .iter()
        .map(|(at, view)| ((*at).to_owned(), view.clone()))
        .collect();
    let batch = Batch { envelopes };
    let mut session = start(&model(), &batch);
    let mut asked = Vec::new();
    let mut step = session.step(Supplied::Missing);
    loop {
        match step {
            Step::Need(needs) => {
                assert_eq!(needs.len(), 1, "one need at a time");
                // A deletion also asks how many edges end at the item; in
                // these tests there are none.
                if matches!(&needs[0], Need::EdgeCount { .. }) {
                    step = session.step(Supplied::Count(0));
                    continue;
                }
                let Need::ItemByPath { path, .. } = &needs[0] else {
                    panic!("these batches cite nothing, got {needs:?}");
                };
                let key = path.to_string();
                step = session.step(Supplied::Item(world.get(key.as_str()).cloned()));
                asked.push(key);
            }
            Step::Done(verdict) => return Run { verdict, asked },
        }
    }
}

fn accepted(verdict: Verdict) -> (Vec<AtomicOp>, Vec<Settled>) {
    match verdict {
        Verdict::Accept {
            effects, settled, ..
        } => (effects, settled),
        other @ Verdict::Reject { .. } => panic!("expected accept, got {other:?}"),
    }
}

fn refused(verdict: Verdict) -> Vec<Violation> {
    match verdict {
        Verdict::Reject { violations } => violations,
        other @ Verdict::Accept { .. } => panic!("expected reject, got {other:?}"),
    }
}

fn codes(verdict: Verdict) -> Vec<ErrorCode> {
    refused(verdict)
        .into_iter()
        .map(|violation| violation.code)
        .collect()
}

// --- delete ---------------------------------------------------------------

/// Deleting a current item leaves its tombstone version and no value; with
/// a matching base too. Producing a put, or not bumping the version, turns
/// this red.
#[test]
fn deleting_a_current_item_leaves_a_tombstone_version() {
    for based_on in [None, Some(3)] {
        let (effects, settled) = accepted(
            run(
                vec![delete("a.md", based_on)],
                &[("a.md", text_item("i1", 3, "body"))],
            )
            .verdict,
        );
        match effects.as_slice() {
            [
                AtomicOp::DeleteNode {
                    item_id,
                    path: at,
                    version: tombstone,
                },
            ] => {
                assert_eq!(item_id.to_string(), "i1");
                assert_eq!(at, &path("a.md"));
                assert_eq!(tombstone.get(), 4);
            }
            other => panic!("expected one delete, got {other:?}"),
        }
        assert_eq!(settled[0].item_id.to_string(), "i1");
        assert_eq!(settled[0].version.get(), 4);
    }
}

/// Nothing to delete is `not_found`, with or without a base; a stale base is
/// a version conflict. Removing either check turns this red.
#[test]
fn a_delete_is_refused_by_name() {
    for based_on in [None, Some(1)] {
        assert_eq!(
            codes(run(vec![delete("a.md", based_on)], &[]).verdict),
            [ErrorCode::NotFound]
        );
    }
    assert_eq!(
        codes(
            run(
                vec![delete("a.md", Some(2))],
                &[("a.md", text_item("i1", 3, "body"))]
            )
            .verdict
        ),
        [ErrorCode::VersionConflict]
    );
}

/// After a delete in the same batch the path is free: a write there creates
/// a new item at version 1 with the envelope's own id. Letting the session
/// still see the deleted item turns this red.
#[test]
fn a_freed_path_takes_a_new_item_in_the_same_batch() {
    let (effects, _) = accepted(
        run(
            vec![delete("a.md", None), write("a.md", "new")],
            &[("a.md", text_item("i1", 3, "old"))],
        )
        .verdict,
    );
    match effects.as_slice() {
        [AtomicOp::DeleteNode { .. }, AtomicOp::PutNode(node)] => {
            assert_eq!(node.item_id.to_string(), "minted-for-a.md");
            assert_eq!(node.version.get(), 1);
        }
        other => panic!("expected a delete then a put, got {other:?}"),
    }
}

// --- move -----------------------------------------------------------------

/// A move to a free path is a whole-node put at the new path: same id, same
/// value, next version. The session asks for the source, then the target.
/// Changing the id, the value or the version turns this red.
#[test]
fn a_move_keeps_identity_and_value_and_bumps_the_version() {
    for based_on in [None, Some(2)] {
        let outcome = run(
            vec![move_item("a.md", "dir/b.md", based_on)],
            &[("a.md", text_item("i1", 2, "body"))],
        );
        assert_eq!(outcome.asked, ["a.md", "dir/b.md"]);
        let (effects, settled) = accepted(outcome.verdict);
        match effects.as_slice() {
            [AtomicOp::PutNode(node)] => {
                assert_eq!(node.item_id.to_string(), "i1");
                assert_eq!(node.path, path("dir/b.md"));
                assert_eq!(node.version.get(), 3);
                assert_eq!(
                    node.value,
                    NodeValue::Text {
                        body: "body".to_owned(),
                        derivations: Vec::new(),
                    }
                );
            }
            other => panic!("expected one put, got {other:?}"),
        }
        assert_eq!(
            (settled[0].item_id.to_string(), settled[0].version.get()),
            ("i1".to_owned(), 3)
        );
    }
}

/// Media moves with its metadata: the new version names the same digest.
/// Dropping the metadata from the view turns this red.
#[test]
fn a_media_move_keeps_its_digest() {
    let digest = Digest::try_from(format!("sha256:{}", "b".repeat(64)).as_str()).unwrap();
    let media = ItemView {
        item_id: ItemId::try_from("m1").unwrap(),
        path: None,
        version: version(1),
        value: ItemValue::Media {
            media_type: "image/png".to_owned(),
            size: 7,
            digest: digest.clone(),
            title: Some("a title".to_owned()),
        },
    };
    let (effects, _) = accepted(
        run(
            vec![move_item("m.png", "media/m.png", None)],
            &[("m.png", media)],
        )
        .verdict,
    );
    match effects.as_slice() {
        [AtomicOp::PutNode(node)] => assert_eq!(
            node.value,
            NodeValue::Media {
                media_type: "image/png".to_owned(),
                size: 7,
                digest,
                title: Some("a title".to_owned()),
            }
        ),
        other => panic!("expected one put, got {other:?}"),
    }
}

/// Moving an item to the path it has is accepted with no effect and names
/// the item and its current version. The session never asks for the target
/// twice. Producing a put turns this red.
#[test]
fn moving_to_the_same_path_is_already_in_the_target_state() {
    let outcome = run(
        vec![move_item("a.md", "a.md", None)],
        &[("a.md", text_item("i1", 5, "body"))],
    );
    assert_eq!(outcome.asked, ["a.md"]);
    let (effects, settled) = accepted(outcome.verdict);
    assert_eq!(effects, Vec::<engram_kernel::AtomicOp>::new());
    assert_eq!(
        (settled[0].item_id.to_string(), settled[0].version.get()),
        ("i1".to_owned(), 5)
    );
}

/// A move, the paths the host knows, and the refusal it must get.
type RefusalCase<'a> = (Envelope, &'a [(&'a str, ItemView)], ErrorCode);

/// Every refusal cell of the move table, including the fixed order:
/// a missing source outranks a stale base, which outranks an occupied
/// target. Reordering the checks, or dropping one, turns this red.
#[test]
fn a_move_is_refused_by_name_in_a_fixed_order() {
    let source = ("a.md", text_item("i1", 2, "body"));
    let occupant = ("b.md", text_item("i2", 1, "other"));
    let cases: [RefusalCase<'_>; 7] = [
        (move_item("a.md", "b.md", None), &[], ErrorCode::NotFound),
        (
            move_item("a.md", "b.md", Some(2)),
            std::slice::from_ref(&occupant),
            ErrorCode::NotFound,
        ),
        (move_item("a.md", "a.md", None), &[], ErrorCode::NotFound),
        (
            move_item("a.md", "b.md", None),
            &[source.clone(), occupant.clone()],
            ErrorCode::PathOccupied,
        ),
        (
            move_item("a.md", "b.md", Some(1)),
            &[source.clone(), occupant.clone()],
            ErrorCode::VersionConflict,
        ),
        (
            move_item("a.md", "c.md", Some(9)),
            std::slice::from_ref(&source),
            ErrorCode::VersionConflict,
        ),
        (
            move_item("a.md", "a.md", Some(1)),
            std::slice::from_ref(&source),
            ErrorCode::VersionConflict,
        ),
    ];
    for (envelope, world, expected) in cases {
        let description = format!("{envelope:?}");
        assert_eq!(
            codes(run(vec![envelope], world).verdict),
            [expected],
            "{description}"
        );
    }
}

/// Within one batch a move frees its source and fills its target: a second
/// move onto the freed source succeeds, a write onto the old path creates a
/// new item, and a move onto the filled target is refused. Forgetting either
/// half of the move in the session's view turns this red.
#[test]
fn a_move_frees_its_source_and_fills_its_target_within_the_batch() {
    let (effects, _) = accepted(
        run(
            vec![
                move_item("a.md", "b.md", None),
                write("a.md", "a new item"),
                envelope(
                    "text_append",
                    "b.md",
                    json!({"form": "text_append", "addition": " more"}),
                    None,
                ),
            ],
            &[("a.md", text_item("i1", 1, "body"))],
        )
        .verdict,
    );
    match effects.as_slice() {
        [
            AtomicOp::PutNode(moved),
            AtomicOp::PutNode(created),
            AtomicOp::PutNode(appended),
        ] => {
            assert_eq!(
                (moved.item_id.to_string(), moved.version.get()),
                ("i1".to_owned(), 2)
            );
            assert_eq!(created.item_id.to_string(), "minted-for-a.md");
            assert_eq!(created.version.get(), 1);
            assert_eq!(appended.item_id.to_string(), "i1");
            assert_eq!(appended.version.get(), 3);
            assert_eq!(
                appended.value,
                NodeValue::Text {
                    body: "body more".to_owned(),
                    derivations: Vec::new(),
                }
            );
        }
        other => panic!("expected three puts, got {other:?}"),
    }

    let occupied = run(
        vec![write("b.md", "fills b"), move_item("a.md", "b.md", None)],
        &[("a.md", text_item("i1", 1, "body"))],
    );
    assert_eq!(codes(occupied.verdict), [ErrorCode::PathOccupied]);
}

/// A batch that only moves an item onto itself settles each envelope and
/// writes nothing; one with an effect settles each envelope in order.
#[test]
fn every_envelope_is_settled_in_order() {
    let (effects, settled) = accepted(
        run(
            vec![move_item("a.md", "a.md", None), write("b.md", "new")],
            &[("a.md", text_item("i1", 4, "body"))],
        )
        .verdict,
    );
    assert_eq!(effects.len(), 1);
    assert_eq!(
        settled
            .iter()
            .map(|entry| (entry.item_id.to_string(), entry.version.get()))
            .collect::<Vec<_>>(),
        [("i1".to_owned(), 4), ("minted-for-b.md".to_owned(), 1)]
    );
}

/// A host that cannot answer for a path refuses that envelope by name and
/// the session goes on to the next one, asking for its path; the batch is
/// rejected as a whole. Not moving past the unanswered envelope loops or
/// panics; moving past it silently would accept a batch half-decided.
#[test]
fn an_unanswered_need_refuses_its_envelope_and_the_session_goes_on() {
    let batch = Batch {
        envelopes: vec![delete("a.md", None), delete("b.md", None)],
    };
    let mut session = start(&model(), &batch);
    let mut asked = Vec::new();
    let mut step = session.step(Supplied::Missing);
    let verdict = loop {
        match step {
            Step::Need(needs) => {
                if matches!(&needs[0], Need::EdgeCount { .. }) {
                    step = session.step(Supplied::Count(0));
                    continue;
                }
                let Need::ItemByPath { path, .. } = &needs[0] else {
                    panic!("these batches cite nothing, got {needs:?}");
                };
                let key = path.to_string();
                step = if key == "a.md" {
                    session.step(Supplied::Missing)
                } else {
                    session.step(Supplied::Item(Some(text_item("i2", 1, "b"))))
                };
                asked.push(key);
                assert!(asked.len() <= 2, "the session asked again: {asked:?}");
            }
            Step::Done(verdict) => break verdict,
        }
    };
    assert_eq!(asked, ["a.md", "b.md"]);
    let violations = refused(verdict);
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].code, ErrorCode::Internal);
    assert_eq!(violations[0].path, Some(path("a.md")));
}

// --- the item a versioned write names --------------------------------------

/// The envelope, also naming the item its writer read at the path.
fn naming(mut envelope: Envelope, item: &str) -> Envelope {
    envelope.payload["item"] = json!(item);
    envelope
}

fn rewrite(at: &str, body: &str, based_on: Option<u64>) -> Envelope {
    envelope(
        "text_put",
        at,
        json!({"form": "text", "body": body}),
        based_on,
    )
}

/// T-5. An item deleted and another created at its path can come to the
/// same version number. A whole write, a move and a delete that name the
/// item they were based on are refused when the path holds the other one,
/// and the refusal says which item is there and at which version. The same
/// envelope naming the item that is there, or naming none, is accepted.
/// Comparing the version alone turns this red.
#[test]
fn a_versioned_write_that_names_its_item_is_refused_over_another_item() {
    let there = [("a.md", text_item("second", 2, "another document"))];
    for stale in [
        rewrite("a.md", "mine", Some(2)),
        move_item("a.md", "b.md", Some(2)),
        delete("a.md", Some(2)),
    ] {
        let refusals = refused(run(vec![naming(stale.clone(), "first")], &there).verdict);
        let [refusal] = &refusals[..] else {
            panic!("expected one refusal, got {refusals:?}");
        };
        assert_eq!(refusal.code, ErrorCode::VersionConflict, "{}", stale.kind);
        assert_eq!(
            refusal.details,
            [
                ("item_id".to_owned(), "second".to_owned()),
                ("current_version".to_owned(), "2".to_owned())
            ],
            "{}",
            stale.kind
        );
        accepted(run(vec![naming(stale.clone(), "second")], &there).verdict);
        accepted(run(vec![stale], &there).verdict);
    }
}

/// The item is judged before the version: over another item at another
/// version the refusal still says which item is there. A write that names
/// its item does not create one: where the path holds nothing it is
/// `not_found`, and the same write naming no item creates the first version.
#[test]
fn the_item_is_judged_before_the_version_and_a_named_write_creates_nothing() {
    let later = [("a.md", text_item("second", 5, "another document"))];
    let refusals = refused(
        run(
            vec![naming(rewrite("a.md", "mine", Some(2)), "first")],
            &later,
        )
        .verdict,
    );
    assert_eq!(refusals[0].code, ErrorCode::VersionConflict);
    assert_eq!(
        refusals[0].details[0],
        ("item_id".to_owned(), "second".to_owned())
    );
    // The item that is there, at a version that is not: the base is stale.
    let stale = refused(
        run(
            vec![naming(rewrite("a.md", "mine", Some(2)), "second")],
            &later,
        )
        .verdict,
    );
    assert_eq!(stale[0].code, ErrorCode::VersionConflict);
    assert_eq!(stale[0].details, [], "a stale version names no other item");

    assert_eq!(
        codes(run(vec![naming(rewrite("a.md", "mine", Some(2)), "first")], &[]).verdict),
        [ErrorCode::NotFound]
    );
    let (effects, _) = accepted(run(vec![rewrite("a.md", "mine", Some(2))], &[]).verdict);
    assert_eq!(effects.len(), 1, "without a named item the write creates");
}

/// The item a write names is part of what it asks, so it is part of the
/// request's fingerprint; a write that names none spells its request as it
/// always did. A deletion by identifier that names another item as its base
/// names two items and is refused before anything is read.
#[test]
fn naming_the_item_is_part_of_the_request() {
    let plain = rewrite("a.md", "mine", Some(2));
    let spelled = canonical_request(&plain).unwrap();
    assert!(!spelled.contains("item"), "{spelled}");
    let named = canonical_request(&naming(plain.clone(), "first")).unwrap();
    assert_ne!(spelled, named);
    assert_ne!(
        named,
        canonical_request(&naming(plain, "second")).unwrap(),
        "two items, two requests"
    );

    let mut by_id = naming(delete("a.md", None), "first");
    by_id.target = Target::Item {
        item_id: ItemId::try_from("second").unwrap(),
    };
    let world = [("a.md", text_item("second", 1, "body"))];
    assert_eq!(
        codes(run(vec![by_id], &world).verdict),
        [ErrorCode::InvalidRequest]
    );
}
