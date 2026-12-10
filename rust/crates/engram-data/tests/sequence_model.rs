//! Self-checks of the sequence generator and the reference model.
//!
//! The property tests of the fold and the read face compare an
//! implementation with this model step by step. That comparison is only
//! worth something if the sequences reach every rule and if a model with a
//! defect is told apart from the sound one. These tests pin both; removing
//! an operation from the generator, or a rule from the model, turns one red.
//!
//! The lineage vocabulary gets the same treatment: its sequences reach every
//! answer of the admission table and every effect a change has on
//! provenance, the sound model keeps every citation grounded, and a model
//! that admits a version from the future or lets a deleted item keep citing
//! is noticed.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::collections::BTreeSet;

use common::lineage::CitationState;
use common::{Change, Fault, Model, Op, Outcome, PATHS, SEEDS, STEPS, Value, Vocabulary, generate};

/// Small enough that sequences of a few dozen steps run into it.
const SOURCES_PER_ITEM: usize = 4;

fn run(seed: u64, fault: Fault) -> (Vec<Outcome>, Model) {
    let mut model = Model::with_fault(fault);
    let outcomes = generate(seed, STEPS, Vocabulary::Full)
        .iter()
        .map(|op| model.apply(op))
        .collect();
    (outcomes, model)
}

#[test]
fn a_seed_names_one_sequence() {
    assert_eq!(
        generate(7, STEPS, Vocabulary::Full),
        generate(7, STEPS, Vocabulary::Full)
    );
    assert_ne!(
        generate(7, STEPS, Vocabulary::Full),
        generate(8, STEPS, Vocabulary::Full)
    );
}

#[test]
fn the_write_vocabulary_never_moves_or_deletes() {
    for seed in 0..SEEDS {
        for op in generate(seed, STEPS, Vocabulary::Writes) {
            assert!(
                !matches!(op, Op::Move { .. } | Op::Delete { .. }),
                "seed {seed} produced {op:?}"
            );
        }
    }
}

/// Every operation and every answer the rules name occurs somewhere in the
/// seeds the property tests use; otherwise a rule could be wrong unnoticed.
#[test]
fn the_seeds_reach_every_rule() {
    let mut seen = BTreeSet::new();
    for seed in 0..SEEDS {
        let ops = generate(seed, STEPS, Vocabulary::Full);
        let mut model = Model::default();
        for op in &ops {
            let outcome = model.apply(op);
            let kind = match op {
                Op::Write { .. } => "write",
                Op::Append { .. } => "append",
                Op::MediaWrite { .. } => "media_write",
                Op::Move { .. } => "move",
                Op::Delete { .. } => "delete",
            };
            let answer = match outcome {
                Outcome::Applied { .. } => "applied",
                Outcome::Unchanged { .. } => "unchanged",
                Outcome::Rejected(code) => code,
            };
            seen.insert((kind, answer));
        }
    }
    let expected: BTreeSet<(&str, &str)> = [
        ("write", "applied"),
        ("write", "path_occupied"),
        ("write", "version_conflict"),
        ("append", "applied"),
        ("append", "not_found"),
        ("append", "wrong_kind"),
        ("media_write", "applied"),
        ("media_write", "path_occupied"),
        ("media_write", "version_conflict"),
        ("move", "applied"),
        ("move", "unchanged"),
        ("move", "not_found"),
        ("move", "version_conflict"),
        ("move", "path_occupied"),
        ("delete", "applied"),
        ("delete", "not_found"),
        ("delete", "version_conflict"),
    ]
    .into_iter()
    .collect();
    assert_eq!(seen, expected);
}

/// The sound model keeps the two tables consistent after every sequence:
/// each path points at a live item whose last version sits on that path, and
/// each live item is reachable from exactly one path.
#[test]
fn the_sound_model_keeps_paths_and_items_in_step() {
    for seed in 0..SEEDS {
        let (_, model) = run(seed, Fault::None);
        for (path, item) in &model.paths {
            let last = model.items[*item].last().unwrap();
            assert_eq!(last.path, *path, "seed {seed}");
            assert!(
                last.value.is_some(),
                "seed {seed}: a path points at a tombstone"
            );
        }
        for (item, versions) in model.items.iter().enumerate() {
            let live = versions.last().unwrap().value.is_some();
            let reachable = model.paths.values().filter(|other| **other == item).count();
            assert_eq!(reachable, usize::from(live), "seed {seed} item {item}");
        }
    }
}

/// A model with a defect is told apart from the sound one, by its answers
/// or by its tables, on at least one seed. This is the negative control of
/// the comparison itself.
#[test]
fn a_faulty_model_is_told_apart() {
    for fault in [
        Fault::MoveKeepsOldPath,
        Fault::DeleteLeavesNoTombstone,
        Fault::MoveKeepsVersion,
    ] {
        let diverging = (0..SEEDS)
            .filter(|seed| {
                let (sound_outcomes, sound) = run(*seed, Fault::None);
                let (faulty_outcomes, faulty) = run(*seed, fault);
                sound_outcomes != faulty_outcomes
                    || sound.items != faulty.items
                    || sound.paths != faulty.paths
            })
            .count();
        assert!(
            diverging > 0,
            "{fault:?} was not noticed on any of the {SEEDS} seeds"
        );
    }
}

fn run_lineage(seed: u64, fault: Fault) -> (Vec<Outcome>, Model) {
    let mut model = Model::with_limit(SOURCES_PER_ITEM, fault);
    let outcomes = generate(seed, STEPS, Vocabulary::Lineage)
        .iter()
        .map(|op| model.apply(op))
        .collect();
    (outcomes, model)
}

/// How many provenance records the item at `path` has now.
fn records_at(model: &Model, path: usize) -> Option<usize> {
    let (item, _, _) = model.current_value(PATHS[path])?;
    Some(model.items[item].last().unwrap().provenance.len())
}

/// The operation's name in the reach tables, provenance or not told apart,
/// and the path it acts on.
fn kind_and_path(op: &Op) -> (&'static str, usize) {
    match op {
        Op::Write {
            path,
            derived_from: None,
            ..
        } => ("write", *path),
        Op::Write { path, .. } => ("derived_write", *path),
        Op::Append {
            path,
            derived_from: None,
            ..
        } => ("append", *path),
        Op::Append { path, .. } => ("derived_append", *path),
        Op::MediaWrite { path, .. } => ("media_write", *path),
        Op::Move { from, .. } => ("move", *from),
        Op::Delete { path, .. } => ("delete", *path),
    }
}

/// The state of every citation the model holds now, each with whether its
/// source has been moved since the cited version.
fn citation_states(model: &Model) -> Vec<(CitationState, bool)> {
    (0..model.items.len())
        .flat_map(|item| model.citations(item))
        .map(|citation| {
            let state = model
                .citation_state(citation.item, citation.version, citation.range)
                .unwrap();
            let moved_since = model.items[citation.item]
                .iter()
                .skip(usize::try_from(citation.version).unwrap())
                .any(|row| row.change == Change::Moved);
            (state, moved_since)
        })
        .collect()
}

/// What an applied change did to the provenance of an item that had some.
fn effect(op: &Op, before: usize, after: Option<usize>) -> &'static str {
    match (op, after) {
        (
            Op::Write {
                derived_from: None, ..
            },
            Some(0),
        ) => "write clears",
        (
            Op::Write {
                derived_from: Some(_),
                ..
            },
            Some(1),
        ) => "write replaces",
        (
            Op::Append {
                derived_from: None, ..
            },
            Some(after),
        ) if after == before => "append keeps",
        (
            Op::Append {
                derived_from: Some(_),
                ..
            },
            Some(after),
        ) if after == before + 1 => "append adds",
        (Op::Move { .. }, Some(after)) if after == before => "move carries",
        (Op::Delete { .. }, None) => "delete drops",
        _ => panic!("{op:?} took {before} records to {after:?}"),
    }
}

/// Every answer the admission table names and every effect a change has on
/// provenance occurs in the lineage seeds, and so does every citation state.
/// Dropping a kind of target or of range from the generator turns this red.
#[test]
fn the_lineage_seeds_reach_every_answer_effect_and_state() {
    let mut answers = BTreeSet::new();
    let mut effects = BTreeSet::new();
    let mut states = BTreeSet::new();
    for seed in 0..SEEDS {
        let mut model = Model::with_limit(SOURCES_PER_ITEM, Fault::None);
        for op in &generate(seed, STEPS, Vocabulary::Lineage) {
            let (kind, path) = kind_and_path(op);
            let before = records_at(&model, path);
            let outcome = model.apply(op);
            let answer = match outcome {
                Outcome::Applied { .. } => "applied",
                Outcome::Unchanged { .. } => "unchanged",
                Outcome::Rejected(code) => code,
            };
            answers.insert((kind, answer));
            if let (Outcome::Applied { item, .. }, Some(before @ 1..)) = (outcome, before) {
                let last = model.items[item].last().unwrap();
                let after = last.value.as_ref().map(|_| last.provenance.len());
                effects.insert(effect(op, before, after));
            }
            states.extend(citation_states(&model));
        }
    }

    let refusals = ["too_many_sources", "range_invalid", "source_not_found"];
    let mut expected: BTreeSet<(&str, &str)> = [
        ("write", "applied"),
        ("write", "path_occupied"),
        ("write", "version_conflict"),
        ("derived_write", "applied"),
        ("derived_write", "path_occupied"),
        ("derived_write", "version_conflict"),
        ("append", "applied"),
        ("append", "not_found"),
        ("append", "wrong_kind"),
        ("derived_append", "applied"),
        ("derived_append", "not_found"),
        ("derived_append", "wrong_kind"),
        ("media_write", "applied"),
        ("media_write", "path_occupied"),
        ("media_write", "version_conflict"),
        ("move", "applied"),
        ("move", "unchanged"),
        ("move", "not_found"),
        ("move", "version_conflict"),
        ("move", "path_occupied"),
        ("delete", "applied"),
        ("delete", "not_found"),
        ("delete", "version_conflict"),
    ]
    .into_iter()
    .collect();
    for refusal in refusals {
        expected.insert(("derived_write", refusal));
        expected.insert(("derived_append", refusal));
    }
    assert_eq!(answers, expected);

    let expected: BTreeSet<&str> = [
        "write clears",
        "write replaces",
        "append keeps",
        "append adds",
        "move carries",
        "delete drops",
    ]
    .into_iter()
    .collect();
    assert_eq!(effects, expected);

    // A source that was only moved keeps its citations current.
    for reached in [
        (CitationState::Current, false),
        (CitationState::Current, true),
        (CitationState::Stale, false),
        (CitationState::SourceDeleted, false),
    ] {
        assert!(states.contains(&reached), "{reached:?} was never reached");
    }
}

/// In the sound model every stored citation has ground under it: the cited
/// version has a value and was committed before the version that cites it,
/// every record lies inside the body it describes, and the item's citations
/// stay within the limit. Only text carries provenance.
#[test]
fn the_sound_model_keeps_every_citation_grounded() {
    for seed in 0..SEEDS {
        let (_, model) = run_lineage(seed, Fault::None);
        for versions in &model.items {
            for version in versions {
                let Some(Value::Text(body)) = &version.value else {
                    assert!(version.provenance.is_empty(), "seed {seed}: {version:?}");
                    continue;
                };
                let cited: usize = version
                    .provenance
                    .iter()
                    .map(|record| record.citations.len())
                    .sum();
                assert!(cited <= SOURCES_PER_ITEM, "seed {seed}: {version:?}");
                for record in &version.provenance {
                    let covered = record.span.map(|(start, end)| {
                        (
                            usize::try_from(start).unwrap(),
                            usize::try_from(end).unwrap(),
                        )
                    });
                    if let Some((start, end)) = covered {
                        assert!(body.get(start..=end).is_some(), "seed {seed}: {record:?}");
                    }
                    for citation in &record.citations {
                        let source = &model.items[citation.item]
                            [usize::try_from(citation.version).unwrap() - 1];
                        assert!(source.value.is_some(), "seed {seed}: {citation:?}");
                        assert!(
                            source.position < version.position,
                            "seed {seed}: {citation:?} cites a version that is not older"
                        );
                        if let Some(at) = citation.at {
                            let (start, end) = record.span.unwrap();
                            assert!(
                                start <= at.0 && at.1 <= end,
                                "seed {seed}: {citation:?} supports text outside {record:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// The reverse lookup is the definition read backwards: an item is derived
/// from a source exactly when its newest version cites it, so a deleted item
/// is derived from nothing, and narrowing to a version never adds an item.
#[test]
fn the_reverse_lookup_agrees_with_the_citations() {
    for seed in 0..SEEDS {
        let (_, model) = run_lineage(seed, Fault::None);
        for item in 0..model.items.len() {
            for citation in model.citations(item) {
                assert!(
                    model.derived_by(citation.item, None).contains(&item),
                    "seed {seed}"
                );
                assert!(
                    model
                        .derived_by(citation.item, Some(citation.version))
                        .contains(&item),
                    "seed {seed}"
                );
            }
        }
        for source in 0..model.items.len() {
            let any_version = model.derived_by(source, None);
            for derived in &any_version {
                assert!(!model.is_deleted(*derived), "seed {seed}");
            }
            for version in 1..=model.latest(source) {
                assert!(
                    model
                        .derived_by(source, Some(version))
                        .is_subset(&any_version),
                    "seed {seed}"
                );
            }
        }
    }
}

/// The two lineage defects are noticed on at least one seed: by an answer,
/// by the version tables, or by the reverse lookup.
#[test]
fn a_faulty_lineage_model_is_told_apart() {
    let reverse = |model: &Model| -> Vec<BTreeSet<usize>> {
        (0..model.items.len())
            .map(|source| model.derived_by(source, None))
            .collect()
    };
    for fault in [Fault::CitesFutureVersion, Fault::DeleteKeepsCiting] {
        let diverging = (0..SEEDS)
            .filter(|seed| {
                let (sound_outcomes, sound) = run_lineage(*seed, Fault::None);
                let (faulty_outcomes, faulty) = run_lineage(*seed, fault);
                sound_outcomes != faulty_outcomes
                    || sound.items != faulty.items
                    || reverse(&sound) != reverse(&faulty)
            })
            .count();
        assert!(
            diverging > 0,
            "{fault:?} was not noticed on any of the {SEEDS} seeds"
        );
    }
}
