//! Text written or appended with a derivation claim, decided by the kernel.
//!
//! Properties guarded: P-1 (an accepted citation names a committed version
//! that has a value, and its range lies inside that value), P-3 (a citation
//! resolves only against committed state, never against a version this
//! batch produced), P-9 (the citations on one item are bounded), and P-2 and
//! P-5 for the new value (the claim becomes provenance on the written item
//! only, and only as table two says).
//!
//! The cells follow totalization tables one and two of the formal guard.
//! What turns each group red: dropping the existence check
//! (`a_citation_without_a_committed_value_is_refused`), the range check
//! (`*_range_past_the_end_is_refused`), the character-boundary check
//! (`*_off_a_character_boundary_is_refused`), the limit
//! (`five_citations_over_a_limit_of_four_are_refused`), shuffling the order
//! of violations (`refusals_come_in_their_fixed_order_*`), resolving a
//! citation from the batch's overlay (`a_version_this_batch_produced_*`),
//! keeping old provenance on a plain overwrite, or appending without the
//! offset (table two's cells).

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use engram_contract::{Digest, ErrorCode, ItemId, Path, Version};
use engram_kernel::{
    ActiveModel, AtomicOp, Attribution, Batch, ByteSpan, Citation, Derivation, Envelope, ItemValue,
    ItemView, Limits, Need, NodeValue, RangeUnit, SourceRange, Step, Supplied, Target, Verdict,
    Violation, start,
};
use serde_json::{Value, json};

/// A citation and a claim as a request carries them: data.
type CitationClaim = Value;
type DerivationClaim = Value;

fn model(sources_per_item: u64) -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item,
        },
        policy: engram_kernel::policy::Policy::default(),
        covenant: engram_kernel::constraint::Covenant::default(),
    }
}

fn path(value: &str) -> Path {
    Path::try_from(value).unwrap()
}

fn version(value: u64) -> Version {
    Version::from(NonZeroU64::new(value).unwrap())
}

fn id(value: &str) -> ItemId {
    ItemId::try_from(value).unwrap()
}

fn span(start: u64, end: u64) -> ByteSpan {
    ByteSpan::new(start, end).unwrap()
}

fn range(unit: RangeUnit, start: u64, end: u64) -> SourceRange {
    SourceRange::new(unit, start, end).unwrap()
}

fn cite(item: &str, at_version: u64) -> CitationClaim {
    json!({"item_id": item, "version": at_version, "range": null, "at": null})
}

fn cite_range(item: &str, at_version: u64, source: SourceRange) -> CitationClaim {
    let unit = match source.unit() {
        RangeUnit::Bytes => "bytes",
        RangeUnit::Ms => "ms",
        RangeUnit::Pages => "pages",
    };
    let mut cited = cite(item, at_version);
    cited["range"] = json!({"unit": unit, "start": source.start(), "end": source.end()});
    cited
}

fn cite_at(item: &str, at_version: u64, at: ByteSpan) -> CitationClaim {
    let mut cited = cite(item, at_version);
    cited["at"] = json!({"start": at.start(), "end": at.end()});
    cited
}

fn claim(sources: Vec<CitationClaim>) -> DerivationClaim {
    json!({"kind": "transcript", "processor": "agent-a", "sources": Value::Array(sources)})
}

fn envelope(
    kind: &str,
    at: &str,
    mut payload: Value,
    derivation: Option<DerivationClaim>,
) -> Envelope {
    if let Some(derivation) = derivation {
        payload["derivation"] = derivation;
    }
    Envelope {
        kind: kind.to_owned(),
        target: Target::Path {
            path: path(at),
            item_id: id(&format!("minted-for-{at}")),
        },
        payload,
        based_on: None,
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "test".to_owned(),
            occurred_at: "unix:1".to_owned(),
            parent_tx: None,
        },
    }
}

fn write(at: &str, body: &str, derivation: Option<DerivationClaim>) -> Envelope {
    envelope(
        "text_put",
        at,
        json!({"form": "text", "body": body}),
        derivation,
    )
}

fn append(at: &str, addition: &str, derivation: Option<DerivationClaim>) -> Envelope {
    envelope(
        "text_append",
        at,
        json!({"form": "text_append", "addition": addition}),
        derivation,
    )
}

fn text(item: &str, at_version: u64, body: &str, derivations: Vec<Derivation>) -> ItemView {
    ItemView {
        item_id: id(item),
        path: None,
        version: version(at_version),
        value: ItemValue::Text {
            body: body.to_owned(),
            derivations,
        },
    }
}

fn media(item: &str, at_version: u64, size: u64) -> ItemView {
    ItemView {
        item_id: id(item),
        path: None,
        version: version(at_version),
        value: ItemValue::Media {
            media_type: "audio/wav".to_owned(),
            size,
            digest: Digest::try_from(format!("sha256:{}", "a".repeat(64)).as_str()).unwrap(),
            title: None,
        },
    }
}

/// A stored derivation as an earlier write left it.
fn stored(kind: &str, source: &str, whole: ByteSpan) -> Derivation {
    Derivation {
        kind: kind.to_owned(),
        processor: "agent-a".to_owned(),
        span: Some(whole),
        citations: vec![Citation {
            item_id: id(source),
            version: version(1),
            range: None,
            at: None,
        }],
    }
}

/// What a version need is answered with.
#[derive(Clone)]
enum Answer {
    View(ItemView),
    /// The store failed to read the record.
    Unreadable,
}

/// The committed state a host answers from: views by path, and values by
/// item id and version. The versions are independent of the paths, as a
/// past version is.
#[derive(Default)]
struct World {
    paths: BTreeMap<String, ItemView>,
    versions: BTreeMap<(String, u64), Answer>,
}

impl World {
    fn at(mut self, at: &str, view: ItemView) -> Self {
        self.versions.insert(
            (String::from(view.item_id.clone()), view.version.get()),
            Answer::View(view.clone()),
        );
        self.paths.insert(at.to_owned(), view);
        self
    }

    fn past(mut self, view: ItemView) -> Self {
        self.versions.insert(
            (String::from(view.item_id.clone()), view.version.get()),
            Answer::View(view),
        );
        self
    }

    fn unreadable(mut self, item: &str, at_version: u64) -> Self {
        self.versions
            .insert((item.to_owned(), at_version), Answer::Unreadable);
        self
    }
}

struct Run {
    verdict: Verdict,
    /// Every need, in the order the session raised it.
    asked: Vec<String>,
}

/// Run a batch the way the commit coordinator does: answer each need from
/// the world's committed state, one at a time, until the verdict.
fn run(limit: u64, envelopes: Vec<Envelope>, world: &World) -> Run {
    let batch = Batch { envelopes };
    let mut session = start(&model(limit), &batch);
    let mut asked = Vec::new();
    let mut step = session.step(Supplied::Missing);
    loop {
        match step {
            Step::Need(needs) => {
                assert_eq!(needs.len(), 1, "one need at a time");
                let supplied = match &needs[0] {
                    Need::ItemByPath { path, .. } => {
                        asked.push(format!("path {}", path.as_str()));
                        Supplied::Item(world.paths.get(path.as_str()).cloned())
                    }
                    Need::ItemVersion { item_id, version } => {
                        let key = (String::from(item_id.clone()), version.get());
                        asked.push(format!("version {}@{}", key.0, key.1));
                        match world.versions.get(&key) {
                            None => Supplied::Item(None),
                            Some(Answer::View(view)) => Supplied::Item(Some(view.clone())),
                            Some(Answer::Unreadable) => {
                                Supplied::Unreadable("the record failed its checksum".to_owned())
                            }
                        }
                    }
                    // Nothing in this world was erased: a cited version
                    // that is not committed is simply not there.
                    Need::Erased { .. } => Supplied::Erased(None),
                    other => panic!("a text write needs a path or a cited version: {other:?}"),
                };
                step = session.step(supplied);
            }
            Step::Done(verdict) => return Run { verdict, asked },
        }
    }
}

fn accepted(verdict: Verdict) -> Vec<AtomicOp> {
    match verdict {
        Verdict::Accept { effects, .. } => effects,
        other @ Verdict::Reject { .. } => panic!("expected accept, got {other:?}"),
    }
}

fn refused(verdict: Verdict) -> Violation {
    match verdict {
        Verdict::Reject { mut violations } => {
            assert_eq!(violations.len(), 1, "one violation per envelope");
            violations.remove(0)
        }
        other @ Verdict::Accept { .. } => panic!("expected reject, got {other:?}"),
    }
}

/// The written text and its provenance, from an accept with one put.
fn written(verdict: Verdict) -> (String, Vec<Derivation>) {
    let effects = accepted(verdict);
    assert_eq!(effects.len(), 1, "a write puts exactly one node");
    match effects.into_iter().next().unwrap() {
        AtomicOp::PutNode(node) => match node.value {
            NodeValue::Text { body, derivations } => (body, derivations),
            other => panic!("expected text, got {other:?}"),
        },
        other => panic!("expected a put, got {other:?}"),
    }
}

fn code_of(limit: u64, envelope: Envelope, world: &World) -> ErrorCode {
    refused(run(limit, vec![envelope], world).verdict).code
}

/// A world with a text source `t` (`héllo wörld`, 13 bytes; `é` and `ö`
/// take two) and a media source `m` (100 bytes), both at version 1.
fn sources() -> World {
    World::default()
        .at("src/t.md", text("t", 1, "héllo wörld", Vec::new()))
        .at("src/m.wav", media("m", 1, 100))
}

// ---- Table one: one citation, by what the cited version holds and its range.

#[test]
fn a_citation_without_a_committed_value_is_refused() {
    // Absent id, a version past the latest, a tombstone and another tenant's
    // id all reach the kernel as "no value at that version".
    for source in [
        cite("nobody", 1),
        cite_range("nobody", 1, range(RangeUnit::Bytes, 0, 0)),
        cite_range("nobody", 1, range(RangeUnit::Ms, 0, 10)),
        cite("t", 2),
    ] {
        let code = code_of(
            8,
            write("d.md", "derived", Some(claim(vec![source]))),
            &sources(),
        );
        assert_eq!(code, ErrorCode::SourceNotFound);
    }
}

#[test]
fn a_text_version_without_a_range_is_cited() {
    let run = run(
        8,
        vec![write("d.md", "derived", Some(claim(vec![cite("t", 1)])))],
        &sources(),
    );
    let (_, derivations) = written(run.verdict);
    assert_eq!(derivations.len(), 1);
    assert_eq!(run.asked, ["path d.md", "version t@1"]);
}

#[test]
fn a_text_byte_range_inside_the_body_on_boundaries_is_cited() {
    // `wörld` is bytes 7..=12, the last byte of the body.
    let source = cite_range("t", 1, range(RangeUnit::Bytes, 7, 12));
    let (_, derivations) = written(
        run(
            8,
            vec![write("d.md", "x", Some(claim(vec![source])))],
            &sources(),
        )
        .verdict,
    );
    assert_eq!(
        derivations[0].citations[0].range,
        Some(range(RangeUnit::Bytes, 7, 12))
    );
}

#[test]
fn a_text_byte_range_past_the_end_is_refused() {
    let source = cite_range("t", 1, range(RangeUnit::Bytes, 7, 13));
    let code = code_of(8, write("d.md", "x", Some(claim(vec![source]))), &sources());
    assert_eq!(code, ErrorCode::RangeInvalid);
}

#[test]
fn a_text_byte_range_off_a_character_boundary_is_refused() {
    // Byte 2 is inside `é` (bytes 1..=2): a start there, or an end at byte 1,
    // splits the character.
    for (from, to) in [(2, 4), (0, 1)] {
        let source = cite_range("t", 1, range(RangeUnit::Bytes, from, to));
        let code = code_of(8, write("d.md", "x", Some(claim(vec![source]))), &sources());
        assert_eq!(code, ErrorCode::RangeInvalid, "range {from}..={to}");
    }
}

#[test]
fn a_text_range_in_milliseconds_or_pages_is_refused() {
    for unit in [RangeUnit::Ms, RangeUnit::Pages] {
        let source = cite_range("t", 1, range(unit, 0, 1));
        let code = code_of(8, write("d.md", "x", Some(claim(vec![source]))), &sources());
        assert_eq!(code, ErrorCode::RangeInvalid, "unit {unit:?}");
    }
}

#[test]
fn a_media_version_without_a_range_is_cited() {
    let verdict = run(
        8,
        vec![write("d.md", "x", Some(claim(vec![cite("m", 1)])))],
        &sources(),
    )
    .verdict;
    assert_eq!(written(verdict).1.len(), 1);
}

#[test]
fn a_media_byte_range_inside_its_size_is_cited_and_past_it_is_refused() {
    let inside = cite_range("m", 1, range(RangeUnit::Bytes, 0, 99));
    let verdict = run(
        8,
        vec![write("d.md", "x", Some(claim(vec![inside])))],
        &sources(),
    )
    .verdict;
    assert_eq!(written(verdict).1.len(), 1);

    let past = cite_range("m", 1, range(RangeUnit::Bytes, 50, 100));
    let code = code_of(8, write("d.md", "x", Some(claim(vec![past]))), &sources());
    assert_eq!(code, ErrorCode::RangeInvalid);
}

#[test]
fn a_media_range_in_milliseconds_or_pages_is_cited_undecoded() {
    // The system does not decode media; a time or page range is taken as said.
    for unit in [RangeUnit::Ms, RangeUnit::Pages] {
        let source = cite_range("m", 1, range(unit, 0, 1_000_000));
        let verdict = run(
            8,
            vec![write("d.md", "x", Some(claim(vec![source])))],
            &sources(),
        )
        .verdict;
        assert_eq!(written(verdict).1.len(), 1, "unit {unit:?}");
    }
}

#[test]
fn a_past_version_of_a_deleted_item_is_still_cited() {
    // The item is gone from every path; its version 1 still has a value.
    let world = World::default().past(text("gone", 1, "kept", Vec::new()));
    let verdict = run(
        8,
        vec![write("d.md", "x", Some(claim(vec![cite("gone", 1)])))],
        &world,
    )
    .verdict;
    assert_eq!(written(verdict).1.len(), 1);
}

#[test]
fn an_item_may_cite_its_own_earlier_version() {
    let world = World::default().at("d.md", text("d", 1, "first", Vec::new()));
    let (_, derivations) = written(
        run(
            8,
            vec![write("d.md", "second", Some(claim(vec![cite("d", 1)])))],
            &world,
        )
        .verdict,
    );
    assert_eq!(derivations[0].citations[0].item_id, id("d"));
}

#[test]
fn a_cited_version_the_store_cannot_read_is_a_maintenance_refusal() {
    let world = sources().unreadable("old", 3);
    let code = code_of(
        8,
        write("d.md", "x", Some(claim(vec![cite("old", 3)]))),
        &world,
    );
    assert_eq!(code, ErrorCode::Maintenance);
}

#[test]
fn each_distinct_cited_version_is_asked_for_once() {
    let sources_twice = vec![
        cite("t", 1),
        cite_range("t", 1, range(RangeUnit::Bytes, 0, 0)),
        cite("m", 1),
    ];
    let run = run(
        8,
        vec![write("d.md", "x", Some(claim(sources_twice)))],
        &sources(),
    );
    assert_eq!(written(run.verdict).1[0].citations.len(), 3);
    assert_eq!(run.asked, ["path d.md", "version t@1", "version m@1"]);
}

// ---- Table one, `at`: the part of this call's text a source supports.

#[test]
fn at_inside_the_text_on_boundaries_is_accepted() {
    // `ünï` is bytes 0..=4: ü is 0..=1, n is 2, ï is 3..=4.
    let source = cite_at("t", 1, span(2, 4));
    let verdict = run(
        8,
        vec![write("d.md", "ünï", Some(claim(vec![source])))],
        &sources(),
    )
    .verdict;
    assert_eq!(written(verdict).1[0].citations[0].at, Some(span(2, 4)));
}

#[test]
fn at_past_the_end_or_off_a_boundary_is_refused() {
    for (from, to) in [(0, 5), (1, 2), (0, 3)] {
        let source = cite_at("t", 1, span(from, to));
        let code = code_of(
            8,
            write("d.md", "ünï", Some(claim(vec![source]))),
            &sources(),
        );
        assert_eq!(code, ErrorCode::RangeInvalid, "at {from}..={to}");
    }
}

#[test]
fn at_on_an_empty_text_is_refused_and_no_at_is_accepted() {
    let code = code_of(
        8,
        write("d.md", "", Some(claim(vec![cite_at("t", 1, span(0, 0))]))),
        &sources(),
    );
    assert_eq!(code, ErrorCode::RangeInvalid);

    let (_, derivations) = written(
        run(
            8,
            vec![write("d.md", "", Some(claim(vec![cite("t", 1)])))],
            &sources(),
        )
        .verdict,
    );
    assert_eq!(derivations[0].span, None, "an empty text has no span");
}

#[test]
fn at_on_an_append_is_judged_against_the_addition_only() {
    // The addition is 2 bytes; at 0..=2 would fit the whole body but not it.
    let world = sources().at("d.md", text("d", 1, "abcdef", Vec::new()));
    let code = code_of(
        8,
        append("d.md", "gh", Some(claim(vec![cite_at("t", 1, span(0, 2))]))),
        &world,
    );
    assert_eq!(code, ErrorCode::RangeInvalid);
}

// ---- The limit, counted over the item's provenance after the operation.

#[test]
fn four_citations_under_a_limit_of_four_are_accepted() {
    let four = vec![cite("t", 1), cite("m", 1), cite("t", 1), cite("m", 1)];
    let verdict = run(4, vec![write("d.md", "x", Some(claim(four)))], &sources()).verdict;
    assert_eq!(written(verdict).1[0].citations.len(), 4);
}

#[test]
fn five_citations_over_a_limit_of_four_are_refused() {
    let five = vec![cite("t", 1); 5];
    let run = run(4, vec![write("d.md", "x", Some(claim(five)))], &sources());
    assert_eq!(refused(run.verdict).code, ErrorCode::TooManySources);
    assert_eq!(
        run.asked,
        ["path d.md"],
        "the count is judged before any lookup"
    );
}

#[test]
fn an_append_counts_the_citations_already_on_the_item() {
    let three = Derivation {
        citations: vec![stored("t", "t", span(0, 2)).citations[0].clone(); 3],
        ..stored("transcript", "t", span(0, 2))
    };
    let world = sources().at("d.md", text("d", 1, "abc", vec![three.clone()]));
    let code = code_of(
        4,
        append("d.md", "de", Some(claim(vec![cite("t", 1), cite("m", 1)]))),
        &world,
    );
    assert_eq!(code, ErrorCode::TooManySources);

    // A write replaces the provenance, so the old three do not count.
    let verdict = run(
        4,
        vec![write(
            "d.md",
            "de",
            Some(claim(vec![cite("t", 1), cite("m", 1)])),
        )],
        &sources().at("d.md", text("d", 1, "abc", vec![three])),
    )
    .verdict;
    assert_eq!(written(verdict).1.len(), 1);
}

// ---- The fixed order: preconditions, count, at, then each citation.

#[test]
fn refusals_come_in_their_fixed_order_preconditions_first() {
    let world = sources().at("d.wav", media("d", 1, 10));
    let run = run(
        1,
        vec![write("d.wav", "x", Some(claim(vec![cite("nobody", 1); 2])))],
        &world,
    );
    assert_eq!(refused(run.verdict).code, ErrorCode::PathOccupied);
    assert_eq!(run.asked, ["path d.wav"], "no citation is looked up");
}

#[test]
fn refusals_come_in_their_fixed_order_count_before_at() {
    let bad_at = vec![cite_at("t", 1, span(0, 9)), cite("t", 1)];
    let code = code_of(1, write("d.md", "x", Some(claim(bad_at))), &sources());
    assert_eq!(code, ErrorCode::TooManySources);
}

#[test]
fn refusals_come_in_their_fixed_order_at_before_existence() {
    let source = cite_at("nobody", 1, span(0, 9));
    let run = run(
        8,
        vec![write("d.md", "x", Some(claim(vec![source])))],
        &sources(),
    );
    assert_eq!(refused(run.verdict).code, ErrorCode::RangeInvalid);
    assert_eq!(run.asked, ["path d.md"]);
}

#[test]
fn refusals_come_in_their_fixed_order_citations_in_request_order() {
    // The first citation's range fails before the second is looked up.
    let first_bad = vec![
        cite_range("t", 1, range(RangeUnit::Bytes, 0, 99)),
        cite("nobody", 1),
    ];
    let run = run(
        8,
        vec![write("d.md", "x", Some(claim(first_bad)))],
        &sources(),
    );
    assert_eq!(refused(run.verdict).code, ErrorCode::RangeInvalid);
    assert_eq!(run.asked, ["path d.md", "version t@1"]);
}

// ---- P-3: only committed versions can be cited.

#[test]
fn a_version_this_batch_produced_is_not_citable() {
    // `a` is new in this batch; its version 1 is not committed.
    let run = run(
        8,
        vec![
            write("a.md", "fresh", None),
            write("b.md", "x", Some(claim(vec![cite("minted-for-a.md", 1)]))),
        ],
        &World::default(),
    );
    assert_eq!(refused(run.verdict).code, ErrorCode::SourceNotFound);
}

#[test]
fn a_version_this_batch_overwrote_is_cited_as_committed() {
    // The batch moves `t` to version 2; version 2 is not citable, version 1
    // still is, and is judged by its committed body, not the batch's.
    let world = sources();
    let next = run(
        8,
        vec![
            write("src/t.md", "a much longer body than before", None),
            write("b.md", "x", Some(claim(vec![cite("t", 2)]))),
        ],
        &world,
    );
    assert_eq!(refused(next.verdict).code, ErrorCode::SourceNotFound);

    let committed = run(
        8,
        vec![
            write("src/t.md", "a much longer body than before", None),
            write(
                "b.md",
                "x",
                Some(claim(vec![cite_range(
                    "t",
                    1,
                    range(RangeUnit::Bytes, 0, 20),
                )])),
            ),
        ],
        &world,
    );
    assert_eq!(
        refused(committed.verdict).code,
        ErrorCode::RangeInvalid,
        "the range is judged against the committed 13-byte body"
    );
}

// ---- Table two: what each request leaves as the new value's provenance.

#[test]
fn a_new_item_written_without_a_claim_has_no_provenance() {
    let (_, derivations) = written(run(8, vec![write("d.md", "plain", None)], &sources()).verdict);
    assert_eq!(derivations, []);
}

#[test]
fn a_new_item_written_with_a_claim_has_one_record_over_the_whole_body() {
    let source = cite_at("t", 1, span(0, 1));
    let (body, derivations) = written(
        run(
            8,
            vec![write("d.md", "hello", Some(claim(vec![source])))],
            &sources(),
        )
        .verdict,
    );
    assert_eq!(body, "hello");
    assert_eq!(
        derivations,
        [Derivation {
            kind: "transcript".to_owned(),
            processor: "agent-a".to_owned(),
            span: Some(span(0, 4)),
            citations: vec![Citation {
                item_id: id("t"),
                version: version(1),
                range: None,
                at: Some(span(0, 1)),
            }],
        }]
    );
}

#[test]
fn a_plain_write_clears_the_provenance() {
    let world = sources().at(
        "d.md",
        text("d", 1, "abc", vec![stored("summary", "t", span(0, 2))]),
    );
    let (_, derivations) = written(run(8, vec![write("d.md", "new", None)], &world).verdict);
    assert_eq!(derivations, [], "the new value is not derived");
}

#[test]
fn a_write_with_a_claim_replaces_the_provenance() {
    let world = sources().at(
        "d.md",
        text(
            "d",
            1,
            "abc",
            vec![stored("a", "t", span(0, 0)), stored("b", "t", span(1, 2))],
        ),
    );
    let (_, derivations) = written(
        run(
            8,
            vec![write("d.md", "new", Some(claim(vec![cite("m", 1)])))],
            &world,
        )
        .verdict,
    );
    assert_eq!(derivations.len(), 1);
    assert_eq!(derivations[0].kind, "transcript");
    assert_eq!(derivations[0].span, Some(span(0, 2)));
}

#[test]
fn a_plain_append_keeps_the_provenance_and_leaves_the_addition_bare() {
    let kept = vec![stored("summary", "t", span(0, 2))];
    let world = sources().at("d.md", text("d", 1, "abc", kept.clone()));
    let (body, derivations) = written(run(8, vec![append("d.md", "def", None)], &world).verdict);
    assert_eq!(body, "abcdef");
    assert_eq!(derivations, kept);
}

#[test]
fn an_append_with_a_claim_adds_a_record_over_the_addition_shifted_by_the_old_body() {
    let kept = stored("summary", "t", span(0, 2));
    let world = sources().at("d.md", text("d", 1, "abc", vec![kept.clone()]));
    let source = cite_at("m", 1, span(1, 2));
    let (body, derivations) = written(
        run(
            8,
            vec![append("d.md", "def", Some(claim(vec![source])))],
            &world,
        )
        .verdict,
    );
    assert_eq!(body, "abcdef");
    assert_eq!(derivations.len(), 2);
    assert_eq!(derivations[0], kept);
    assert_eq!(
        derivations[1].span,
        Some(span(3, 5)),
        "the addition's bytes"
    );
    assert_eq!(
        derivations[1].citations[0].at,
        Some(span(4, 5)),
        "`at` is stored relative to the whole body"
    );
}

#[test]
fn an_append_with_a_claim_to_a_bare_text_adds_one_record() {
    let world = sources().at("d.md", text("d", 1, "abc", Vec::new()));
    let (_, derivations) = written(
        run(
            8,
            vec![append("d.md", "de", Some(claim(vec![cite("t", 1)])))],
            &world,
        )
        .verdict,
    );
    assert_eq!(derivations.len(), 1);
    assert_eq!(derivations[0].span, Some(span(3, 4)));
}

#[test]
fn a_move_carries_the_provenance_unchanged() {
    let kept = vec![stored("summary", "t", span(0, 2))];
    let world = sources().at("d.md", text("d", 1, "abc", kept.clone()));
    let mover = envelope(
        "item_move",
        "d.md",
        json!({"form": "move", "to": "e.md"}),
        None,
    );
    let (_, derivations) = written(run(8, vec![mover], &world).verdict);
    assert_eq!(derivations, kept);
}

#[test]
fn an_append_with_a_claim_to_a_missing_path_or_media_is_refused_as_before() {
    let with_claim = Some(claim(vec![cite("t", 1)]));
    assert_eq!(
        code_of(8, append("none.md", "x", with_claim.clone()), &sources()),
        ErrorCode::NotFound
    );
    assert_eq!(
        code_of(8, append("src/m.wav", "x", with_claim), &sources()),
        ErrorCode::WrongKind
    );
}

#[test]
fn a_derived_write_touches_only_the_written_item() {
    let effects = accepted(
        run(
            8,
            vec![write(
                "d.md",
                "x",
                Some(claim(vec![cite("t", 1), cite("m", 1)])),
            )],
            &sources(),
        )
        .verdict,
    );
    assert_eq!(effects.len(), 1, "one put, none on a source");
    let AtomicOp::PutNode(node) = &effects[0] else {
        panic!("expected a put, got {effects:?}");
    };
    assert_eq!(node.path, path("d.md"));
}

// ---- The range types refuse what they cannot hold.

#[test]
fn a_reversed_range_cannot_be_built() {
    assert!(ByteSpan::new(3, 2).is_none());
    assert!(SourceRange::new(RangeUnit::Ms, 3, 2).is_none());
    let one_byte = ByteSpan::new(2, 2).unwrap();
    assert_eq!((one_byte.start(), one_byte.end()), (2, 2));
    let wide = span(4, 9);
    assert_eq!((wide.start(), wide.end()), (4, 9), "a span keeps its ends");
    let pages = range(RangeUnit::Pages, 3, 7);
    assert_eq!(
        (pages.unit(), pages.start(), pages.end()),
        (RangeUnit::Pages, 3, 7)
    );
}

/// C22: appending at a path that holds nothing is refused `not_found`, and
/// the message names the tool that creates text. A real agent stopped here
/// at definition time, reading "the path does not exist" as "this store
/// cannot create text".
#[test]
fn appending_at_an_empty_path_is_refused_and_points_at_text_write() {
    let violation = refused(
        run(
            4,
            vec![append("notes/new.md", "hello", None)],
            &World::default(),
        )
        .verdict,
    );
    assert_eq!(violation.code, ErrorCode::NotFound);
    assert!(
        violation.message.contains("text_write"),
        "{}",
        violation.message
    );
}
