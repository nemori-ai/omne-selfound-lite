//! Position arithmetic for range edits: trimming a rewrite to the piece that
//! changed, carrying a span across a version, and placing edits written
//! against an older version on the current one.
//!
//! Properties guarded: an accepted edit removes only what it named and
//! leaves everything else in its order; a span nobody touched is carried to
//! the same bytes; two inserts at one point keep the order they were
//! committed in. A shadow that tracks every byte by identity judges this; it
//! never looks at the arithmetic, only at where the kernel says edits land.
//!
//! The same answers are also held, case by case, to the vectors the
//! reference model produced (`fixtures/range_edit_vectors.json`).
//!
//! Eight deliberate breaks each turn a test here red: a change that ends at
//! a span's start not counted as in front of it; a change that starts at a
//! span's end counted as touching it; a change across a span skipped instead
//! of refused; the shift counting only what a change added; placing that
//! stops one version early; a cut that may fall inside a character; two
//! inserts at one point taken as well formed; a splice that reports what it
//! added as what it removed.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_kernel::edit::{
    Carried, Edit, Hunk, Span, Step, carry, rebase, splice, trim, well_formed,
};
use serde_json::Value;

const VECTORS: &str = include_str!("fixtures/range_edit_vectors.json");

// é and è share a lead byte, é and © a trailing byte: a byte-wise common
// prefix or suffix can end inside a character.
const ALPHABET: [&str; 9] = ["a", "b", "\n", " ", "é", "è", "©", "中", "🙂"];

fn span(start: u64, end: u64) -> Span {
    Span { start, end }
}

fn hunk(start: u64, old: u64, new: u64) -> Hunk {
    Hunk { start, old, new }
}

fn edit(start: u64, end: u64, text: &str) -> Edit {
    Edit {
        span: span(start, end),
        text: text.to_owned(),
    }
}

fn number(value: &Value) -> u64 {
    value.as_u64().unwrap()
}

fn spelled(value: &Value) -> Edit {
    edit(
        number(&value["start"]),
        number(&value["end"]),
        value["text"].as_str().unwrap(),
    )
}

fn hunks_of(value: &Value) -> Vec<Hunk> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|triple| hunk(number(&triple[0]), number(&triple[1]), number(&triple[2])))
        .collect()
}

/// What a write came to.
#[derive(Debug, PartialEq, Eq)]
enum Came {
    Applied { placed: Vec<Edit> },
    Unchanged,
    Refused(&'static str),
    Conflict { edit: usize, by_version: u64 },
}

/// One text and every version of it, driven through the kernel's functions
/// the way an edit is judged: read against its base, placed on the current
/// version, then spliced in.
struct Doc {
    bodies: Vec<String>,
    /// What each version changed, in its predecessor's coordinates.
    steps: Vec<Step>,
    limit: usize,
}

impl Doc {
    fn new(body: &str, limit: usize) -> Self {
        Self {
            bodies: vec![body.to_owned()],
            steps: Vec::new(),
            limit,
        }
    }

    fn version(&self) -> u64 {
        u64::try_from(self.bodies.len()).unwrap()
    }

    fn body(&self) -> &str {
        self.bodies.last().unwrap()
    }

    fn at(&self, version: u64) -> &str {
        &self.bodies[usize::try_from(version).unwrap() - 1]
    }

    /// The steps that lead from `version` to the current one.
    fn since(&self, version: u64) -> &[Step] {
        &self.steps[usize::try_from(version).unwrap() - 1..]
    }

    fn edit(&mut self, based_on: u64, edits: &[Edit], window: Option<u64>) -> Came {
        if based_on < 1 || based_on > self.version() {
            return Came::Refused("base_unknown");
        }
        if window.is_some_and(|window| self.version() - based_on > window) {
            return Came::Refused("base_too_old");
        }
        if !well_formed(self.at(based_on), edits) {
            return Came::Refused("range_invalid");
        }
        let placed = match rebase(edits, self.since(based_on)) {
            Ok(placed) => placed,
            Err((edit, by_version)) => return Came::Conflict { edit, by_version },
        };
        let body = self.body();
        let placed: Vec<Edit> = placed
            .into_iter()
            .filter(|edit| edit.span.slice(body) != Some(edit.text.as_str()))
            .collect();
        if placed.is_empty() {
            return Came::Unchanged;
        }
        let (body, hunks) = splice(body, &placed);
        if body.len() > self.limit {
            return Came::Refused("body_too_large");
        }
        self.bodies.push(body);
        self.steps.push(Step {
            version: self.version(),
            hunks,
        });
        Came::Applied { placed }
    }

    fn put(&mut self, body: &str) -> Came {
        let between: Vec<Edit> = trim(self.body(), body).into_iter().collect();
        self.edit(self.version(), &between, None)
    }

    fn append(&mut self, addition: &str) -> Came {
        let end = u64::try_from(self.body().len()).unwrap();
        self.edit(self.version(), &[edit(end, end, addition)], None)
    }

    /// Where a span of an old version sits now; `None` when it was touched.
    fn map(&self, from: Span, version: u64) -> Option<Span> {
        self.since(version)
            .iter()
            .try_fold(from, |at, step| match carry(at, &step.hunks) {
                Carried::At(at) => Some(at),
                Carried::Touched => None,
            })
    }
}

// --- the reference model's answers, case by case ---------------------------------

#[test]
fn a_span_is_carried_as_the_reference_model_carries_it() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let cases = vectors["carry"].as_array().unwrap();
    assert!(cases.len() >= 300);
    let (mut carried, mut touched) = (0, 0);
    for case in cases {
        let from = span(number(&case["span"][0]), number(&case["span"][1]));
        let expected = match &case["carried"] {
            Value::Null => {
                touched += 1;
                Carried::Touched
            }
            to => {
                carried += 1;
                Carried::At(span(number(&to[0]), number(&to[1])))
            }
        };
        assert_eq!(carry(from, &hunks_of(&case["hunks"])), expected, "{case}");
    }
    assert!(
        carried > 100 && touched > 50,
        "{carried} carried, {touched} touched"
    );
}

#[test]
fn a_rewrite_is_trimmed_as_the_reference_model_trims_it() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let cases = vectors["trim"].as_array().unwrap();
    assert!(cases.len() >= 200);
    let mut same = 0;
    for case in cases {
        let (old, new) = (case["old"].as_str().unwrap(), case["new"].as_str().unwrap());
        let expected = match &case["edit"] {
            Value::Null => {
                same += 1;
                None
            }
            between => Some(spelled(between)),
        };
        assert_eq!(trim(old, new), expected, "{case}");
    }
    assert!(same > 0, "no case where nothing changed");
}

#[test]
fn a_history_of_writes_comes_to_what_the_reference_model_says() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let histories = vectors["history"].as_array().unwrap();
    assert!(histories.len() >= 150);
    let mut seen = std::collections::BTreeMap::<String, usize>::new();
    for history in histories {
        let limit = usize::try_from(number(&history["limit"])).unwrap();
        let window = history["window"].as_u64();
        let mut doc = Doc::new(history["first"].as_str().unwrap(), limit);
        for write in history["writes"].as_array().unwrap() {
            let came = match write["write"].as_str().unwrap() {
                "edit" => {
                    let edits: Vec<Edit> = write["edits"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(spelled)
                        .collect();
                    doc.edit(number(&write["based_on"]), &edits, window)
                }
                "put" => doc.put(write["body"].as_str().unwrap()),
                "append" => doc.append(write["addition"].as_str().unwrap()),
                other => panic!("the vectors hold a write this test does not know: {other}"),
            };
            let said = &write["came"];
            let outcome = said["outcome"].as_str().unwrap();
            *seen
                .entry(format!("{outcome}:{}", said["code"].as_str().unwrap_or("")))
                .or_default() += 1;
            match (&came, outcome) {
                (Came::Applied { placed }, "applied") => {
                    let expected: Vec<Edit> = said["placed"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(spelled)
                        .collect();
                    assert_eq!(placed, &expected, "{write}");
                    assert_eq!(doc.steps.last().unwrap().hunks, hunks_of(&said["hunks"]));
                }
                (Came::Unchanged, "unchanged") => {}
                (Came::Conflict { edit, by_version }, "rejected") => {
                    assert_eq!(said["code"], "edit_conflict", "{write}");
                    assert_eq!(
                        (u64::try_from(*edit).unwrap(), *by_version),
                        (number(&said["edit"]), number(&said["by_version"])),
                        "{write}"
                    );
                }
                (Came::Refused(code), "rejected") => assert_eq!(said["code"], *code, "{write}"),
                (came, _) => panic!("the kernel came to {came:?}; the model to {said}"),
            }
            if outcome != "rejected" {
                assert_eq!(doc.version(), number(&said["version"]), "{write}");
                assert_eq!(doc.body(), said["body"].as_str().unwrap(), "{write}");
            }
        }
    }
    // The histories met every answer an edit can get.
    for answer in [
        "applied:",
        "unchanged:",
        "rejected:edit_conflict",
        "rejected:range_invalid",
        "rejected:base_too_old",
        "rejected:base_unknown",
        "rejected:body_too_large",
    ] {
        assert!(
            seen.get(answer).copied().unwrap_or(0) >= 5,
            "{answer}: {seen:?}"
        );
    }
}

// --- properties, judged by a shadow of byte identities ---------------------------

/// A deterministic source of choices: no randomness crate is involved, so a
/// failure is reproduced from its seed.
struct Choices(u64);

impl Choices {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(bound).unwrap()).unwrap()
    }

    fn text(&mut self, most: usize) -> String {
        (0..self.below(most + 1))
            .map(|_| ALPHABET[self.below(ALPHABET.len())])
            .collect()
    }

    /// One to three edits that are well formed against `body`, in order.
    fn edits(&mut self, body: &str) -> Vec<Edit> {
        let points: Vec<usize> = (0..=body.len())
            .filter(|index| body.is_char_boundary(*index))
            .collect();
        let count = 1 + self.below(3);
        let mut picks: Vec<usize> = (0..2 * count)
            .map(|_| points[self.below(points.len())])
            .collect();
        picks.sort_unstable();
        let mut edits: Vec<Edit> = Vec::new();
        for pair in picks.chunks(2) {
            let (start, end) = (
                u64::try_from(pair[0]).unwrap(),
                u64::try_from(pair[1]).unwrap(),
            );
            let text = self.text(6);
            if start == end && text.is_empty() {
                continue;
            }
            if let Some(last) = edits.last() {
                let insert_twice = start == end && last.span.start == last.span.end;
                if start < last.span.end || (start == last.span.end && insert_twice) {
                    continue;
                }
            }
            edits.push(edit(start, end, &text));
        }
        edits
    }
}

/// The identity of every byte of every version. It splices where the kernel
/// says edits were placed and knows nothing else about positions.
struct Shadow {
    next: usize,
    versions: Vec<Vec<usize>>,
}

impl Shadow {
    fn new(length: usize) -> Self {
        Self {
            next: length,
            versions: vec![(0..length).collect()],
        }
    }

    fn splice(&mut self, placed: &[Edit]) {
        let ids = self.versions.last().unwrap();
        let mut out = Vec::new();
        let mut cursor = 0;
        for edit in placed {
            let (start, end) = edit.span.bounds().unwrap();
            out.extend_from_slice(&ids[cursor..start]);
            out.extend(self.next..self.next + edit.text.len());
            self.next += edit.text.len();
            cursor = end;
        }
        out.extend_from_slice(&ids[cursor..]);
        self.versions.push(out);
    }
}

/// Whether `named` stands in `now` whole and in a row.
fn stands_together(named: &[usize], now: &[usize]) -> bool {
    let Some(first) = now.iter().position(|id| id == &named[0]) else {
        return false;
    };
    now.get(first..first + named.len()) == Some(named)
}

fn ids_of(ids: &[usize], at: Span) -> &[usize] {
    let (start, end) = at.bounds().unwrap();
    &ids[start..end]
}

/// An applied edit removes only the bytes its writer named, keeps every
/// other byte in its order, and puts new text between the neighbours the
/// writer saw. A refused one named a range that somebody did touch.
#[test]
fn an_applied_edit_changes_exactly_what_it_named() {
    let (mut applied, mut conflicts, mut rebased) = (0, 0, 0);
    for seed in 0..600 {
        let mut choose = Choices::new(seed);
        let start = choose.text(30);
        let mut doc = Doc::new(&start, usize::MAX);
        let mut shadow = Shadow::new(start.len());
        for _ in 0..=choose.below(10) {
            let lag = u64::try_from(choose.below(5)).unwrap();
            let based_on = doc.version().saturating_sub(lag).max(1);
            let edits = choose.edits(doc.at(based_on));
            if edits.is_empty() {
                continue;
            }
            let base_ids = shadow.versions[usize::try_from(based_on).unwrap() - 1].clone();
            let current_ids = shadow.versions.last().unwrap().clone();
            let came = doc.edit(based_on, &edits, None);
            if let Came::Conflict { edit, .. } = &came {
                conflicts += 1;
                let named = ids_of(&base_ids, edits[*edit].span);
                assert!(
                    named.is_empty() || !stands_together(named, &current_ids),
                    "seed {seed}: a replaced range nobody touched was refused"
                );
                continue;
            }
            for edit in &edits {
                let named = ids_of(&base_ids, edit.span);
                assert!(
                    named.is_empty() || stands_together(named, &current_ids),
                    "seed {seed}: an edit of a touched range was accepted"
                );
            }
            let Came::Applied { placed } = came else {
                assert_eq!(came, Came::Unchanged, "seed {seed}");
                continue;
            };
            applied += 1;
            rebased += usize::from(based_on != doc.version() - 1);
            shadow.splice(&placed);
            let after = shadow.versions.last().unwrap();
            let named: Vec<usize> = edits
                .iter()
                .flat_map(|edit| ids_of(&base_ids, edit.span).to_vec())
                .collect();
            let removed: Vec<usize> = current_ids
                .iter()
                .copied()
                .filter(|id| !after.contains(id))
                .collect();
            assert!(
                removed.iter().all(|id| named.contains(id)),
                "seed {seed}: something was removed that the writer did not name"
            );
            let survivors: Vec<usize> = after
                .iter()
                .copied()
                .filter(|id| current_ids.contains(id))
                .collect();
            let kept: Vec<usize> = current_ids
                .iter()
                .copied()
                .filter(|id| !removed.contains(id))
                .collect();
            assert_eq!(
                survivors, kept,
                "seed {seed}: everything else keeps its order"
            );
            assert_eq!(after.len(), doc.body().len(), "seed {seed}");
        }
    }
    assert!(
        applied > 1500 && conflicts > 300 && rebased > 300,
        "{applied} applied, {conflicts} refused, {rebased} placed across versions"
    );
}

/// Two writers who read the same version and change ranges that do not
/// meet both land, whichever commits first, and the body is the one both
/// asked for.
#[test]
fn two_writers_on_ranges_that_do_not_meet_both_land() {
    let mut landed = 0;
    for seed in 0..300 {
        let mut choose = Choices::new(seed);
        let start = format!("{}ab{}", choose.text(20), choose.text(20));
        let points: Vec<usize> = (0..=start.len())
            .filter(|index| start.is_char_boundary(*index))
            .collect();
        let cut = 1 + choose.below(points.len() - 2);
        let mut pick = |from: &[usize]| {
            let mut pair = [
                from[choose.below(from.len())],
                from[choose.below(from.len())],
            ];
            pair.sort_unstable();
            (
                u64::try_from(pair[0]).unwrap(),
                u64::try_from(pair[1]).unwrap(),
            )
        };
        let (a_start, a_end) = pick(&points[..cut]);
        let (b_start, b_end) = pick(&points[cut + 1..]);
        let a = edit(a_start, a_end, "A");
        let b = edit(b_start, b_end, "B");
        let mut first = Doc::new(&start, usize::MAX);
        let mut second = Doc::new(&start, usize::MAX);
        for (doc, order) in [(&mut first, [&a, &b]), (&mut second, [&b, &a])] {
            for edit in order {
                let came = doc.edit(1, std::slice::from_ref(edit), None);
                assert!(
                    matches!(came, Came::Applied { .. }),
                    "seed {seed}: {came:?}"
                );
            }
        }
        let (together, _) = splice(&start, &[a, b]);
        assert_eq!(first.body(), together, "seed {seed}");
        assert_eq!(second.body(), together, "seed {seed}");
        landed += 1;
    }
    assert_eq!(landed, 300);
}

/// A follower that applies each version's placed edits in turn holds the
/// same text; and a span nobody touched is carried to the same bytes.
#[test]
fn placed_edits_replay_and_untouched_spans_keep_their_bytes() {
    let (mut mapped, mut touched) = (0, 0);
    for seed in 0..400 {
        let mut choose = Choices::new(seed);
        let start = choose.text(30);
        let mut doc = Doc::new(&start, usize::MAX);
        let mut shadow = Shadow::new(start.len());
        let mut replica = start;
        for _ in 0..=choose.below(12) {
            let lag = u64::try_from(choose.below(5)).unwrap();
            let based_on = doc.version().saturating_sub(lag).max(1);
            let edits = choose.edits(doc.at(based_on));
            if let Came::Applied { placed } = doc.edit(based_on, &edits, None) {
                shadow.splice(&placed);
                replica = splice(&replica, &placed).0;
            }
        }
        assert_eq!(replica, doc.body(), "seed {seed}");

        let version = 1 + u64::try_from(choose.below(doc.bodies.len())).unwrap();
        let body = doc.at(version);
        let points: Vec<usize> = (0..=body.len())
            .filter(|index| body.is_char_boundary(*index))
            .collect();
        let mut pair = [
            points[choose.below(points.len())],
            points[choose.below(points.len())],
        ];
        pair.sort_unstable();
        let from = span(
            u64::try_from(pair[0]).unwrap(),
            u64::try_from(pair[1]).unwrap(),
        );
        let ids = ids_of(
            &shadow.versions[usize::try_from(version).unwrap() - 1],
            from,
        );
        let now = shadow.versions.last().unwrap();
        if let Some(to) = doc.map(from, version) {
            mapped += 1;
            assert_eq!(ids_of(now, to), ids, "seed {seed}: carried to other bytes");
            assert_eq!(to.slice(doc.body()), from.slice(body), "seed {seed}");
        } else {
            touched += 1;
            assert!(
                ids.is_empty() || !stands_together(ids, now),
                "seed {seed}: a span nobody touched was not carried"
            );
        }
    }
    assert!(
        mapped > 100 && touched > 50,
        "{mapped} carried, {touched} touched"
    );
}

/// A whole write is the one edit between the old body and the new, cut on
/// character boundaries; an append is an insert at the end.
#[test]
fn whole_writes_and_appends_are_edits() {
    for seed in 0..400 {
        let mut choose = Choices::new(seed);
        let (old, new, addition) = (choose.text(30), choose.text(30), choose.text(6));
        let mut doc = Doc::new(&old, usize::MAX);
        doc.put(&new);
        assert_eq!(doc.body(), new, "seed {seed}");
        assert_eq!(doc.version(), if old == new { 1 } else { 2 }, "seed {seed}");
        if let Some(between) = trim(&old, &new) {
            let (start, end) = between.span.bounds().unwrap();
            assert!(
                old.is_char_boundary(start) && old.is_char_boundary(end),
                "seed {seed}"
            );
        }
        let came = doc.append(&addition);
        assert_eq!(doc.body(), format!("{new}{addition}"), "seed {seed}");
        assert_eq!(
            matches!(came, Came::Unchanged),
            addition.is_empty(),
            "seed {seed}"
        );
    }
    // The cut backs off to a boundary: é and è share their first byte.
    assert_eq!(trim("né", "nè"), Some(edit(1, 3, "è")));
    assert_eq!(trim("én", "©n"), Some(edit(0, 2, "©")));
    assert_eq!(trim("same", "same"), None);
    assert_eq!(trim("", "new"), Some(edit(0, 0, "new")));
    assert_eq!(trim("gone", ""), Some(edit(0, 4, "")));
}

// --- the edges, by example ---------------------------------------------------------

#[test]
fn inserts_at_one_point_keep_the_order_they_were_committed_in() {
    let mut doc = Doc::new("[]", usize::MAX);
    assert!(matches!(
        doc.edit(1, &[edit(1, 1, "first")], None),
        Came::Applied { .. }
    ));
    assert!(matches!(
        doc.edit(1, &[edit(1, 1, "second")], None),
        Came::Applied { .. }
    ));
    assert_eq!(doc.body(), "[firstsecond]");
}

#[test]
fn an_insert_inside_a_rewritten_range_is_refused_with_the_version_that_rewrote_it() {
    let mut doc = Doc::new("one two three", usize::MAX);
    assert!(matches!(
        doc.edit(1, &[edit(4, 7, "2")], None),
        Came::Applied { .. }
    ));
    assert!(matches!(doc.append("!"), Came::Applied { .. }));
    assert_eq!(
        doc.edit(1, &[edit(0, 3, "1"), edit(5, 5, "x")], None),
        Came::Conflict {
            edit: 1,
            by_version: 2
        }
    );
    assert_eq!(doc.body(), "one 2 three!");
}

#[test]
fn a_change_that_only_meets_a_span_does_not_touch_it() {
    let at = |from: Span, hunks: &[Hunk]| carry(from, hunks);
    assert_eq!(
        at(span(4, 7), &[hunk(4, 0, 2)]),
        Carried::At(span(6, 9)),
        "an insert at the start goes in front"
    );
    assert_eq!(
        at(span(4, 7), &[hunk(7, 0, 2)]),
        Carried::At(span(4, 7)),
        "an insert at the end stays behind"
    );
    assert_eq!(
        at(span(4, 7), &[hunk(5, 0, 2)]),
        Carried::Touched,
        "an insert inside"
    );
    assert_eq!(
        at(span(4, 7), &[hunk(0, 4, 0)]),
        Carried::At(span(0, 3)),
        "a delete up to the start shifts it"
    );
    assert_eq!(
        at(span(4, 7), &[hunk(3, 2, 2)]),
        Carried::Touched,
        "a rewrite across the start"
    );
    assert_eq!(
        at(span(4, 7), &[hunk(6, 3, 0)]),
        Carried::Touched,
        "a delete across the end"
    );
    // Several changes of one version: those in front shift, those behind do not.
    assert_eq!(
        at(
            span(10, 12),
            &[hunk(0, 2, 5), hunk(4, 0, 1), hunk(12, 3, 0)]
        ),
        Carried::At(span(14, 16))
    );
    // An insert point is carried like a span of no bytes.
    assert_eq!(at(span(4, 4), &[hunk(4, 0, 2)]), Carried::At(span(6, 6)));
    assert_eq!(at(span(4, 4), &[hunk(2, 4, 1)]), Carried::Touched);
}

#[test]
fn edits_are_well_formed_only_inside_the_body_on_boundaries_and_apart() {
    let body = "aé中b";
    assert!(well_formed(
        body,
        &[edit(0, 1, "x"), edit(1, 3, ""), edit(6, 7, "y")]
    ));
    assert!(
        well_formed(body, &[edit(0, 0, "x"), edit(0, 1, "y")]),
        "an insert, then a range from it"
    );
    assert!(
        well_formed(body, &[edit(0, 1, "y"), edit(1, 1, "x")]),
        "a range, then an insert at its end"
    );
    assert!(well_formed(body, &[edit(7, 7, "end")]));
    for bad in [
        vec![edit(0, 8, "past the end")],
        vec![edit(3, 2, "reversed")],
        vec![edit(2, 3, "inside é")],
        vec![edit(1, 4, "inside 中")],
        vec![edit(0, 3, "a"), edit(1, 6, "overlapping")],
        vec![edit(3, 6, "second"), edit(0, 1, "out of order")],
        vec![edit(1, 1, "one"), edit(1, 1, "two at the same point")],
    ] {
        assert!(!well_formed(body, &bad), "{bad:?}");
    }
    assert!(well_formed(body, &[]));
}
