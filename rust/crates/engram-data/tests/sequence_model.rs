//! Self-checks of the sequence generator and the reference model.
//!
//! The property tests of the fold and the read face compare an
//! implementation with this model step by step. That comparison is only
//! worth something if the sequences reach every rule and if a model with a
//! defect is told apart from the sound one. These tests pin both; removing
//! an operation from the generator, or a rule from the model, turns one red.

mod common;

use std::collections::BTreeSet;

use common::{Fault, Model, Op, Outcome, SEEDS, STEPS, Vocabulary, generate};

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
