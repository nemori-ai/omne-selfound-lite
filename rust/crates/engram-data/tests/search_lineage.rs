//! Search by origin, and hits that point back to their sources.
//!
//! Properties guarded: P-8 for the literal scan (a filtered search returns
//! only that origin and `total` counts the same filter), and P-7 (a hit on a
//! derived text carries the citations whose governed range meets the hit,
//! at most five with their total, each with its state; the hit's own address
//! stays the derived item's). The cells follow totalization table five.
//! Filtering after counting, returning every citation of the item, or
//! ignoring the record's span when a citation has no `at` turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::everything;

use common::mem::{Rig, applied, version, wait};
use engram_conformance::writes::{CitationClaim, DerivationClaim};
use engram_contract::{CitationState, Origin, SearchHit, SearchResult};
use engram_data::{LiteralQuery, search_literal};
use engram_kernel::{ByteSpan, RangeUnit, SourceRange};

fn literal(rig: &Rig, text: &str, origin: Option<Origin>) -> (Vec<SearchHit>, u64) {
    let result = wait(search_literal(
        rig.view().as_ref(),
        everything(),
        &LiteralQuery {
            text: text.to_owned(),
            prefix: None,
            origin,
            cursor: None,
            limit: 50,
        },
        None,
    ))
    .unwrap();
    let SearchResult::Served { hits, total, .. } = result else {
        panic!("served: {result:?}");
    };
    (hits, total)
}

fn cite_ms(
    item: &engram_contract::ItemId,
    start: u64,
    end: u64,
    at: Option<(u64, u64)>,
) -> CitationClaim {
    CitationClaim {
        item_id: item.clone(),
        version: version(1),
        range: Some(SourceRange::new(RangeUnit::Ms, start, end).unwrap()),
        at: at.map(|(from, to)| ByteSpan::new(from, to).unwrap()),
    }
}

fn claim(sources: Vec<CitationClaim>) -> DerivationClaim {
    DerivationClaim {
        kind: "transcript".to_owned(),
        processor: "agent-a".to_owned(),
        sources,
    }
}

/// Three original texts and two derived ones share the word "harbor".
fn mixed() -> Rig {
    let rig = Rig::new();
    let source = applied(rig.media_write("src.bin", 0, None)).item_id;
    for at in ["o1.md", "o2.md", "o3.md"] {
        applied(rig.write(at, "the harbor at dawn", None));
    }
    for at in ["d1.md", "d2.md"] {
        applied(rig.write_claimed(
            at,
            "harbor transcript",
            None,
            Some(claim(vec![cite_ms(&source, 0, 9, None)])),
        ));
    }
    rig
}

#[test]
fn each_origin_returns_only_itself_and_the_totals_add_up() {
    let rig = mixed();
    let totals = [None, Some(Origin::Original), Some(Origin::Derived)]
        .map(|origin| literal(&rig, "harbor", origin).1);
    assert_eq!(totals, [5, 3, 2]);
    let (derived, _) = literal(&rig, "harbor", Some(Origin::Derived));
    assert!(
        derived.iter().all(|hit| hit.path.starts_with('d')),
        "{derived:?}"
    );
}

#[test]
fn a_derived_text_overwritten_without_provenance_counts_as_original() {
    let rig = mixed();
    applied(rig.write("d1.md", "harbor, plainly", None));
    let totals = [None, Some(Origin::Original), Some(Origin::Derived)]
        .map(|origin| literal(&rig, "harbor", origin).1);
    assert_eq!(totals, [5, 4, 1]);
}

#[test]
fn a_hit_on_an_original_text_carries_no_provenance() {
    let rig = mixed();
    let (hits, _) = literal(&rig, "harbor", Some(Origin::Original));
    assert!(hits.iter().all(|hit| hit.derived_from.is_none()));
}

/// A transcript in three paragraphs, each citing its own stretch of the
/// recording; a hit in the second paragraph carries only the second
/// citation, and keeps the transcript's own address.
#[test]
fn a_hit_carries_only_the_citations_whose_range_meets_it() {
    let rig = Rig::new();
    let recording = applied(rig.media_write("rec.bin", 0, None)).item_id;
    let body = "first part\n\nsecond part about lanterns\n\nthird part";
    let second = body.find("second").unwrap();
    let second_end = body.find("\n\nthird").unwrap() - 1;
    let third = body.find("third").unwrap();
    let wide = |n: usize| u64::try_from(n).unwrap();
    let derived = applied(rig.write_claimed(
        "transcript.md",
        body,
        None,
        Some(claim(vec![
            cite_ms(&recording, 0, 999, Some((0, 9))),
            cite_ms(
                &recording,
                1000,
                1999,
                Some((wide(second), wide(second_end))),
            ),
            cite_ms(
                &recording,
                2000,
                2999,
                Some((wide(third), wide(body.len() - 1))),
            ),
        ])),
    ))
    .item_id;

    let (hits, total) = literal(&rig, "lanterns", None);
    assert_eq!(total, 1);
    let hit = &hits[0];
    assert_eq!(
        hit.item_id, derived,
        "the hit's address is the transcript's"
    );
    let sources = hit.derived_from.as_ref().unwrap();
    assert_eq!(sources.total, 1);
    assert_eq!(sources.sources.len(), 1);
    let cited = &sources.sources[0];
    assert_eq!(cited.item_id, recording);
    assert_eq!(cited.version.get(), 1);
    assert_eq!(
        cited.range.as_ref().map(|range| (range.start, range.end)),
        Some((1000, 1999))
    );
    assert_eq!(cited.state, CitationState::Current);
}

#[test]
fn a_citation_without_at_governs_its_whole_record() {
    let rig = Rig::new();
    let recording = applied(rig.media_write("rec.bin", 0, None)).item_id;
    applied(rig.write_claimed(
        "t.md",
        "lanterns at night",
        None,
        Some(claim(vec![cite_ms(&recording, 0, 9, None)])),
    ));
    // The appended paragraph has a record of its own.
    applied(rig.append_claimed(
        "t.md",
        "\n\nharbor bells",
        Some(claim(vec![cite_ms(&recording, 10, 19, None)])),
    ));
    let (hits, _) = literal(&rig, "bells", None);
    let sources = hits[0].derived_from.as_ref().unwrap();
    assert_eq!(
        sources
            .sources
            .iter()
            .map(|cited| cited.range.as_ref().unwrap().start)
            .collect::<Vec<_>>(),
        [10],
        "only the appended record governs the second paragraph"
    );
}

#[test]
fn a_hit_on_a_stretch_no_citation_governs_carries_an_empty_list() {
    let rig = Rig::new();
    let recording = applied(rig.media_write("rec.bin", 0, None)).item_id;
    let body = "cited part\n\nuncited lanterns";
    applied(rig.write_claimed(
        "t.md",
        body,
        None,
        Some(claim(vec![cite_ms(&recording, 0, 9, Some((0, 9)))])),
    ));
    let (hits, _) = literal(&rig, "lanterns", None);
    let sources = hits[0].derived_from.as_ref().unwrap();
    assert_eq!((sources.total, sources.sources.len()), (0, 0));
}

#[test]
fn more_than_five_meeting_citations_are_cut_to_five_with_their_total() {
    let rig = Rig::new();
    let recording = applied(rig.media_write("rec.bin", 0, None)).item_id;
    let many = (0..7)
        .map(|n| cite_ms(&recording, n * 10, n * 10 + 9, None))
        .collect();
    applied(rig.write_claimed("t.md", "lanterns", None, Some(claim(many))));
    let (hits, _) = literal(&rig, "lanterns", None);
    let sources = hits[0].derived_from.as_ref().unwrap();
    assert_eq!((sources.total, sources.sources.len()), (7, 5));
}

#[test]
fn a_cited_source_rewritten_since_shows_stale_on_the_hit() {
    let rig = Rig::new();
    let recording = applied(rig.media_write("rec.bin", 0, None)).item_id;
    applied(rig.write_claimed(
        "t.md",
        "lanterns",
        None,
        Some(claim(vec![cite_ms(&recording, 0, 9, None)])),
    ));
    applied(rig.media_write("rec.bin", 1, None));
    let (hits, _) = literal(&rig, "lanterns", None);
    assert_eq!(
        hits[0].derived_from.as_ref().unwrap().sources[0].state,
        CitationState::Stale
    );
}
