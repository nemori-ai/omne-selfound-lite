//! Where a range of one version of a text is in a later one, and what that
//! makes of a citation.
//!
//! What these tests hold:
//!
//! - the four answers of a location: the range where it is now, holding the
//!   same bytes; changed, with the first version that touched it; not
//!   checked, with how far the check got; deleted;
//! - a range no version touched is carried to the same bytes, whatever was
//!   done around it, and a range a version touched is never given a place;
//! - a citation of a byte range of a text stays current while its range is
//!   untouched, says where the range is now, and is stale once it is
//!   touched; a citation of a whole version is judged as it always was.
//!
//! The negative controls: count ends that only meet as touching (an insert
//! beside a range reads as a change); leave out a version's changes (a
//! carried range lands on other bytes); judge a ranged citation by the
//! version alone (an untouched range reads stale).

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::Lcg;
use common::mem::{Rig, applied, version, wait};
use engram_conformance::writes::{CitationClaim, DerivationClaim};
use engram_contract::{
    ByteRange, ErrorCode, ItemId, ItemLineageResult, LineageDirection, TextReadResult,
};
use engram_data::lineage::item_lineage;
use engram_data::place::{LOCATE_VERSIONS, item_locate};
use engram_data::{Address, read};
use engram_kernel::{RangeUnit, SourceRange};
use serde_json::{Value, json};

fn range_of(body: &str, part: &str) -> ByteRange {
    assert_eq!(body.matches(part).count(), 1, "{part:?} names one place");
    let start = common::wire(body.find(part).unwrap());
    ByteRange {
        start,
        end: start + common::wire(part.len()) - 1,
    }
}

/// One location, as the wire carries it.
fn located(rig: &Rig, item: &ItemId, at: u64, range: &ByteRange, to: Option<u64>) -> Value {
    let to = to.map(version);
    let found = wait(item_locate(
        &rig.reader().source(),
        item,
        &version(at),
        range,
        to.as_ref(),
        None,
    ))
    .unwrap();
    serde_json::to_value(found).unwrap()
}

fn refusal(rig: &Rig, item: &ItemId, at: u64, range: &ByteRange, to: Option<u64>) -> ErrorCode {
    let to = to.map(version);
    wait(item_locate(
        &rig.reader().source(),
        item,
        &version(at),
        range,
        to.as_ref(),
        None,
    ))
    .unwrap_err()
    .code
}

/// The bytes of a range of one version.
fn bytes_at(rig: &Rig, item: &ItemId, at: u64, range: &Value) -> String {
    let address = Address::Item {
        item_id: item.clone(),
        version: Some(version(at)),
    };
    let read = wait(read::read_text_range(
        &rig.reader().source(),
        &address,
        range["start"].as_u64(),
        range["end"].as_u64(),
        None,
    ))
    .unwrap();
    match read {
        TextReadResult::Served { item, .. } => item.body,
        other => panic!("the range is not served: {other:?}"),
    }
}

fn replace(old_text: &str, new_text: &str) -> Value {
    json!([{"old_text": old_text, "new_text": new_text}])
}

const FIRST: &str = "alpha beta gamma delta";

/// A text at four versions: the head grown, a word in the middle changed,
/// then a line added at the end.
fn four_versions() -> (Rig, ItemId) {
    let rig = Rig::new();
    let item = applied(rig.write("a.md", FIRST, None)).item_id;
    applied(rig.edit(&item, 1, json!([{"before": 0, "new_text": "# title\n"}])));
    applied(rig.edit(&item, 2, replace("gamma", "GAMMA!")));
    applied(rig.append("a.md", "\nmore"));
    (rig, item)
}

/// The first two answers. A range nothing touched is where the changes
/// around it left it and holds the bytes it held; a range a version changed
/// has no place, and the answer names the first version that changed it.
#[test]
fn an_untouched_range_is_found_and_a_touched_one_names_who_touched_it() {
    let (rig, item) = four_versions();
    for (part, moved_by) in [("alpha", 8), ("beta", 8), ("delta", 9)] {
        let range = range_of(FIRST, part);
        let found = located(&rig, &item, 1, &range, None);
        assert_eq!(
            (&found["outcome"], &found["state"], &found["version"]),
            (&json!("served"), &json!("at"), &json!(4)),
            "{part}"
        );
        assert_eq!(
            found["range"],
            json!({"start": range.start + moved_by, "end": range.end + moved_by})
        );
        assert_eq!(bytes_at(&rig, &item, 4, &found["range"]), part);
        assert!(found.get("by_version").is_none());
    }
    // In between, to a version named: only what lay before it has moved it.
    let delta = range_of(FIRST, "delta");
    let found = located(&rig, &item, 1, &delta, Some(2));
    assert_eq!(
        (&found["state"], &found["version"]),
        (&json!("at"), &json!(2))
    );
    assert_eq!(bytes_at(&rig, &item, 2, &found["range"]), "delta");
    // To itself: the range as it was given.
    let found = located(&rig, &item, 3, &ByteRange { start: 0, end: 6 }, Some(3));
    assert_eq!(found["range"], json!({"start": 0, "end": 6}));

    for part in ["gamma", "beta gamma", "mma del", FIRST] {
        let found = located(&rig, &item, 1, &range_of(FIRST, part), None);
        assert_eq!(
            (&found["state"], &found["by_version"]),
            (&json!("changed"), &json!(3)),
            "{part}"
        );
        assert!(found.get("range").is_none() && found.get("version").is_none());
    }
    // Before the version that changed it, it is still where it was.
    let found = located(&rig, &item, 1, &range_of(FIRST, "gamma"), Some(2));
    assert_eq!(found["state"], "at");
}

/// Text put in at either end of a range is not part of it, and does not
/// change it; text put in between two of its bytes does.
#[test]
fn an_insert_beside_a_range_leaves_it_and_one_inside_it_changes_it() {
    let rig = Rig::new();
    let item = applied(rig.write("a.md", "one two three", None)).item_id;
    let two = range_of("one two three", "two");
    applied(rig.edit(&item, 1, json!([{"before": two.start, "new_text": "<"}])));
    applied(rig.edit(&item, 2, json!([{"before": two.end + 2, "new_text": ">"}])));
    let found = located(&rig, &item, 1, &two, None);
    assert_eq!(found["state"], "at");
    assert_eq!(bytes_at(&rig, &item, 3, &found["range"]), "two");
    applied(rig.edit(
        &item,
        3,
        json!([{"before": two.start + 2, "new_text": "-"}]),
    ));
    let found = located(&rig, &item, 1, &two, None);
    assert_eq!(
        (&found["state"], &found["by_version"]),
        (&json!("changed"), &json!(4))
    );
}

/// The other two answers, and the refusals. More versions between than one
/// call checks: how far it got and where the range is there, to go on
/// from. A deleted item: deleted, and the range still reads where it was.
#[test]
fn a_range_too_far_back_is_not_checked_and_a_deleted_item_is_deleted() {
    let rig = Rig::new();
    let item = applied(rig.write("a.md", "keep this. ", None)).item_id;
    let keep = range_of("keep this. ", "keep");
    for done in 0..LOCATE_VERSIONS + 4 {
        applied(rig.edit(&item, 1 + done, json!([{"before": 0, "new_text": "."}])));
    }
    let latest = LOCATE_VERSIONS + 5;
    let found = located(&rig, &item, 1, &keep, None);
    let through = 1 + LOCATE_VERSIONS;
    assert_eq!(
        (&found["state"], &found["through_version"]),
        (&json!("unchecked"), &json!(through))
    );
    assert!(found.get("version").is_none());
    assert_eq!(bytes_at(&rig, &item, through, &found["range"]), "keep");
    // Going on from there, with the range it gave, reaches the end.
    let onward: ByteRange = serde_json::from_value(found["range"].clone()).unwrap();
    let found = located(&rig, &item, through, &onward, None);
    assert_eq!(
        (&found["state"], &found["version"]),
        (&json!("at"), &json!(latest))
    );
    assert_eq!(bytes_at(&rig, &item, latest, &found["range"]), "keep");
    // A version inside the bound is checked through.
    assert_eq!(located(&rig, &item, 1, &keep, Some(through))["state"], "at");

    applied(rig.delete("a.md", None));
    let found = located(&rig, &item, 1, &keep, None);
    assert_eq!(found["state"], "deleted");
    assert!(found.get("range").is_none());
    assert_eq!(
        bytes_at(&rig, &item, 1, &json!({"start": 0, "end": 3})),
        "keep"
    );
    // To a version it had before the deletion, the answer is as before.
    assert_eq!(located(&rig, &item, 1, &keep, Some(3))["state"], "at");

    let (rig, item) = four_versions();
    let whole = ByteRange { start: 0, end: 4 };
    let unknown = ItemId::try_from("no-such-item").unwrap();
    assert_eq!(
        located(&rig, &unknown, 1, &whole, None)["outcome"],
        "not_found"
    );
    assert_eq!(
        located(&rig, &item, 9, &whole, None)["outcome"],
        "not_found"
    );
    assert_eq!(
        located(&rig, &item, 1, &whole, Some(9))["outcome"],
        "not_found"
    );
    let past_the_end = ByteRange { start: 0, end: 99 };
    assert_eq!(
        refusal(&rig, &item, 1, &past_the_end, None),
        ErrorCode::RangeInvalid
    );
    assert_eq!(
        refusal(&rig, &item, 3, &whole, Some(2)),
        ErrorCode::InvalidRequest
    );
    let media = applied(rig.media_write("clip.bin", 0, None)).item_id;
    assert_eq!(refusal(&rig, &media, 1, &whole, None), ErrorCode::WrongKind);
}

const WORDS: [&str; 8] = [
    "harbor ", "tide ", "灯塔 ", "bell ", "é ", "north ", "— ", "rope\n",
];

fn words(rng: &mut Lcg, count: u64) -> String {
    (0..count)
        .map(|_| WORDS[usize::try_from(rng.below(8)).unwrap()])
        .collect()
}

/// Whatever is done to a text, a range of an earlier version that a
/// location finds holds the bytes it held, and one it does not find was
/// changed by the version it names: before that version it is still found.
#[test]
fn a_located_range_holds_the_bytes_it_held_whatever_was_done_around_it() {
    let (mut found_at, mut changed) = (0, 0);
    for seed in 0..12 {
        let mut rng = Lcg::new(seed);
        let rig = Rig::new();
        let first = words(&mut rng, 30);
        let item = applied(rig.write("doc.md", &first, None)).item_id;
        let mut bodies = vec![first];
        for _ in 0..40 {
            let current = bodies.last().unwrap().clone();
            let starts: Vec<usize> = current.char_indices().map(|(at, _)| at).collect();
            let at = starts[usize::try_from(rng.below(common::wire(starts.len()))).unwrap()];
            let span = usize::try_from(rng.below(3)).unwrap();
            let end = starts
                .iter()
                .copied()
                .filter(|start| *start >= at)
                .nth(span)
                .unwrap_or(current.len());
            let count = rng.below(3);
            let text = words(&mut rng, count);
            let body = format!("{}{text}{}", &current[..at], &current[end..]);
            if body == current {
                continue;
            }
            let edits = if end == at {
                json!([{"before": at, "new_text": text}])
            } else {
                json!([{"range": {"start": at, "end": end - 1}, "new_text": text}])
            };
            applied(rig.edit(&item, common::wire(bodies.len()), edits));
            bodies.push(body);
        }
        let latest = common::wire(bodies.len());
        for (index, body) in bodies.iter().enumerate().step_by(5) {
            let from = common::wire(index) + 1;
            let starts: Vec<usize> = body.char_indices().map(|(at, _)| at).collect();
            for window in starts.windows(4).step_by(7) {
                let range = ByteRange {
                    start: common::wire(window[0]),
                    end: common::wire(window[3]) - 1,
                };
                let held = &body[window[0]..window[3]];
                let found = located(&rig, &item, from, &range, None);
                if found["state"] == "at" {
                    assert_eq!(bytes_at(&rig, &item, latest, &found["range"]), held);
                    found_at += 1;
                } else {
                    let by = found["by_version"].as_u64().unwrap();
                    assert!(by > from && by <= latest, "seed {seed}");
                    let before = located(&rig, &item, from, &range, Some(by - 1));
                    assert_eq!(before["state"], "at", "seed {seed}: untouched before {by}");
                    assert_eq!(bytes_at(&rig, &item, by - 1, &before["range"]), held);
                    changed += 1;
                }
            }
        }
    }
    assert!(
        found_at > 300 && changed > 300,
        "{found_at} found, {changed} changed"
    );
}

// --- what a location makes of a citation ------------------------------------------------

fn cite(source: &ItemId, at: u64, range: Option<&ByteRange>) -> DerivationClaim {
    DerivationClaim {
        kind: "summary".to_owned(),
        processor: "agent-a".to_owned(),
        sources: vec![CitationClaim {
            item_id: source.clone(),
            version: version(at),
            range: range
                .map(|range| SourceRange::new(RangeUnit::Bytes, range.start, range.end).unwrap()),
            at: None,
        }],
    }
}

/// The sources of the text at `path`, as the wire carries them.
fn sources(rig: &Rig, path: &str) -> Vec<Value> {
    let address = Address::Path(common::mem::path(path));
    let listed = wait(item_lineage(
        &rig.reader().source(),
        &address,
        LineageDirection::Sources,
        None,
        None,
        None,
    ))
    .unwrap();
    assert!(
        matches!(listed, ItemLineageResult::Served { .. }),
        "{listed:?}"
    );
    serde_json::to_value(listed).unwrap()["sources"]
        .as_array()
        .unwrap()
        .clone()
}

/// A citation of a byte range of a text is about those bytes. While no
/// version has touched them it is current and says where they are now;
/// once one has, it is stale and says no place. A citation of the whole
/// version is stale as soon as the text is written again, as before.
#[test]
fn a_citation_of_a_range_is_current_until_its_range_is_touched() {
    let (rig, source) = four_versions();
    let beta = range_of(FIRST, "beta");
    let gamma = range_of(FIRST, "gamma");
    applied(rig.write_claimed(
        "d/beta.md",
        "about beta",
        None,
        Some(cite(&source, 1, Some(&beta))),
    ));
    applied(rig.write_claimed(
        "d/gamma.md",
        "about gamma",
        None,
        Some(cite(&source, 1, Some(&gamma))),
    ));
    applied(rig.write_claimed(
        "d/whole.md",
        "about it all",
        None,
        Some(cite(&source, 1, None)),
    ));
    applied(rig.write_claimed(
        "d/latest.md",
        "fresh",
        None,
        Some(cite(&source, 4, Some(&beta))),
    ));

    let [row] = &sources(&rig, "d/beta.md")[..] else {
        panic!("one source");
    };
    assert_eq!(
        (&row["state"], &row["latest_version"]),
        (&json!("current"), &json!(4))
    );
    assert_eq!(
        row["range"],
        json!({"unit": "bytes", "start": beta.start, "end": beta.end})
    );
    assert_eq!(
        row["range_now"],
        json!({"unit": "bytes", "start": beta.start + 8, "end": beta.end + 8})
    );
    assert_eq!(bytes_at(&rig, &source, 4, &row["range_now"]), "beta");

    let [row] = &sources(&rig, "d/gamma.md")[..] else {
        panic!("one source");
    };
    assert_eq!(row["state"], "stale");
    assert!(row.get("range_now").is_none());
    let [row] = &sources(&rig, "d/whole.md")[..] else {
        panic!("one source");
    };
    assert_eq!(row["state"], "stale", "a citation of the whole version");
    assert!(row.get("range_now").is_none());
    // Nothing happened since the cited version: the range is where it was.
    let [row] = &sources(&rig, "d/latest.md")[..] else {
        panic!("one source");
    };
    assert_eq!(row["state"], "current");
    assert_eq!(row["range_now"], row["range"]);

    // The range is touched: stale. The source is deleted: source deleted.
    applied(rig.edit(&source, 4, replace("beta", "BETA")));
    assert_eq!(sources(&rig, "d/beta.md")[0]["state"], "stale");
    assert!(sources(&rig, "d/beta.md")[0].get("range_now").is_none());
    applied(rig.delete("a.md", None));
    for path in ["d/beta.md", "d/gamma.md", "d/whole.md", "d/latest.md"] {
        let row = &sources(&rig, path)[0];
        assert_eq!(row["state"], "source_deleted", "{path}");
        assert!(row.get("range_now").is_none());
    }
}

/// Only the bytes of a text are followed. A citation of bytes of a media
/// item is judged by the whole item, and its row says nothing of where the
/// bytes are now.
#[test]
fn a_citation_of_bytes_of_a_media_item_is_judged_by_the_whole_item() {
    let rig = Rig::new();
    let media = applied(rig.media_write("m.bin", 0, None)).item_id;
    let head = ByteRange { start: 0, end: 3 };
    applied(rig.write_claimed(
        "d.md",
        "from the file",
        None,
        Some(cite(&media, 1, Some(&head))),
    ));
    let row = &sources(&rig, "d.md")[0];
    assert_eq!(row["state"], "current");
    assert!(row.get("range_now").is_none());

    applied(rig.media_write("m.bin", 1, None));
    let row = &sources(&rig, "d.md")[0];
    assert_eq!(row["state"], "stale");
    assert!(row.get("range_now").is_none());
}

/// A range followed across more versions than one read checks is called
/// stale: the reader is told to look, not that nothing happened.
#[test]
fn a_citation_too_far_back_to_follow_is_stale() {
    let rig = Rig::new();
    let source = applied(rig.write("a.md", "keep this. ", None)).item_id;
    let keep = range_of("keep this. ", "keep");
    applied(rig.write_claimed("d.md", "kept", None, Some(cite(&source, 1, Some(&keep)))));
    for _ in 0..LOCATE_VERSIONS {
        applied(rig.append("a.md", "."));
    }
    assert_eq!(sources(&rig, "d.md")[0]["state"], "current");
    applied(rig.append("a.md", "."));
    let row = &sources(&rig, "d.md")[0];
    assert_eq!(row["state"], "stale");
    assert!(row.get("range_now").is_none());
}
