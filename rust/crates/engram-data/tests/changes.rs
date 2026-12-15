//! The change feed: what changed after a log position.
//!
//! What these tests hold:
//!
//! - pages of any size, taken one after another, hold every change once, in
//!   log order: together they are what one walk of the whole log gives, and
//!   the last one ends at the head;
//! - a text, a media item, a node, an edge and a type each show up with
//!   what they are, how they changed and the address they had then, and a
//!   text with the places it changed;
//! - a prefix keeps the items under it and still moves the position on;
//! - a position past the head and a page over the ceiling are refused by
//!   name; a position at the head is an empty page.
//!
//! The negative controls: go on from the first position of a page instead
//! of the last (pages repeat); let a page split a record (changes go
//! missing or come twice); take the kind of change from the value instead
//! of from what was asked (an append reads as a write).

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::graph::{accepted, declaration, display, drop_item, edge, keyed, node, seeded, settle};
use common::mem::{Rig, applied, path, wait};
use engram_conformance::writes::{MutationKind, Payload};
use engram_contract::{ChangesResult, ErrorCode, ItemId, Position};
use engram_data::changes::{Asked, CHANGES_LIMIT, RECORDS_PER_READ, changes};
use engram_kernel::Batch;
use serde_json::{Value, json};

/// One page, as the wire carries it.
fn page(rig: &Rig, since: Option<u64>, prefix: Option<&str>, limit: Option<u64>) -> Value {
    let since = since.map(Position::from);
    let asked = Asked {
        since: since.as_ref(),
        prefix,
        limit,
    };
    let served = wait(changes(&rig.reader().source(), asked)).unwrap();
    serde_json::to_value(served).unwrap()
}

fn refusal(rig: &Rig, since: Option<u64>, limit: Option<u64>) -> ErrorCode {
    let since = since.map(Position::from);
    let asked = Asked {
        since: since.as_ref(),
        prefix: None,
        limit,
    };
    wait(changes(&rig.reader().source(), asked))
        .unwrap_err()
        .code
}

/// Every change after `since`, page by page at one page size, and how many
/// pages that took.
fn walked(rig: &Rig, since: u64, prefix: Option<&str>, limit: u64) -> (Vec<Value>, usize) {
    let mut all = Vec::new();
    let mut next = since;
    for pages in 1..=500 {
        let served = page(rig, Some(next), prefix, Some(limit));
        let found = served["changes"].as_array().unwrap();
        for change in found {
            assert!(
                change["position"].as_u64().unwrap() > next,
                "a change at or before the position asked after"
            );
        }
        all.extend(found.iter().cloned());
        let ends = served["next"].as_u64().unwrap();
        assert!(ends >= next, "a page ends before it starts");
        assert_eq!(
            served["partial"].as_bool().unwrap(),
            ends < served["head"].as_u64().unwrap(),
            "partial says whether the page ended before the head"
        );
        if !served["partial"].as_bool().unwrap() {
            return (all, pages);
        }
        assert!(ends > next, "a partial page that does not move on");
        next = ends;
    }
    panic!("the feed does not end");
}

/// What the tests look at in a change.
fn shown(change: &Value) -> (u64, String, String) {
    (
        change["position"].as_u64().unwrap(),
        change["kind"].as_str().unwrap().to_owned(),
        change["change"].as_str().unwrap().to_owned(),
    )
}

/// A store that has seen every kind of change: four declarations, then
/// texts written, appended to, edited, moved and deleted, a media item, and
/// nodes and edges written, written again and deleted.
struct History {
    rig: Rig,
    text: ItemId,
    ada: ItemId,
    owns: ItemId,
}

fn history() -> History {
    let rig = seeded();
    let text = applied(rig.write("notes/a.md", "one two three", None)).item_id;
    applied(rig.append("notes/a.md", " four"));
    applied(rig.edit(
        &text,
        2,
        json!([
            {"old_text": "two", "new_text": "2"},
            {"before": 0, "new_text": "# "},
            {"old_text": " four", "new_text": ""}
        ]),
    ));
    applied(rig.write("notes/a.md", "all new", None));
    applied(rig.move_item("notes/a.md", "archive/a.md", None));
    applied(rig.media_write("media/clip.bin", 0, None));
    applied(rig.write("drafts/b.md", "a draft", None));
    let written = accepted(
        &rig,
        vec![
            node("person", "ada", display("Ada"), "n-ada"),
            node("component", "engine", json!([]), "n-engine"),
            edge(
                "owns",
                keyed("person", "ada"),
                keyed("component", "engine"),
                "e-owns",
            ),
        ],
    );
    let (ada, owns) = (written[0].0.clone(), written[2].0.clone());
    accepted(
        &rig,
        vec![node("person", "ada", display("Ada L."), "unused")],
    );
    accepted(&rig, vec![drop_item(&owns)]);
    accepted(&rig, vec![drop_item(&ada)]);
    applied(rig.delete("drafts/b.md", None));
    applied(rig.delete("media/clip.bin", None));
    History {
        rig,
        text,
        ada,
        owns,
    }
}

/// Whatever the page size, the pages taken one after another are the whole
/// feed: every change once, in log order, nothing between pages lost or
/// repeated, and no page larger than asked unless one record alone is.
#[test]
fn pages_of_any_size_hold_every_change_once_in_log_order() {
    let History { rig, .. } = history();
    let whole = page(&rig, None, None, None);
    let head = whole["head"].as_u64().unwrap();
    assert_eq!((head, whole["next"].as_u64().unwrap()), (17, 17));
    assert_eq!(whole["partial"], false);
    let all = whole["changes"].as_array().unwrap().clone();
    // Seventeen records, one of which changed three things.
    assert_eq!(all.len(), 19);
    let positions: Vec<u64> = all.iter().map(|change| shown(change).0).collect();
    assert!(positions.is_sorted(), "{positions:?}");
    assert_eq!(
        positions
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        (1..=head).collect(),
        "every record changed something, so every position is there"
    );

    for limit in 1..=7 {
        let (pages, count) = walked(&rig, 0, None, limit);
        assert_eq!(pages, all, "page size {limit}");
        // Sixteen records change one thing and one changes three, and a
        // page never splits a record.
        // Eleven records of one change, the record of three, five more of
        // one: at size 2 that is five pages of two, the eleventh alone
        // because the next does not fit, the three alone, two of two and
        // the last alone.
        let expected = match limit {
            1 => 17,
            2 => 10,
            3 => 7,
            4 => 5,
            5 | 6 => 4,
            _ => 3,
        };
        assert_eq!(count, expected, "page size {limit}");
    }
    // From the middle of the log on, the rest and nothing before it.
    let (rest, _) = walked(&rig, 9, None, 2);
    assert_eq!(rest, all[9..].to_vec());

    // The record with three changes makes a page of its own at any smaller
    // size, whole.
    let alone = page(&rig, Some(11), None, Some(2));
    assert_eq!(
        (
            alone["changes"].as_array().unwrap().len(),
            alone["next"].as_u64().unwrap()
        ),
        (3, 12)
    );
    // After a page was filled by smaller records, it is left for the next.
    let before = page(&rig, Some(10), None, Some(2));
    assert_eq!(
        (
            before["changes"].as_array().unwrap().len(),
            before["next"].as_u64().unwrap()
        ),
        (1, 11)
    );
}

/// Each change says what kind of thing it is about, how it changed, and
/// the address the thing had then.
#[test]
fn a_change_says_what_changed_how_and_where_it_was() {
    let History {
        rig,
        text,
        ada,
        owns,
    } = history();
    let all = page(&rig, None, None, None)["changes"]
        .as_array()
        .unwrap()
        .clone();
    let said: Vec<(u64, String, String)> = all.iter().map(shown).collect();
    let expected = [
        (1, "type", "declared"),
        (2, "type", "declared"),
        (3, "type", "declared"),
        (4, "type", "declared"),
        (5, "text", "created"),
        (6, "text", "appended"),
        (7, "text", "edited"),
        (8, "text", "written"),
        (9, "text", "moved"),
        (10, "media", "created"),
        (11, "text", "created"),
        (12, "node", "created"),
        (12, "node", "created"),
        (12, "edge", "created"),
        (13, "node", "written"),
        (14, "edge", "deleted"),
        (15, "node", "deleted"),
        (16, "text", "deleted"),
        (17, "media", "deleted"),
    ];
    assert_eq!(
        said,
        expected.map(|(at, kind, change)| (at, kind.to_owned(), change.to_owned()))
    );

    let at = |position: u64| -> Vec<&Value> {
        all.iter()
            .filter(|change| change["position"] == position)
            .collect()
    };
    // A declaration names its type and no item.
    assert_eq!(at(1)[0]["type"], "person");
    assert!(at(1)[0].get("item_id").is_none());
    // A text names its item, its version and the path it had then.
    for (position, version, path) in [
        (5, 1, "notes/a.md"),
        (8, 4, "notes/a.md"),
        (9, 5, "archive/a.md"),
    ] {
        let change = at(position)[0];
        assert_eq!(change["item_id"], json!(text));
        assert_eq!(
            (&change["version"], &change["path"]),
            (&json!(version), &json!(path))
        );
    }
    assert_eq!(at(5)[0]["by"]["subject"], "agent-a");
    assert_eq!(at(6)[0]["intent"], "tool:text_append");
    // A node names its type and key, an edge its type and its two ends,
    // and a deleted one still says what it was.
    let engine = at(12)[1]["item_id"].clone();
    for position in [12, 13, 15] {
        let change = at(position)[0];
        assert_eq!(change["item_id"], json!(ada));
        assert_eq!(
            (&change["type"], &change["key"]),
            (&json!("person"), &json!("ada"))
        );
    }
    for position in [12, 14] {
        let change = *at(position).last().unwrap();
        assert_eq!(change["item_id"], json!(owns));
        assert_eq!(change["type"], "owns");
        assert_eq!((&change["from"], &change["to"]), (&json!(ada), &engine));
    }
    assert_eq!(at(17)[0]["path"], "media/clip.bin");
    assert!(all.iter().all(|change| change.get("body").is_none()));
}

/// A text change lists the places it changed, where they are in the
/// version it made: the text put in, as a range of that version, or the
/// point where text was only taken out.
#[test]
fn a_text_change_lists_the_places_it_changed_in_its_own_version() {
    let History { rig, .. } = history();
    let all = page(&rig, None, None, None)["changes"]
        .as_array()
        .unwrap()
        .clone();
    let ranges = |position: u64| -> (Value, u64) {
        let change = all
            .iter()
            .find(|change| change["position"] == position)
            .unwrap();
        (
            change["ranges"].clone(),
            change["ranges_total"].as_u64().unwrap(),
        )
    };
    assert_eq!(ranges(5), (json!([]), 0), "a first version changed nothing");
    // The append put " four" at the end of "one two three".
    assert_eq!(ranges(6), (json!([{"start": 13, "end": 17}]), 1));
    // The edit left "# one 2 three": "# " at the head, "2" for "two", and
    // " four" taken out at the end.
    assert_eq!(
        ranges(7),
        (
            json!([{"start": 0, "end": 1}, {"start": 6, "end": 6}, {"before": 13}]),
            3
        )
    );
    // The whole write changed what is left after the common ends are cut.
    assert_eq!(ranges(8).1, 1);
    assert_eq!(ranges(9), (json!([]), 0), "a move changes no part");
    assert_eq!(ranges(10), (json!([]), 0), "a media item has no parts");

    // More places than a change lists are counted all the same.
    let rig = Rig::new();
    let body = "a.b.c.d.e.f.g.h.i.j.k.";
    let item = applied(rig.write("dots.md", body, None)).item_id;
    let edits: Vec<Value> = (0..11)
        .map(|index| json!({"range": {"start": index * 2 + 1, "end": index * 2 + 1}, "new_text": "!"}))
        .collect();
    applied(rig.edit(&item, 1, Value::Array(edits)));
    let edited = page(&rig, Some(1), None, None)["changes"][0].clone();
    assert_eq!(edited["ranges"].as_array().unwrap().len(), 8);
    assert_eq!(edited["ranges_total"], 11);
    assert_eq!(edited["ranges"][7], json!({"start": 15, "end": 15}));
}

/// A prefix keeps the text and media items under it. What it leaves out is
/// still looked at: the position moves past it.
#[test]
fn a_prefix_keeps_the_items_under_it_and_moves_past_the_rest() {
    let History { rig, .. } = history();
    let notes = page(&rig, None, Some("notes/"), None);
    let said: Vec<(u64, String, String)> = notes["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(shown)
        .collect();
    assert_eq!(
        said.iter()
            .map(|(at, _, change)| (*at, change.as_str()))
            .collect::<Vec<_>>(),
        [
            (5, "created"),
            (6, "appended"),
            (7, "edited"),
            (8, "written")
        ],
        "the move took it out from under the prefix"
    );
    assert_eq!(
        (notes["next"].as_u64(), notes["partial"].as_bool()),
        (Some(17), Some(false))
    );
    let media = page(&rig, None, Some("media/"), None);
    assert_eq!(
        media["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(shown)
            .collect::<Vec<_>>(),
        [
            (10, "media".to_owned(), "created".to_owned()),
            (17, "media".to_owned(), "deleted".to_owned())
        ]
    );
    let none = page(&rig, None, Some("nowhere/"), None);
    assert_eq!(none["changes"], json!([]));
    assert_eq!(
        none["next"], 17,
        "nothing under the prefix, and nothing left to look at"
    );
    let (paged, _) = walked(&rig, 0, Some("notes/"), 1);
    assert_eq!(&paged, notes["changes"].as_array().unwrap());
}

/// The edges of a read: at the head there is nothing yet; past it there is
/// no such position; a page over the ceiling is refused, not cut.
#[test]
fn a_position_past_the_head_and_a_page_over_the_ceiling_are_refused() {
    let History { rig, .. } = history();
    let ChangesResult::Served {
        changes: found,
        head,
        next,
        partial,
    } = serde_json::from_value(page(&rig, Some(17), None, None)).unwrap();
    assert!(found.is_empty() && !partial);
    assert_eq!((head.0, next.0), (17, 17));
    assert_eq!(refusal(&rig, Some(18), None), ErrorCode::InvalidRequest);
    assert_eq!(
        refusal(&rig, None, Some(CHANGES_LIMIT + 1)),
        ErrorCode::LimitTooLarge
    );
    assert_eq!(
        page(&rig, None, None, Some(CHANGES_LIMIT))["changes"]
            .as_array()
            .unwrap()
            .len(),
        19
    );
    let empty = Rig::new();
    let nothing = page(&empty, None, None, None);
    assert_eq!(
        (&nothing["head"], &nothing["next"], &nothing["changes"]),
        (&json!(0), &json!(0), &json!([]))
    );
}

/// One read looks at a bounded number of records, also when a prefix
/// leaves every one of them out: it answers with nothing found, the
/// position it got to and more to come, and the next read goes on from
/// there to the head. A read that went on until it found something, or
/// until the head, turns this red.
#[test]
fn a_read_looks_at_a_bounded_number_of_records_and_says_where_it_got_to() {
    let rig = Rig::new();
    let bound = common::wire(RECORDS_PER_READ);
    applied(rig.write("log.md", "start", None));
    for _ in 0..bound + 7 {
        applied(rig.append("log.md", "."));
    }
    let head = bound + 8;
    let first = page(&rig, None, Some("nowhere/"), None);
    assert_eq!(first["changes"], json!([]));
    assert_eq!(
        (
            first["next"].as_u64(),
            first["partial"].as_bool(),
            first["head"].as_u64()
        ),
        (Some(bound), Some(true), Some(head))
    );
    let second = page(&rig, Some(bound), Some("nowhere/"), None);
    assert_eq!(
        (second["next"].as_u64(), second["partial"].as_bool()),
        (Some(head), Some(false))
    );
    // Without the prefix the page fills first: the bound is not reached.
    let filled = page(&rig, None, None, None);
    assert_eq!(filled["changes"].as_array().unwrap().len(), 100);
    assert_eq!(filled["next"], 100);
    let (all, pages) = walked(&rig, 0, None, CHANGES_LIMIT);
    assert_eq!((common::wire(all.len()), pages), (head, 6));
}

/// A batch of two envelopes of different kinds is one position with two
/// changes, and each change says how its own envelope changed its item and
/// with what intent. Taking both from the batch's first envelope turns
/// this red.
#[test]
fn each_change_of_a_batch_is_told_by_the_envelope_that_made_it() {
    let rig = Rig::new();
    applied(rig.write("a.md", "one", None));
    applied(rig.write("b.md", "two", None));
    let append = rig.envelope(
        MutationKind::TextAppend,
        "a.md",
        Payload::TextAppend {
            addition: "!".to_owned(),
            derivation: None,
        },
        None,
        "tool:text_append",
    );
    let moved = rig.envelope(
        MutationKind::ItemMove,
        "b.md",
        Payload::Move { to: path("c.md") },
        None,
        "tool:item_move",
    );
    let answer = wait(rig.writer.settle(
        None,
        &Batch {
            envelopes: vec![append, moved],
        },
        &owner(),
    ));
    assert!(
        matches!(answer, engram_data::Answer::Applied { .. }),
        "{answer:?}"
    );
    let both = page(&rig, Some(2), None, None)["changes"]
        .as_array()
        .unwrap()
        .clone();
    let told: Vec<(u64, &str, &str, &str)> = both
        .iter()
        .map(|change| {
            (
                change["position"].as_u64().unwrap(),
                change["change"].as_str().unwrap(),
                change["path"].as_str().unwrap(),
                change["intent"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        told,
        [
            (3, "appended", "a.md", "tool:text_append"),
            (3, "moved", "c.md", "tool:item_move")
        ]
    );
}

/// Two declarations in one batch are two changes, each with the intent of
/// the envelope that declared its type. Taking the first declaration of
/// the batch for both turns this red.
#[test]
fn each_declaration_of_a_batch_is_told_by_its_own_envelope() {
    let rig = Rig::new();
    let mut person = declaration("person", json!({"form": "type", "kind": "node"}));
    person.attribution.intent = "declare person".to_owned();
    let mut place = declaration("place", json!({"form": "type", "kind": "node"}));
    place.attribution.intent = "declare place".to_owned();
    let answer = settle(&rig, vec![person, place]);
    assert!(
        matches!(answer, engram_data::Answer::Applied { .. }),
        "{answer:?}"
    );
    let both = page(&rig, None, None, None)["changes"]
        .as_array()
        .unwrap()
        .clone();
    let told: Vec<(u64, &str, &str, &str)> = both
        .iter()
        .map(|change| {
            (
                change["position"].as_u64().unwrap(),
                change["change"].as_str().unwrap(),
                change["type"].as_str().unwrap(),
                change["intent"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        told,
        [
            (1, "declared", "person", "declare person"),
            (1, "declared", "place", "declare place")
        ]
    );
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}
