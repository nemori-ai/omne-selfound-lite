//! Every way current state is read, against the reference model.
//!
//! Property guarded: after any sequence of writes, each kind of read the
//! data plane makes of current state answers what the model says: an item
//! by its id, a text's body, the item at a path, the paths under a prefix
//! page by page, an item's versions newest first below a bound, and the
//! items that cite a source. The reads go through the key ranges and the
//! decoders the read face uses, on the state the real commit path folded.
//!
//! The comparison can turn red: each of six defects, put into the state
//! backend one at a time, makes it disagree with the model.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::everything;

use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use common::mem::{MemStates, Rig, StateFault, applied, item_id, path, version, wait};
use common::{Change, Model, Outcome, PATHS, STEPS, Value, Vocabulary, generate, wire};
use engram_conformance::writes::{CitationClaim, DerivationClaim};
use engram_contract::{
    ItemLineageResult, ItemListResult, LineageDirection, SearchResult, SubmitResult,
};
use engram_data::lineage::item_lineage;
use engram_data::ports::StateView;
use engram_data::search::{LiteralQuery, search_literal};
use engram_data::{Address, keys, list_items, state};

/// How many sequences one run plays.
const SEEDS: u64 = 24;

/// Play one generated sequence on a rig over `states` and compare every
/// kind of read with the model as it goes.
fn play(seed: u64, states: MemStates) {
    let rig = Rig::on(states, 1024);
    let mut model = Model::default();
    // Model item number to the item id the committer minted for it.
    let mut ids: Vec<String> = Vec::new();
    let ops = generate(seed, STEPS, Vocabulary::Lineage);
    for (step, op) in ops.iter().enumerate() {
        let result = rig.drive(&model, &ids, op);
        let expected = model.apply(op);
        let context = format!("seed {seed} step {step} {op:?}");
        match (&result, &expected) {
            (SubmitResult::Applied { receipt }, Outcome::Applied { item, .. }) => {
                if *item == ids.len() {
                    ids.push(receipt.item_id.to_string());
                }
            }
            (SubmitResult::Unchanged { .. }, Outcome::Unchanged { .. })
            | (SubmitResult::Rejected { .. }, Outcome::Rejected(_)) => {}
            other => panic!("{context}: {other:?}"),
        }
        if step % 6 == 5 || step + 1 == ops.len() {
            let view = rig.view();
            compare(view.as_ref(), &model, &ids, &context);
        }
    }
}

fn compare(view: &dyn StateView, model: &Model, ids: &[String], context: &str) {
    assert_eq!(view.watermark().0, wire(positions(model)), "{context}");
    for (item, versions) in model.items.iter().enumerate() {
        let id = item_id(&ids[item]);
        let latest = versions.last().unwrap();

        // By id.
        let entry = wait(state::item(view, &id)).unwrap().unwrap();
        assert_eq!(entry.version.get(), wire(versions.len()), "{context}");
        assert_eq!(entry.deleted, latest.change == Change::Deleted, "{context}");
        assert_eq!(entry.path.to_string(), latest.path, "{context}");

        // The body of a text; nothing for media and for a deleted item.
        let body = match &latest.value {
            Some(Value::Text(body)) => Some(body.clone()),
            _ => None,
        };
        assert_eq!(wait(state::body(view, &id)).unwrap(), body, "{context}");

        // Versions, newest first, below a bound, at most a limit.
        let count = wire(versions.len());
        for before in [None, Some(1), Some(count), Some(count + 1)] {
            for limit in [1usize, 2, 64] {
                let rows = wait(state::versions_before(view, &id, before, limit)).unwrap();
                let numbers: Vec<u64> = rows.iter().map(|row| row.version.get()).collect();
                let top = before.map_or(count, |bound| bound - 1);
                let expected: Vec<u64> = (1..=top).rev().take(limit).collect();
                assert_eq!(
                    numbers, expected,
                    "{context}: before {before:?} limit {limit}"
                );
            }
        }

        // Who cites it, in id order.
        let citers: Vec<String> = wait(state::scan_all(view, keys::citers(&id, None)))
            .unwrap()
            .iter()
            .map(|(key, _)| keys::cited_of(key).unwrap().1.to_string())
            .collect();
        let expected: BTreeSet<String> = model
            .derived_by(item, None)
            .into_iter()
            .map(|citer| ids[citer].clone())
            .collect();
        assert_eq!(
            citers,
            expected.into_iter().collect::<Vec<_>>(),
            "{context}"
        );
    }

    // By path.
    for at in PATHS {
        let found = wait(state::at_path(view, "default", &path(at)))
            .unwrap()
            .map(|entry| (entry.item_id.to_string(), entry.version.get()));
        let expected = model
            .paths
            .get(at)
            .map(|item| (ids[*item].clone(), model.latest(*item)));
        assert_eq!(found, expected, "{context}: {at}");
    }

    // The paths under a prefix, page by page.
    for prefix in ["", "dir/", "a", "dir/d.md", "z"] {
        let expected: Vec<String> = model
            .paths
            .keys()
            .filter(|at| at.starts_with(prefix))
            .map(|at| (*at).to_owned())
            .collect();
        for limit in [1u64, 3] {
            assert_eq!(
                listed(view, prefix, limit, expected.len()),
                expected,
                "{context}: prefix {prefix:?} limit {limit}"
            );
        }
    }
}

/// How many positions the model's history takes: one per accepted change.
fn positions(model: &Model) -> usize {
    model.items.iter().map(Vec::len).sum()
}

/// Every path a listing of `prefix` answers, following its cursor to the
/// end. Each page must report the same total.
fn listed(view: &dyn StateView, prefix: &str, limit: u64, total: usize) -> Vec<String> {
    let mut paths = Vec::new();
    let mut cursor = None;
    loop {
        let page = wait(list_items(
            view,
            everything(),
            prefix,
            None,
            cursor.as_ref(),
            Some(limit),
            None,
        ))
        .unwrap();
        let ItemListResult::Served {
            items,
            total: reported,
            next,
            ..
        } = page
        else {
            panic!("expected served, got {page:?}");
        };
        assert_eq!(reported, wire(total), "prefix {prefix:?}");
        assert!(wire(items.len()) <= limit, "a page over its limit");
        paths.extend(items.iter().map(|item| item.path.to_string()));
        match next {
            Some(next) => cursor = Some(next),
            None => return paths,
        }
        assert!(paths.len() <= total, "a listing that does not end");
    }
}

#[test]
fn every_kind_of_read_agrees_with_the_model() {
    for seed in 0..SEEDS {
        play(seed, MemStates::default());
    }
}

/// Whether some sequence shows the model and a backend with `fault` apart.
fn noticed(fault: StateFault) -> bool {
    (0..SEEDS).any(|seed| {
        catch_unwind(AssertUnwindSafe(|| play(seed, MemStates::faulty(fault)))).is_err()
    })
}

/// The comparison above notices a backend that breaks the port: a delete
/// that is skipped, a scan that drops its last key, ignores its direction
/// or takes its end in, a put that keeps the old value, and a watermark
/// left behind its writes.
#[test]
fn a_broken_backend_is_noticed_by_the_reads() {
    for fault in [
        StateFault::DeleteSkipped,
        StateFault::ScanDropsLast,
        StateFault::ScanIgnoresDirection,
        StateFault::ScanIncludesEnd,
        StateFault::PutKeepsOld,
        StateFault::WatermarkNotWritten,
    ] {
        assert!(noticed(fault), "{fault:?} went unnoticed");
    }
}

/// More entries than one step of a scan asks the state for.
const MANY: usize = 700;

/// A read that walks a family does so a page of keys at a time, and the
/// pages join without a gap or a repeat: a listing, a literal search and a
/// lineage over more entries than one page answer all of them. Resuming a
/// page at its last key again, or from the start, turns this red.
#[test]
fn a_read_longer_than_one_scan_page_is_whole() {
    let rig = Rig::new();
    let source = applied(rig.write("source.md", "the source", None)).item_id;
    let cites_source = DerivationClaim {
        kind: "summary".to_owned(),
        processor: "agent-a".to_owned(),
        sources: vec![CitationClaim {
            item_id: source.clone(),
            version: version(1),
            range: None,
            at: None,
        }],
    };
    let expected: Vec<String> = (0..MANY).map(|n| format!("many/{n:04}.md")).collect();
    for at in &expected {
        applied(rig.write_claimed(at, "needle", None, Some(cites_source.clone())));
    }
    // A path outside the prefix on each side of it.
    applied(rig.write("manz.md", "needle", None));
    applied(rig.write("mam.md", "needle", None));

    let reader = rig.reader();
    let source_of_reads = reader.source();
    let view = source_of_reads.view;
    assert_eq!(listed(view, "many/", 200, MANY), expected);

    let found = wait(search_literal(
        view,
        everything(),
        &LiteralQuery {
            text: "needle".to_owned(),
            prefix: Some(path("many/")),
            origin: None,
            cursor: None,
            limit: 1,
        },
        None,
    ))
    .unwrap();
    let SearchResult::Served { total, hits, .. } = found else {
        panic!("expected served, got {found:?}");
    };
    assert_eq!(total, wire(MANY), "one hit per text under the prefix");
    assert_eq!(hits[0].path.to_string(), expected[0]);

    let mut citers = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = wait(item_lineage(
            &source_of_reads,
            &Address::Item {
                item_id: source.clone(),
                version: None,
            },
            LineageDirection::Derived,
            cursor.as_deref(),
            Some(200),
            None,
        ))
        .unwrap();
        let ItemLineageResult::Served {
            derived: Some(rows),
            total,
            next,
            ..
        } = page
        else {
            panic!("expected derived rows, got {page:?}");
        };
        assert_eq!(total, wire(MANY), "every citing record is counted");
        citers.extend(
            rows.iter()
                .map(|row| row.path.as_ref().unwrap().to_string()),
        );
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
        assert!(citers.len() <= MANY, "a lineage that does not end");
    }
    citers.sort();
    assert_eq!(citers, expected);
}
