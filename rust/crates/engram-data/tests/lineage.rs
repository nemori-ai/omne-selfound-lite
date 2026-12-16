//! Lineage reads: the state of a citation, and the two directions of
//! `item_lineage`.
//!
//! Properties guarded: P-4 (a citation's state is a function of the cited
//! version and the source's version list, nothing else), P-2 (the
//! provenance read back for a version is the provenance it was committed
//! with), P-9 (pages are bounded, `partial` and `next` are honest, and
//! following `next` reads every row once) and P-10 (an address another
//! tenant could know reads as `not_found`). The cells follow totalization
//! tables three and four. Each test names what turns it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::collections::BTreeSet;

use common::lineage::CitationState as ModelState;
use common::mem::{Rig, applied, item_id, path, version, wait};
use common::{Model, Outcome, SEEDS, STEPS, Vocabulary, generate};
use engram_conformance::writes::{CitationClaim, DerivationClaim};
use engram_contract::{
    CitationState, ItemLineageResult, LineageDirection, Origin, Position, TextReadResult,
};
use engram_data::lineage::{citation_state, item_lineage};
use engram_data::state::{Change, ItemEntry, ItemKind, VersionRow};
use engram_data::{Address, keys, read_text};

fn row(at: u64, change: Change) -> VersionRow {
    VersionRow {
        version: version(at),
        position: Position::from(at),
        change,
        path: path("a.md"),
        initiated_by: "agent-a".to_owned(),
        intent: "test".to_owned(),
        occurred_at: "unix:1".to_owned(),
        actor_kind: None,
        on_behalf_of: None,
        changed: None,
    }
}

/// The state of a citation of version `cited` of a source that went through
/// `changes`: judged from the cited row and the source's entry as a fold of
/// those changes leaves it.
fn judged(cited: u64, changes: &[Change]) -> Option<CitationState> {
    let rows: Vec<VersionRow> = changes
        .iter()
        .enumerate()
        .map(|(index, change)| row(u64::try_from(index).unwrap() + 1, *change))
        .collect();
    let last = rows.last().unwrap();
    let written = rows
        .iter()
        .rev()
        .find(|row| matches!(row.change, Change::Created | Change::Written))
        .unwrap();
    let source = ItemEntry {
        kind: ItemKind::Text,
        domain: "default".to_owned(),
        path: path("a.md"),
        version: last.version.clone(),
        deleted: last.change == Change::Deleted,
        written: written.version.clone(),
        media: None,
        derivations: Vec::new(),
        patches: 0,
        patch_bytes: 0,
    };
    let index = usize::try_from(cited - 1).unwrap();
    citation_state(rows.get(index), &source)
}

// ---- Table three: the state of one citation.

#[test]
fn nothing_after_the_cited_version_is_current() {
    assert_eq!(
        judged(2, &[Change::Created, Change::Written]),
        Some(CitationState::Current)
    );
}

#[test]
fn only_moves_after_the_cited_version_is_current() {
    assert_eq!(
        judged(1, &[Change::Created, Change::Moved, Change::Moved]),
        Some(CitationState::Current)
    );
}

#[test]
fn a_write_after_the_cited_version_is_stale() {
    for later in [
        vec![Change::Created, Change::Written],
        vec![
            Change::Created,
            Change::Moved,
            Change::Written,
            Change::Moved,
        ],
    ] {
        assert_eq!(judged(1, &later), Some(CitationState::Stale));
    }
}

#[test]
fn a_deleted_source_is_source_deleted_whether_or_not_it_was_written_first() {
    for later in [
        vec![Change::Created, Change::Deleted],
        vec![Change::Created, Change::Written, Change::Deleted],
        vec![Change::Created, Change::Moved, Change::Deleted],
    ] {
        assert_eq!(
            judged(1, &later),
            Some(CitationState::SourceDeleted),
            "{later:?}"
        );
    }
}

#[test]
fn a_citation_admission_never_accepts_has_no_state() {
    let list = [Change::Created, Change::Deleted];
    assert_eq!(judged(3, &list), None, "past the last version");
    assert_eq!(judged(2, &list), None, "the tombstone itself");
}

// ---- Table four, over the real commit path.

fn cite(item: &engram_contract::ItemId, at: u64) -> CitationClaim {
    CitationClaim {
        item_id: item.clone(),
        version: version(at),
        range: None,
        at: None,
    }
}

fn claim(kind: &str, sources: Vec<CitationClaim>) -> DerivationClaim {
    DerivationClaim {
        kind: kind.to_owned(),
        processor: "agent-a".to_owned(),
        sources,
    }
}

fn by_item(item: &engram_contract::ItemId, at: Option<u64>) -> Address {
    Address::Item {
        item_id: item.clone(),
        version: at.map(version),
    }
}

/// Served rows of one direction, or the outcome that was not served.
fn lineage(
    rig: &Rig,
    address: &Address,
    direction: LineageDirection,
    cursor: Option<&str>,
    limit: Option<u64>,
) -> ItemLineageResult {
    wait(item_lineage(
        &rig.reader().source(),
        address,
        direction,
        cursor,
        limit,
        None,
    ))
    .unwrap()
}

fn source_states(result: &ItemLineageResult) -> Vec<(String, u64, CitationState)> {
    match result {
        ItemLineageResult::Served {
            sources: Some(rows),
            derived: None,
            ..
        } => rows
            .iter()
            .map(|row| (row.item_id.to_string(), row.version.get(), row.state))
            .collect(),
        other => panic!("expected sources, got {other:?}"),
    }
}

fn derived_rows(result: &ItemLineageResult) -> Vec<(String, String, CitationState)> {
    match result {
        ItemLineageResult::Served {
            derived: Some(rows),
            sources: None,
            ..
        } => rows
            .iter()
            .map(|row| (row.item_id.to_string(), row.kind.clone(), row.state))
            .collect(),
        other => panic!("expected derived rows, got {other:?}"),
    }
}

/// A source `s` written twice, and `d` derived from its version 1.
fn derived_from_version_one(rig: &Rig) -> (engram_contract::ItemId, engram_contract::ItemId) {
    let s = applied(rig.write("s.md", "source one", None)).item_id;
    applied(rig.write("s.md", "source two", None));
    let d = applied(rig.write_claimed(
        "d.md",
        "derived",
        None,
        Some(claim("summary", vec![cite(&s, 1)])),
    ))
    .item_id;
    (s, d)
}

#[test]
fn sources_of_a_current_text_are_its_records_flattened_with_their_states() {
    let rig = Rig::new();
    let (s, d) = derived_from_version_one(&rig);
    let result = lineage(
        &rig,
        &Address::Path(path("d.md")),
        LineageDirection::Sources,
        None,
        None,
    );
    assert_eq!(
        source_states(&result),
        [(s.to_string(), 1, CitationState::Stale)]
    );
    let ItemLineageResult::Served {
        item_id,
        origin,
        total,
        partial,
        sources: Some(rows),
        ..
    } = result
    else {
        panic!("served");
    };
    assert_eq!(
        (item_id, origin, total, partial),
        (d, Origin::Derived, 1, false)
    );
    assert_eq!(rows[0].latest_version.get(), 2);
    assert_eq!(rows[0].source_path, Some(path("s.md")));
    assert_eq!(rows[0].kind, "summary");
}

#[test]
fn sources_of_an_original_text_or_media_are_empty() {
    let rig = Rig::new();
    applied(rig.write("plain.md", "plain", None));
    applied(rig.media_write("m.bin", 0, None));
    for at in ["plain.md", "m.bin"] {
        let result = lineage(
            &rig,
            &Address::Path(path(at)),
            LineageDirection::Sources,
            None,
            None,
        );
        let ItemLineageResult::Served {
            origin,
            total,
            sources,
            ..
        } = result
        else {
            panic!("served");
        };
        assert_eq!(
            (origin, total, sources.unwrap().len()),
            (Origin::Original, 0, 0),
            "{at}"
        );
    }
}

#[test]
fn sources_of_a_past_version_are_the_records_it_was_committed_with() {
    let rig = Rig::new();
    let (s, d) = derived_from_version_one(&rig);
    applied(rig.write("d.md", "overwritten without provenance", None));
    let past = lineage(
        &rig,
        &by_item(&d, Some(1)),
        LineageDirection::Sources,
        None,
        None,
    );
    assert_eq!(
        source_states(&past),
        [(s.to_string(), 1, CitationState::Stale)]
    );
    let now = lineage(
        &rig,
        &by_item(&d, None),
        LineageDirection::Sources,
        None,
        None,
    );
    assert_eq!(source_states(&now), []);
}

#[test]
fn sources_of_a_deleted_item_answer_deleted_and_its_past_versions_still_read() {
    let rig = Rig::new();
    let (s, d) = derived_from_version_one(&rig);
    applied(rig.delete("d.md", None));
    assert!(matches!(
        lineage(
            &rig,
            &by_item(&d, None),
            LineageDirection::Sources,
            None,
            None
        ),
        ItemLineageResult::Deleted { .. }
    ));
    assert!(matches!(
        lineage(
            &rig,
            &by_item(&d, Some(2)),
            LineageDirection::Sources,
            None,
            None
        ),
        ItemLineageResult::Deleted { .. }
    ));
    let past = lineage(
        &rig,
        &by_item(&d, Some(1)),
        LineageDirection::Sources,
        None,
        None,
    );
    assert_eq!(
        source_states(&past),
        [(s.to_string(), 1, CitationState::Stale)]
    );
}

#[test]
fn an_address_past_the_latest_version_or_unknown_is_not_found() {
    let rig = Rig::new();
    let (s, _) = derived_from_version_one(&rig);
    for direction in [LineageDirection::Sources, LineageDirection::Derived] {
        for address in [
            by_item(&s, Some(3)),
            by_item(&item_id("nobody"), None),
            Address::Path(path("nowhere.md")),
        ] {
            assert!(
                matches!(
                    lineage(&rig, &address, direction, None, None),
                    ItemLineageResult::NotFound { .. }
                ),
                "{address:?} {direction:?}"
            );
        }
    }
}

#[test]
fn derived_lists_each_current_record_that_cites_the_item() {
    let rig = Rig::new();
    let (s, d) = derived_from_version_one(&rig);
    let e = applied(rig.write_claimed(
        "e.md",
        "x",
        None,
        Some(claim("transcript", vec![cite(&s, 2)])),
    ))
    .item_id;
    let all = lineage(
        &rig,
        &Address::Path(path("s.md")),
        LineageDirection::Derived,
        None,
        None,
    );
    let mut expected = vec![
        (d.to_string(), "summary".to_owned(), CitationState::Stale),
        (
            e.to_string(),
            "transcript".to_owned(),
            CitationState::Current,
        ),
    ];
    expected.sort();
    assert_eq!(derived_rows(&all), expected);

    let at_one = lineage(
        &rig,
        &by_item(&s, Some(1)),
        LineageDirection::Derived,
        None,
        None,
    );
    assert_eq!(
        derived_rows(&at_one),
        [(d.to_string(), "summary".to_owned(), CitationState::Stale)]
    );
}

#[test]
fn a_derived_item_overwritten_without_provenance_or_deleted_drops_out() {
    let rig = Rig::new();
    let (s, _) = derived_from_version_one(&rig);
    applied(rig.write("d.md", "plain now", None));
    let after_write = lineage(
        &rig,
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        None,
    );
    assert_eq!(derived_rows(&after_write), []);

    applied(rig.write_claimed("e.md", "x", None, Some(claim("summary", vec![cite(&s, 2)]))));
    applied(rig.delete("e.md", None));
    let after_delete = lineage(
        &rig,
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        None,
    );
    assert_eq!(derived_rows(&after_delete), []);
}

#[test]
fn derived_of_a_deleted_source_still_answers_with_source_deleted() {
    let rig = Rig::new();
    let (s, d) = derived_from_version_one(&rig);
    applied(rig.delete("s.md", None));
    let rows = lineage(
        &rig,
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        None,
    );
    assert_eq!(
        derived_rows(&rows),
        [(
            d.to_string(),
            "summary".to_owned(),
            CitationState::SourceDeleted
        )]
    );
    let tombstone = lineage(
        &rig,
        &by_item(&s, Some(3)),
        LineageDirection::Derived,
        None,
        None,
    );
    assert_eq!(
        derived_rows(&tombstone),
        [],
        "nothing cites the tombstone itself"
    );
}

#[test]
fn one_derived_record_aggregates_its_citations_to_the_worse_state() {
    let rig = Rig::new();
    let s = applied(rig.write("s.md", "one", None)).item_id;
    applied(rig.write("s.md", "two", None));
    let both = claim("summary", vec![cite(&s, 2), cite(&s, 1)]);
    applied(rig.write_claimed("d.md", "x", None, Some(both)));
    let rows = lineage(
        &rig,
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        None,
    );
    let ItemLineageResult::Served {
        derived: Some(rows),
        ..
    } = rows
    else {
        panic!("served");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, CitationState::Stale);
    assert_eq!(rows[0].cites_total.get(), 2);
    assert_eq!(
        rows[0]
            .cites
            .iter()
            .map(|cite| cite.version.get())
            .collect::<Vec<_>>(),
        [2, 1]
    );
}

#[test]
fn a_derived_row_shows_at_most_five_cites_and_counts_them_all() {
    let rig = Rig::new();
    let s = applied(rig.write("s.md", "one", None)).item_id;
    applied(rig.write_claimed(
        "d.md",
        "x",
        None,
        Some(claim("summary", vec![cite(&s, 1); 7])),
    ));
    let rows = lineage(
        &rig,
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        None,
    );
    let ItemLineageResult::Served {
        derived: Some(rows),
        ..
    } = rows
    else {
        panic!("served");
    };
    assert_eq!((rows[0].cites.len(), rows[0].cites_total.get()), (5, 7));
}

// ---- P-9: pages.

/// Follow `next` from the first page; every row once, as many as `total`.
fn walk<T>(
    rig: &Rig,
    address: &Address,
    direction: LineageDirection,
    limit: u64,
    rows_of: impl Fn(&ItemLineageResult) -> Vec<T>,
) -> (Vec<T>, u64) {
    let mut cursor: Option<String> = None;
    let mut seen = Vec::new();
    loop {
        let page = lineage(rig, address, direction, cursor.as_deref(), Some(limit));
        let rows = rows_of(&page);
        let ItemLineageResult::Served {
            total,
            partial,
            next,
            ..
        } = page
        else {
            panic!("served");
        };
        assert!(
            rows.len() <= usize::try_from(limit).unwrap(),
            "a page holds at most limit rows"
        );
        assert_eq!(
            partial,
            next.is_some(),
            "partial exactly when there is a next"
        );
        seen.extend(rows);
        match next {
            Some(after) => cursor = Some(after),
            None => return (seen, total),
        }
    }
}

#[test]
fn following_next_reads_every_row_once_in_both_directions() {
    let rig = Rig::new();
    let s = applied(rig.write("s.md", "one", None)).item_id;
    let mut citers = BTreeSet::new();
    for n in 0..7 {
        let d = applied(rig.write_claimed(
            &format!("d{n}.md"),
            "x",
            None,
            Some(claim("summary", vec![cite(&s, 1); 3])),
        ))
        .item_id;
        // A second record on the same item: two rows for one citer.
        applied(rig.append_claimed(
            &format!("d{n}.md"),
            "y",
            Some(claim("note", vec![cite(&s, 1)])),
        ));
        citers.insert(d.to_string());
    }
    for limit in [1, 2, 3, 200] {
        let (rows, total) = walk(
            &rig,
            &by_item(&s, None),
            LineageDirection::Derived,
            limit,
            derived_rows,
        );
        assert_eq!(total, 14, "one row per citing record");
        assert_eq!(u64::try_from(rows.len()).unwrap(), total, "limit {limit}");
        let unique: BTreeSet<_> = rows
            .iter()
            .map(|(id, kind, _)| (id.clone(), kind.clone()))
            .collect();
        assert_eq!(unique.len(), rows.len(), "no row twice at limit {limit}");
        assert_eq!(
            rows.iter()
                .map(|(id, _, _)| id.clone())
                .collect::<BTreeSet<_>>(),
            citers
        );
    }

    let d0 = Address::Path(path("d0.md"));
    for limit in [1, 2, 200] {
        let (rows, total) = walk(&rig, &d0, LineageDirection::Sources, limit, source_states);
        assert_eq!(
            (u64::try_from(rows.len()).unwrap(), total),
            (4, 4),
            "limit {limit}"
        );
    }
}

#[test]
fn a_limit_over_the_ceiling_and_a_foreign_cursor_are_refused() {
    let rig = Rig::new();
    let (s, _) = derived_from_version_one(&rig);
    for (limit, cursor, code) in [
        (Some(201), None, engram_contract::ErrorCode::LimitTooLarge),
        (Some(0), None, engram_contract::ErrorCode::LimitTooLarge),
        (
            None,
            Some("not a cursor"),
            engram_contract::ErrorCode::InvalidRequest,
        ),
        (
            None,
            Some("d0/"),
            engram_contract::ErrorCode::InvalidRequest,
        ),
        (
            None,
            Some("dx/item-1"),
            engram_contract::ErrorCode::InvalidRequest,
        ),
        (None, Some("sx"), engram_contract::ErrorCode::InvalidRequest),
    ] {
        for direction in [LineageDirection::Sources, LineageDirection::Derived] {
            let error = wait(item_lineage(
                &rig.reader().source(),
                &by_item(&s, None),
                direction,
                cursor,
                limit,
                None,
            ))
            .unwrap_err();
            assert_eq!(error.code, code, "{limit:?} {cursor:?} {direction:?}");
        }
    }
}

/// A cursor one direction handed out does not resume the other.
#[test]
fn a_cursor_from_the_other_direction_is_refused() {
    let rig = Rig::new();
    let (s, _) = derived_from_version_one(&rig);
    for (cursor, direction) in [
        ("s0", LineageDirection::Derived),
        ("d0/item-1", LineageDirection::Sources),
    ] {
        let error = wait(item_lineage(
            &rig.reader().source(),
            &by_item(&s, None),
            direction,
            Some(cursor),
            None,
            None,
        ))
        .unwrap_err();
        assert_eq!(
            error.code,
            engram_contract::ErrorCode::InvalidRequest,
            "{cursor}"
        );
    }
}

#[test]
fn a_position_ahead_of_the_watermark_is_not_caught_up() {
    let rig = Rig::new();
    let (s, _) = derived_from_version_one(&rig);
    let result = wait(item_lineage(
        &rig.reader().source(),
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        None,
        Some(&Position::from(99u64)),
    ))
    .unwrap();
    assert!(matches!(result, ItemLineageResult::NotCaughtUp { .. }));

    // A token equal to the watermark has been reached.
    let reached = rig.view().watermark();
    let result = wait(item_lineage(
        &rig.reader().source(),
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        None,
        Some(&reached),
    ))
    .unwrap();
    assert!(
        matches!(result, ItemLineageResult::Served { .. }),
        "{result:?}"
    );
}

// ---- Read results carry where the text came from.

#[test]
fn a_text_read_says_whether_it_is_derived_and_how_many_sources_it_cites() {
    let rig = Rig::new();
    let (_, d) = derived_from_version_one(&rig);
    applied(rig.append_claimed(
        "d.md",
        "+",
        Some(claim("note", vec![cite(&d, 1), cite(&d, 1)])),
    ));
    let read = wait(read_text(
        &rig.reader().source(),
        &Address::Path(path("d.md")),
        None,
    ))
    .unwrap();
    let TextReadResult::Served {
        origin,
        sources_total,
        ..
    } = read
    else {
        panic!("served");
    };
    assert_eq!((origin, sources_total), (Origin::Derived, 3));

    applied(rig.write("d.md", "plain", None));
    let first = wait(read_text(
        &rig.reader().source(),
        &by_item(&d, Some(1)),
        None,
    ))
    .unwrap();
    let TextReadResult::Served {
        origin,
        sources_total,
        ..
    } = first
    else {
        panic!("served");
    };
    assert_eq!(
        (origin, sources_total),
        (Origin::Derived, 1),
        "version 1 keeps its provenance"
    );
    let now = wait(read_text(
        &rig.reader().source(),
        &Address::Path(path("d.md")),
        None,
    ))
    .unwrap();
    let TextReadResult::Served {
        origin,
        sources_total,
        ..
    } = now
    else {
        panic!("served");
    };
    assert_eq!((origin, sources_total), (Origin::Original, 0));
}

// ---- Against the reference model, over generated sequences.

/// After every step of every lineage sequence: each version ever committed
/// reads back the provenance it was committed with (P-2), and every
/// citation's state is the one the model computes from its version lists
/// (P-4). Answering a past version with the current provenance, or counting
/// a move as a write, turns this red.
#[test]
fn every_version_reads_back_its_provenance_and_every_state_matches_the_model() {
    for seed in 0..SEEDS {
        let rig = Rig::new();
        let mut model = Model::default();
        let mut ids: Vec<String> = Vec::new();
        for (step, op) in generate(seed, STEPS, Vocabulary::Lineage)
            .iter()
            .enumerate()
        {
            let result = rig.drive(&model, &ids, op);
            if let (
                Outcome::Applied { item, .. },
                engram_contract::SubmitResult::Applied { receipt },
            ) = (model.apply(op), &result)
                && item == ids.len()
            {
                ids.push(receipt.item_id.to_string());
            }
            let context = format!("seed {seed} step {step}");
            for (item, versions) in model.items.iter().enumerate() {
                for (index, committed) in versions.iter().enumerate() {
                    let at = u64::try_from(index).unwrap() + 1;
                    if committed.value.is_none() {
                        continue;
                    }
                    let read = lineage(
                        &rig,
                        &by_item(&item_id(&ids[item]), Some(at)),
                        LineageDirection::Sources,
                        None,
                        Some(200),
                    );
                    let got: Vec<(String, u64, CitationState)> = source_states(&read);
                    let expected: Vec<(String, u64, CitationState)> = committed
                        .provenance
                        .iter()
                        .flat_map(|record| &record.citations)
                        .map(|citation| {
                            let state = match model.citation_state(
                                citation.item,
                                citation.version,
                                citation.range,
                            ) {
                                Some(ModelState::Current) => CitationState::Current,
                                Some(ModelState::Stale) => CitationState::Stale,
                                Some(ModelState::SourceDeleted) => CitationState::SourceDeleted,
                                None => {
                                    panic!("{context}: the model admitted an ungrounded citation")
                                }
                            };
                            (ids[citation.item].clone(), citation.version, state)
                        })
                        .collect();
                    assert_eq!(got, expected, "{context}: item {item} version {at}");
                }
            }
        }
    }
}

/// Table three's unreachable row surfaces as `maintenance`, never as a
/// guessed state: a stored citation whose source has no version list can
/// only come from a damaged state.
#[test]
fn a_citation_whose_source_has_no_history_is_a_maintenance_error() {
    let rig = Rig::new();
    let (s, _) = derived_from_version_one(&rig);
    // The cited version 1 becomes a tombstone in the middle of the list.
    rig.states.rewrite(&keys::version(&s, 1), |stored| {
        let mut row: VersionRow = serde_json::from_slice(stored).unwrap();
        row.change = Change::Deleted;
        serde_json::to_vec(&row).unwrap()
    });
    for (address, direction) in [
        (Address::Path(path("d.md")), LineageDirection::Sources),
        (by_item(&s, None), LineageDirection::Derived),
    ] {
        let error = wait(item_lineage(
            &rig.reader().source(),
            &address,
            direction,
            None,
            None,
            None,
        ))
        .unwrap_err();
        assert_eq!(
            error.code,
            engram_contract::ErrorCode::Maintenance,
            "{direction:?}"
        );
    }
}

/// A write between two pages neither repeats nor skips a row that was there
/// on both sides of it: the cursor is the row's (citing item, record), not
/// its index. An index cursor skips a row once an earlier citer drops out.
#[test]
fn a_write_between_pages_neither_repeats_nor_skips_the_remaining_rows() {
    let rig = Rig::new();
    let s = applied(rig.write("s.md", "one", None)).item_id;
    for n in 0..6 {
        applied(rig.write_claimed(
            &format!("d{n}.md"),
            "x",
            None,
            Some(claim("summary", vec![cite(&s, 1)])),
        ));
    }
    let all = derived_rows(&lineage(
        &rig,
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        None,
    ));
    let first = lineage(
        &rig,
        &by_item(&s, None),
        LineageDirection::Derived,
        None,
        Some(3),
    );
    let ItemLineageResult::Served {
        next: Some(next), ..
    } = &first
    else {
        panic!("a first page with a next");
    };
    let seen = derived_rows(&first);
    assert_eq!(seen, all[..3]);

    // The first citer drops out: it is overwritten without provenance.
    let gone = rig.snapshot().items[&item_id(&seen[0].0)].path.to_string();
    applied(rig.write(&gone, "plain", None));

    let rest = derived_rows(&lineage(
        &rig,
        &by_item(&s, None),
        LineageDirection::Derived,
        Some(next),
        Some(10),
    ));
    assert_eq!(rest, all[3..], "the rows after the cursor, each once");
}
