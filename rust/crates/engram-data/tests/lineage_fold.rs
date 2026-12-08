//! Provenance through the commit path and the fold, judged against the
//! reference model.
//!
//! Properties guarded: P-1 and P-3 through the real supply (every outcome of
//! a claimed write agrees with the model, which grounds citations in
//! committed versions only, and every stored citation names a version
//! committed before the item that cites it), P-6 (the index of citers equals
//! the inverse of the current items' provenance, recomputed by the model
//! from its version lists), P-2 for current values (each live text keeps the
//! provenance it was committed with), and V-6 extended to the index (a full
//! refold reproduces the running state). Each test names what turns it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::collections::BTreeSet;

use common::lineage::{Citation, Provenance, Span, Unit};
use common::mem::{Rig, item_id};
use common::{Model, Outcome, SEEDS, STEPS, Vocabulary, generate};
use engram_contract::SubmitResult;
use engram_data::current::CurrentState;
use engram_data::record::{RecordedDerivation, RecordedUnit};

/// The model's view of a stored provenance record, citations translated
/// back from item ids to model item numbers.
fn provenance(ids: &[String], record: &RecordedDerivation) -> Provenance {
    Provenance {
        kind: record.kind.clone(),
        processor: record.processor.clone(),
        span: record.span.map(|span| (span.start, span.end)),
        citations: record
            .citations
            .iter()
            .map(|citation| Citation {
                item: ids
                    .iter()
                    .position(|id| *id == citation.item_id.to_string())
                    .unwrap(),
                version: citation.version.get(),
                range: citation.range.map(|range| Span {
                    unit: match range.unit {
                        RecordedUnit::Bytes => Unit::Bytes,
                        RecordedUnit::Ms => Unit::Ms,
                        RecordedUnit::Pages => Unit::Pages,
                    },
                    start: range.start,
                    end: range.end,
                }),
                at: citation.at.map(|at| (at.start, at.end)),
            })
            .collect(),
    }
}

/// The outcome of one step agrees with the model's; a new item's id is
/// recorded the first time it is applied.
fn agree(result: &SubmitResult, expected: &Outcome, ids: &mut Vec<String>, context: &str) {
    match (result, expected) {
        (SubmitResult::Applied { receipt }, Outcome::Applied { item, version }) => {
            if *item == ids.len() {
                ids.push(receipt.item_id.to_string());
            }
            assert_eq!(receipt.item_id.to_string(), ids[*item], "{context}");
            assert_eq!(receipt.version.get(), *version, "{context}");
        }
        (SubmitResult::Unchanged { item_id, .. }, Outcome::Unchanged { item, .. }) => {
            assert_eq!(item_id.to_string(), ids[*item], "{context}");
        }
        (SubmitResult::Rejected { violations }, Outcome::Rejected(code)) => {
            assert_eq!(violations.len(), 1, "{context}");
            assert_eq!(violations[0].code.to_string(), *code, "{context}");
        }
        other => panic!("{context}: {other:?}"),
    }
}

/// The state's provenance, index of citers and citation order, all against
/// the model.
fn check_state(state: &CurrentState, model: &Model, ids: &[String], context: &str) {
    for (item, versions) in model.items.iter().enumerate() {
        let id = item_id(&ids[item]);
        // P-2 on the current value: the provenance it was committed with.
        let expected = if model.is_deleted(item) {
            None
        } else {
            versions.last().map(|newest| newest.provenance.clone())
        };
        let stored = state.items.get(&id).map(|stored| {
            stored
                .derivations
                .iter()
                .map(|record| provenance(ids, record))
                .collect::<Vec<_>>()
        });
        assert_eq!(stored, expected, "{context}: provenance of item {item}");

        // P-6: who cites this item, as the fold keeps it and as the model
        // recomputes it.
        let kept: BTreeSet<String> =
            state
                .derived_by
                .get(&id)
                .map_or_else(BTreeSet::new, |citers| {
                    citers
                        .iter()
                        .map(|citer| String::from(citer.clone()))
                        .collect()
                });
        let recomputed: BTreeSet<String> = model
            .derived_by(item, None)
            .into_iter()
            .map(|citer| ids[citer].clone())
            .collect();
        assert_eq!(kept, recomputed, "{context}: citers of item {item}");
    }
    assert!(
        state.derived_by.values().all(|citers| !citers.is_empty()),
        "{context}: a source with no citer keeps no key"
    );

    // P-3: every stored citation names a version committed before the
    // version of the item that holds it.
    for (citer, stored) in &state.items {
        let held_at = state.history[citer].rows.last().unwrap().position.0;
        for citation in stored
            .derivations
            .iter()
            .flat_map(|record| &record.citations)
        {
            let rows = &state.history[&citation.item_id].rows;
            let index = usize::try_from(citation.version.get() - 1).unwrap();
            let committed_at = rows[index].position.0;
            assert!(
                committed_at < held_at,
                "{context}: a citation at {committed_at} held by a version at {held_at}"
            );
        }
    }
}

/// Play one seed's lineage sequence, checking every step; returns the rig
/// and the codes of the refusals the sequence met.
fn run(seed: u64, limit: u64) -> (Rig, Vec<&'static str>) {
    let rig = Rig::with_limit(limit);
    let mut model = Model::with_limit(usize::try_from(limit).unwrap(), common::Fault::None);
    let mut ids = Vec::new();
    let mut refusals = Vec::new();
    let ops = generate(seed, STEPS, Vocabulary::Lineage);
    for (step, op) in ops.iter().enumerate() {
        let result = rig.drive(&model, &ids, op);
        let expected = model.apply(op);
        let context = format!("seed {seed} limit {limit} step {step} {op:?}");
        agree(&result, &expected, &mut ids, &context);
        check_state(&rig.snapshot(), &model, &ids, &context);
        if let Outcome::Rejected(code) = expected {
            refusals.push(code);
        }
    }
    (rig, refusals)
}

/// After any lineage sequence the outcomes, the stored provenance, the index
/// of citers and the citation order agree with the model. Dropping the index
/// update on delete, keeping old provenance on a plain write, or answering a
/// past version from the current one turns this red.
#[test]
fn any_lineage_sequence_matches_the_model() {
    for seed in 0..SEEDS {
        let (_, refusals) = run(seed, 1024);
        assert!(!refusals.contains(&"too_many_sources"), "seed {seed}");
    }
}

/// The same with a limit of four citations per item, so the count is
/// refused on the commit path as the model refuses it.
#[test]
fn a_small_citation_limit_is_judged_as_the_model_judges_it() {
    let mut over = 0;
    for seed in 0..SEEDS {
        let (_, refusals) = run(seed, 4);
        over += refusals
            .iter()
            .filter(|code| **code == "too_many_sources")
            .count();
    }
    assert!(over > 0, "some claims go over the limit");
}

/// Folding the whole log again gives the running state, index of citers
/// included. An index that depends on anything but the records turns this
/// red.
#[test]
fn refolding_a_lineage_log_reproduces_the_running_state() {
    for seed in 0..SEEDS {
        let (rig, _) = run(seed, 1024);
        let running = rig.snapshot();
        let refolded = rig.refold();
        assert_eq!(
            serde_json::to_value(&refolded).unwrap(),
            serde_json::to_value(&running).unwrap(),
            "seed {seed}"
        );
        assert!(
            seed > 0 || !running.items.is_empty(),
            "the first seed writes something"
        );
    }
}

/// The sequences reach every case that matters here: claimed writes that
/// are accepted and refused, citations of past versions, and an index that
/// both grows and shrinks.
#[test]
fn the_lineage_sequences_reach_past_versions_and_a_shrinking_index() {
    let (mut past, mut shrank, mut refused) = (0, 0, 0);
    for seed in 0..SEEDS {
        let rig = Rig::new();
        let mut model = Model::default();
        let mut ids = Vec::new();
        let mut citers = 0;
        for op in &generate(seed, STEPS, Vocabulary::Lineage) {
            let result = rig.drive(&model, &ids, op);
            let expected = model.apply(op);
            agree(&result, &expected, &mut ids, "census");
            if matches!(
                expected,
                Outcome::Rejected("source_not_found" | "range_invalid")
            ) {
                refused += 1;
            }
            let state = rig.snapshot();
            let now: usize = state.derived_by.values().map(BTreeSet::len).sum();
            if now < citers {
                shrank += 1;
            }
            citers = now;
            past += state
                .items
                .values()
                .flat_map(|item| item.derivations.iter().flat_map(|record| &record.citations))
                .filter(|citation| {
                    state
                        .items
                        .get(&citation.item_id)
                        .is_none_or(|source| source.version.get() != citation.version.get())
                })
                .count();
        }
    }
    assert!(past > 0, "citations of versions that are no longer current");
    assert!(shrank > 0, "the index of citers shrinks");
    assert!(refused > 0, "claims refused on grounding");
}

/// A cited past version whose record no longer matches its checksum is a
/// store failure: the write is refused as `maintenance` and nothing lands.
/// Grounding the citation in the damaged value, or answering `internal`,
/// turns this red.
#[test]
fn a_cited_past_version_whose_record_fails_its_checksum_is_refused_as_maintenance() {
    let rig = Rig::new();
    let source = common::mem::applied(rig.write("a.md", "first body", None)).item_id;
    common::mem::applied(rig.write("a.md", "two", None));
    rig.log.records.lock().unwrap()[0].checksum = "damaged".to_owned();

    let claim = engram_kernel::DerivationClaim {
        kind: "summary".to_owned(),
        processor: "agent-a".to_owned(),
        sources: vec![engram_kernel::CitationClaim {
            item_id: source,
            version: common::mem::version(1),
            range: None,
            at: None,
        }],
    };
    match rig.write_claimed("d.md", "derived", None, Some(claim)) {
        SubmitResult::Rejected { violations } => {
            assert_eq!(violations[0].code, engram_contract::ErrorCode::Maintenance);
            assert!(violations[0].message.contains("checksum"), "{violations:?}");
        }
        other => panic!("expected a maintenance refusal, got {other:?}"),
    }
    assert_eq!(rig.log.records.lock().unwrap().len(), 2, "nothing lands");
}

/// The current version of a source is answered from the current state, not
/// from the log: citing it grounds even when its record could not be read
/// back. Reading every cited version from the log turns this red.
#[test]
fn a_cited_current_version_is_answered_without_the_log() {
    let rig = Rig::new();
    let source = common::mem::applied(rig.write("a.md", "only version", None)).item_id;
    rig.log.records.lock().unwrap()[0].checksum = "damaged".to_owned();

    let claim = engram_kernel::DerivationClaim {
        kind: "summary".to_owned(),
        processor: "agent-a".to_owned(),
        sources: vec![engram_kernel::CitationClaim {
            item_id: source,
            version: common::mem::version(1),
            range: Some(
                engram_kernel::SourceRange::new(engram_kernel::RangeUnit::Bytes, 0, 3).unwrap(),
            ),
            at: None,
        }],
    };
    common::mem::applied(rig.write_claimed("d.md", "derived", None, Some(claim)));
}
