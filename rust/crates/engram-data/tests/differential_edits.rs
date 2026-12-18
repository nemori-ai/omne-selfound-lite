//! The same history of edits on every composition answers every read the
//! same.
//!
//! The property is the one `differential.rs` guards for whole writes and
//! for structure: changing the backends under the data plane changes no
//! answer. The history here is of edits of parts of a text, written against
//! versions that are no longer the current one, with appends, whole writes,
//! moves and citations of ranges between them. After every few commits each
//! composition is asked for every version of the text, where probed ranges
//! are now, the whole change feed in pages and the state of every citation,
//! and at the end for every byte of its log.
//!
//! What turns it red is a backend that does not keep bytes in order:
//! placing an edit and locating a range read the versions of an item in
//! order, so the last test puts a backend whose scan is wrong beside the
//! reference and requires the comparison to notice.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::everything;

use common::compositions::{Composition, log_of, said};
use common::mem::{Driver, MemStates, StateFault, item_id, tenant, version, wait};
use common::{Lcg, STEPS};
use engram_conformance::writes::{CitationClaim, DerivationClaim};
use engram_contract::{
    ByteRange, ItemId, LineageDirection, Position, SubmitResult, TextReadResult,
};
use engram_data::changes::{Asked, changes};
use engram_data::lineage::item_lineage;
use engram_data::place::item_locate;
use engram_data::{Address, Source, list_versions, read_text};
use engram_kernel::{RangeUnit, SourceRange};
use serde_json::{Value, json};

/// How many histories one run commits.
const SEEDS: u64 = 6;

const DOC_PATHS: [&str; 2] = ["doc.md", "moved/doc.md"];
const EDIT_WORDS: [&str; 8] = [
    "harbor ", "tide ", "灯塔 ", "bell ", "é ", "north ", "— ", "rope\n",
];

fn some_words(rng: &mut Lcg, count: u64) -> String {
    (0..count)
        .map(|_| EDIT_WORDS[usize::try_from(rng.below(8)).unwrap()])
        .collect()
}

/// One version of a text as one composition reads it back.
fn body_at(composition: &Composition, item: &ItemId, at: u64) -> Option<String> {
    let tenant = tenant();
    let view = wait(composition.states.view(&tenant)).unwrap();
    let source = Source {
        tenant: &tenant,
        view: view.as_ref(),
        log: composition.log.as_ref(),
        keyring: composition.keyring.as_ref(),
        scope: everything(),
    };
    let address = Address::Item {
        item_id: item.clone(),
        version: Some(version(at)),
    };
    match wait(read_text(&source, &address, None)) {
        Ok(TextReadResult::Served { item, .. }) => Some(item.body),
        _ => None,
    }
}

/// Where the characters of a body start, and its end.
fn boundaries(body: &str) -> Vec<usize> {
    body.char_indices()
        .map(|(at, _)| at)
        .chain([body.len()])
        .collect()
}

/// One to three edits of a body as the wire spells them: ranges on
/// character boundaries and insert points, apart from one another.
fn some_edits(rng: &mut Lcg, body: &str) -> Value {
    let starts = boundaries(body);
    let last = starts.len() - 1;
    let mut edits = Vec::new();
    let mut at = 0;
    for _ in 0..=rng.below(3) {
        at += usize::try_from(rng.below(common::wire(last / 3 + 1))).unwrap();
        if at >= last {
            break;
        }
        let end = (at + usize::try_from(rng.below(3)).unwrap()).min(last);
        let count = rng.below(3);
        let text = some_words(rng, count);
        edits.push(if end == at {
            json!({"before": starts[at], "new_text": format!("{text}+")})
        } else {
            json!({"range": {"start": starts[at], "end": starts[end] - 1}, "new_text": text})
        });
        at = end + 1;
    }
    if edits.is_empty() {
        edits.push(json!({"before": 0, "new_text": "+"}));
    }
    Value::Array(edits)
}

/// A claim that a text was drawn from a few characters of one version.
fn drawn_from_range(rng: &mut Lcg, item: &ItemId, at: u64, body: &str) -> Option<DerivationClaim> {
    let starts = boundaries(body);
    let last = starts.len() - 1;
    if last < 2 {
        return None;
    }
    let first = usize::try_from(rng.below(common::wire(last - 1))).unwrap();
    let end = (first + 1 + usize::try_from(rng.below(6)).unwrap()).min(last);
    Some(DerivationClaim {
        kind: "summary".to_owned(),
        processor: "agent-a".to_owned(),
        sources: vec![CitationClaim {
            item_id: item.clone(),
            version: version(at),
            range: SourceRange::new(
                RangeUnit::Bytes,
                common::wire(starts[first]),
                common::wire(starts[end]) - 1,
            ),
            at: None,
        }],
    })
}

/// A few ranges of three versions of a text, to be located: the first
/// version, one in the middle and the latest, each near its start, in its
/// middle and at its end.
fn probes(reference: &Composition, item: &ItemId, latest: u64) -> Vec<(u64, ByteRange)> {
    let mut found = Vec::new();
    for at in [1, latest / 2 + 1, latest] {
        let Some(body) = body_at(reference, item, at) else {
            continue;
        };
        let starts = boundaries(&body);
        let last = starts.len() - 1;
        for (first, span) in [(0, 3), (last / 2, 4), (last.saturating_sub(3), 3)] {
            let end = (first + span).min(last);
            if end > first {
                found.push((
                    at,
                    ByteRange {
                        start: common::wire(starts[first]),
                        end: common::wire(starts[end]) - 1,
                    },
                ));
            }
        }
    }
    found
}

/// Every read an edit history is about, asked of one composition: each
/// version of the text, its version list, where the probed ranges are now
/// and one version on, the whole change feed in pages, and the lineage of
/// the text and of what cites it.
fn edit_answers(
    composition: &Composition,
    item: &ItemId,
    latest: u64,
    probed: &[(u64, ByteRange)],
    citing: &[ItemId],
) -> Vec<(String, Value)> {
    let tenant = tenant();
    let view = wait(composition.states.view(&tenant)).unwrap();
    let view = view.as_ref();
    let source = Source {
        tenant: &tenant,
        view,
        log: composition.log.as_ref(),
        keyring: composition.keyring.as_ref(),
        scope: everything(),
    };
    let mut answers = vec![("watermark".to_owned(), json!(view.watermark().0))];
    let mut answer = |label: String, value: Value| answers.push((label, value));
    let by_id = |item: &ItemId, at: Option<u64>| Address::Item {
        item_id: item.clone(),
        version: at.map(version),
    };
    for at in 1..=latest + 1 {
        answer(
            format!("text at version {at}"),
            said(wait(read_text(&source, &by_id(item, Some(at)), None))),
        );
    }
    answer(
        "versions".to_owned(),
        said(wait(list_versions(
            view,
            everything(),
            &by_id(item, None),
            None,
            Some(200),
            None,
        ))),
    );
    for (from, range) in probed {
        for to in [None, Some(from + 1)] {
            let to_version = to.map(version);
            answer(
                format!(
                    "bytes {}..={} of version {from}, in {to:?}",
                    range.start, range.end
                ),
                said(wait(item_locate(
                    &source,
                    item,
                    &version(*from),
                    range,
                    to_version.as_ref(),
                    None,
                ))),
            );
        }
    }
    let mut since = 0;
    for page in 0..200 {
        let position = Position::from(since);
        let asked = Asked {
            since: Some(&position),
            prefix: None,
            limit: Some(7),
        };
        let served = said(wait(changes(&source, asked)));
        let next = served["next"].as_u64();
        let partial = served["partial"].as_bool().unwrap_or(false);
        answer(format!("changes, page {page}"), served);
        match next {
            Some(next) if partial && next > since => since = next,
            _ => break,
        }
    }
    for (cited, direction) in citing
        .iter()
        .map(|citer| (citer, LineageDirection::Sources))
        .chain([(item, LineageDirection::Derived)])
    {
        answer(
            format!("lineage of {}, {direction:?}", cited.as_str()),
            said(wait(item_lineage(
                &source,
                &by_id(cited, None),
                direction,
                None,
                Some(50),
                None,
            ))),
        );
    }
    answers
}

/// One write on every composition: the answer when they all gave the same
/// one, else which of them gave another.
fn on_all(
    compositions: &[Composition],
    write: &dyn Fn(&Driver) -> SubmitResult,
) -> Result<Value, String> {
    let answers: Vec<Value> = compositions
        .iter()
        .map(|composition| serde_json::to_value(write(&composition.driver)).unwrap())
        .collect();
    for (composition, answer) in compositions.iter().zip(&answers).skip(1) {
        if *answer != answers[0] {
            return Err(format!(
                "the write answered {answer} on {} and {} on {}",
                composition.name, answers[0], compositions[0].name
            ));
        }
    }
    Ok(answers[0].clone())
}

/// What an edit history has come to so far.
struct Edited {
    item: ItemId,
    latest: u64,
    /// Which of the two paths the text is at.
    at: usize,
    /// The texts written as drawn from a range of it.
    citing: Vec<ItemId>,
    applied: usize,
    refused: usize,
}

/// One step of an edit history on every composition: an edit of a few
/// parts written against a recent version, an append, a whole write that
/// changes the middle, a move, or a text drawn from a range.
fn edit_step(
    rng: &mut Lcg,
    compositions: &[Composition],
    so_far: &mut Edited,
    step: usize,
) -> Result<(), String> {
    let item = so_far.item.clone();
    let base = so_far.latest - rng.below(so_far.latest.min(4));
    let body = body_at(&compositions[0], &item, base)
        .ok_or_else(|| format!("the reference does not read version {base} back"))?;
    let path = DOC_PATHS[so_far.at];
    let kind = rng.below(100);
    let answer = match kind {
        0..=54 => {
            let edits = some_edits(rng, &body);
            on_all(compositions, &|driver| {
                driver.edit(&item, base, edits.clone())
            })
        }
        55..=69 => {
            let addition = some_words(rng, 2);
            on_all(compositions, &|driver| driver.append(path, &addition))
        }
        70..=79 => {
            let starts = boundaries(&body);
            let middle = starts[starts.len() / 2];
            let changed = format!("{}tide {}", &body[..middle], &body[middle..]);
            on_all(compositions, &|driver| driver.write(path, &changed, None))
        }
        80..=89 => on_all(compositions, &|driver| {
            driver.move_item(path, DOC_PATHS[1 - so_far.at], None)
        }),
        _ => {
            let claim = drawn_from_range(rng, &item, base, &body);
            let citer = format!("drawn/{step}.md");
            on_all(compositions, &|driver| {
                driver.write_claimed(&citer, "noted", None, claim.clone())
            })
        }
    }?;
    if answer["outcome"] != "applied" {
        so_far.refused += usize::from(answer["outcome"] == "rejected");
        return Ok(());
    }
    so_far.applied += 1;
    let settled = item_id(answer["receipt"]["item_id"].as_str().unwrap());
    if settled == item {
        so_far.latest = answer["receipt"]["version"].as_u64().unwrap();
        if (80..=89).contains(&kind) {
            so_far.at = 1 - so_far.at;
        }
    } else {
        so_far.citing.push(settled);
    }
    Ok(())
}

/// Commit one history of edits through every composition and compare, as
/// [`first_difference`] does for whole writes.
fn first_edit_difference(seed: u64, compositions: &[Composition]) -> Result<Edited, String> {
    let mut rng = Lcg::new(seed);
    let first = some_words(&mut rng, 30);
    let written = on_all(compositions, &|driver| {
        driver.write(DOC_PATHS[0], &first, None)
    })?;
    let mut so_far = Edited {
        item: item_id(written["receipt"]["item_id"].as_str().unwrap()),
        latest: 1,
        at: 0,
        citing: Vec::new(),
        applied: 0,
        refused: 0,
    };
    for step in 0..STEPS {
        let context = format!("seed {seed} step {step}");
        edit_step(&mut rng, compositions, &mut so_far, step)
            .map_err(|difference| format!("{context}: {difference}"))?;
        if step % 5 != 4 && step + 1 != STEPS {
            continue;
        }
        let probed = probes(&compositions[0], &so_far.item, so_far.latest);
        let read = |composition: &Composition| {
            edit_answers(
                composition,
                &so_far.item,
                so_far.latest,
                &probed,
                &so_far.citing,
            )
        };
        let expected = read(&compositions[0]);
        for composition in &compositions[1..] {
            let found = read(composition);
            if found.len() != expected.len() {
                return Err(format!(
                    "{context}: {} answered fewer reads",
                    composition.name
                ));
            }
            for ((label, found), (_, expected)) in found.iter().zip(&expected) {
                if found != expected {
                    return Err(format!(
                        "{context}: {label} answered {found} on {} and {expected} on {}",
                        composition.name, compositions[0].name
                    ));
                }
            }
        }
    }
    let expected = log_of(&compositions[0]);
    match compositions[1..]
        .iter()
        .find(|composition| log_of(composition) != expected)
    {
        Some(composition) => Err(format!(
            "seed {seed}: the log of {} is not the log of {}",
            composition.name, compositions[0].name
        )),
        None => Ok(so_far),
    }
}

/// Edits of parts of a text, written against versions that are no longer
/// the current one, with appends, whole writes, moves and citations of
/// ranges between them: every composition gives every write the same
/// answer, reads every version, every located range, every page of the
/// change feed and every citation state the same, and keeps the same log.
#[test]
fn every_composition_answers_every_read_of_an_edited_text_the_same() {
    let (mut applied, mut refused, mut versions, mut citing) = (0, 0, 0, 0);
    for seed in 0..SEEDS {
        let compositions = [
            Composition::reference(),
            Composition::file(),
            Composition::sqlite(),
        ];
        let came = first_edit_difference(seed, &compositions)
            .unwrap_or_else(|difference| panic!("{difference}"));
        applied += came.applied;
        refused += came.refused;
        versions += came.latest;
        citing += came.citing.len();
    }
    // The comparison compared something: edits landed, some were refused
    // for what later versions did, and texts cite ranges.
    assert!(
        applied > 200 && refused > 10 && versions > 200 && citing > 10,
        "{applied} applied, {refused} refused, {versions} versions, {citing} citing"
    );
}

/// The comparison notices a backend that does not keep to the port, on a
/// history of edits too: placing an edit and locating a range read the
/// versions of an item in order.
#[test]
fn a_backend_that_breaks_the_port_answers_edits_differently() {
    for fault in [
        StateFault::ScanIncludesEnd,
        StateFault::ScanIgnoresDirection,
    ] {
        let noticed = (0..SEEDS).any(|seed| {
            let compositions = [
                Composition::reference(),
                Composition::on_memory("broken", MemStates::faulty(fault)),
            ];
            // A broken backend may also fail outright; that is noticed too.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                first_edit_difference(seed, &compositions).is_err()
            }))
            .unwrap_or(true)
        });
        assert!(noticed, "{fault:?} went unnoticed");
    }
}
