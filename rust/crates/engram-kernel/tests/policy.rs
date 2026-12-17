//! Knowledge policy: the declaration checks, the three layers, and the
//! write a promise of immutability refuses.
//!
//! Guards C20 in the kernel: each row of totalization table seven is
//! answered as it says; for each facet the most specific rule holds, a
//! prefix over a type over the domain over the defaults, and the answer
//! names where it came from; two rules for one target that disagree are
//! `policy_conflict`; under a prefix whose history is immutable a text is
//! not overwritten, edited, moved away or deleted, and is appended to. A
//! prefix that is not the longest, or a check that lets an unkept promise
//! through, turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Path, Version};
use engram_kernel::constraint::Covenant;
use engram_kernel::policy::{Facts, History, Layer, Lineage, Policy, Source};
use engram_kernel::{
    ActiveModel, Attribution, Batch, Envelope, ItemValue, ItemView, Limits, Need, Schema, Step,
    Supplied, Target, Verdict, start,
};
use serde_json::{Value, json};

fn policy(rules: &Value) -> Policy {
    serde_json::from_value(json!({ "rules": rules })).unwrap()
}

fn checked(rules: &Value) -> Result<(), ErrorCode> {
    checked_with(rules, &Facts::default())
}

fn checked_with(rules: &Value, facts: &Facts) -> Result<(), ErrorCode> {
    policy(rules)
        .check(&["task"], facts)
        .map_err(|refusal| refusal.code)
}

// --- the declaration checks, row by row ---------------------------------------------

#[test]
fn each_row_of_the_declaration_table_is_answered_as_it_says() {
    let rows: [(&str, Value, Result<(), ErrorCode>); 14] = [
        (
            "history latest",
            json!([{"layer": "domain", "history": "latest"}]),
            Ok(()),
        ),
        (
            "history versioned",
            json!([{"layer": "domain", "history": "versioned"}]),
            Ok(()),
        ),
        (
            "history immutable",
            json!([{"layer": "prefix", "target": "law/", "history": "immutable"}]),
            Ok(()),
        ),
        (
            "attributes with value",
            json!([{"layer": "domain", "attributes": "with_value"}]),
            Ok(()),
        ),
        (
            "attributes latest only",
            json!([{"layer": "domain", "attributes": "latest_only"}]),
            Err(ErrorCode::Unsupported),
        ),
        (
            "lineage none and audit",
            json!([{"layer": "domain", "lineage": "audit"}, {"layer": "type", "target": "task", "lineage": "none"}]),
            Ok(()),
        ),
        (
            "full lineage over versions",
            json!([{"layer": "domain", "lineage": "full"}]),
            Ok(()),
        ),
        (
            "full lineage over latest",
            json!([{"layer": "domain", "lineage": "full", "history": "latest"}]),
            Err(ErrorCode::LineageNeedsHistory),
        ),
        (
            "retention forever and legal hold",
            json!([{"layer": "domain", "retention": {"kind": "forever"}}, {"layer": "prefix", "target": "case/", "retention": {"kind": "legal_hold", "basis": "litigation"}}]),
            Ok(()),
        ),
        (
            "retention period",
            json!([{"layer": "domain", "retention": {"kind": "period", "days": 30}}]),
            Err(ErrorCode::Unsupported),
        ),
        (
            "erasure on request",
            json!([{"layer": "domain", "retention": {"kind": "on_request"}}]),
            Ok(()),
        ),
        (
            "as of unsupported",
            json!([{"layer": "domain", "as_of": {"kind": "unsupported"}}]),
            Ok(()),
        ),
        (
            "as of a window",
            json!([{"layer": "domain", "as_of": {"kind": "window", "days": 7}}]),
            Err(ErrorCode::Unsupported),
        ),
        (
            "two rules for one target",
            json!([{"layer": "prefix", "target": "a/", "history": "immutable"}, {"layer": "prefix", "target": "a/", "history": "latest"}]),
            Err(ErrorCode::PolicyConflict),
        ),
    ];
    for (row, rules, answer) in rows {
        assert_eq!(checked(&rules), answer, "{row}");
    }
}

#[test]
fn the_declaration_checks_read_the_deployment_and_the_log() {
    let on_request = json!([{"layer": "domain", "retention": {"kind": "on_request"}}]);
    let with_backend = Facts {
        without_purge: vec!["files".to_owned()],
        ..Facts::default()
    };
    let refused = policy(&on_request)
        .check(&["task"], &with_backend)
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ErasureUnsupported);
    assert!(refused.message.contains("`files`"), "{}", refused.message);

    let with_plaintext = Facts {
        plaintext_at: Some(42),
        ..Facts::default()
    };
    let refused = policy(&on_request)
        .check(&["task"], &with_plaintext)
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ErasureUnsupported);
    assert!(refused.message.contains("42"), "{}", refused.message);

    let period = json!([{"layer": "domain", "retention": {"kind": "period", "days": 30}}]);
    assert_eq!(
        checked_with(&period, &Facts::default()),
        Err(ErrorCode::Unsupported)
    );
    let with_baseline = Facts {
        baseline: true,
        ..Facts::default()
    };
    assert_eq!(checked_with(&period, &with_baseline), Ok(()));

    let hold = json!([{
        "layer": "domain",
        "retention": {"kind": "legal_hold", "basis": "case 12", "until": 1_900_000_000u64}
    }]);
    assert_eq!(checked_with(&hold, &Facts::default()), Ok(()));
    let missing_basis = json!([{"layer": "domain", "retention": {"kind": "legal_hold"}}]);
    assert!(serde_json::from_value::<Policy>(json!({"rules": missing_basis})).is_err());
    let empty_basis =
        json!([{"layer": "domain", "retention": {"kind": "legal_hold", "basis": "  "}}]);
    let refused = policy(&empty_basis)
        .check(&["task"], &Facts::default())
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
}

#[test]
fn a_window_longer_than_what_is_kept_is_named_first() {
    assert_eq!(
        checked(&json!([{
            "layer": "domain",
            "retention": {"kind": "period", "days": 7},
            "as_of": {"kind": "window", "days": 30}
        }])),
        Err(ErrorCode::AsOfExceedsRetention)
    );
    // A window as long as what is kept is within it; what this deployment
    // cannot do is then the answer.
    assert_eq!(
        checked(&json!([{
            "layer": "domain",
            "retention": {"kind": "period", "days": 30},
            "as_of": {"kind": "window", "days": 30}
        }])),
        Err(ErrorCode::Unsupported)
    );
}

#[test]
fn a_rule_names_a_target_its_layer_has_and_a_type_that_is_declared() {
    for rules in [
        json!([{"layer": "domain", "target": "x", "history": "latest"}]),
        json!([{"layer": "prefix", "history": "latest"}]),
        json!([{"layer": "type", "target": "ghost", "history": "latest"}]),
    ] {
        assert_eq!(checked(&rules), Err(ErrorCode::InvalidRequest), "{rules}");
    }
    assert_eq!(
        checked(&json!([{"layer": "type", "target": "media", "history": "versioned"}])),
        Ok(())
    );
}

/// Agreement is checked before what the rules hold: the first rule alone
/// would break lineage, but with the second the domain's history is two
/// values, and that is the answer.
#[test]
fn a_conflict_is_answered_before_what_either_rule_would_hold() {
    assert_eq!(
        checked(&json!([
            {"layer": "domain", "lineage": "full", "history": "latest"},
            {"layer": "domain", "history": "versioned"}
        ])),
        Err(ErrorCode::PolicyConflict)
    );
}

/// Rules for one target conflict only on a facet they give two values:
/// naming different facets, or one facet the same way, they stand.
#[test]
fn rules_for_one_target_that_agree_stand() {
    assert_eq!(
        checked(&json!([
            {"layer": "prefix", "target": "law/", "history": "immutable"},
            {"layer": "prefix", "target": "law/", "lineage": "audit"},
            {"layer": "domain", "history": "versioned"},
            {"layer": "domain", "history": "versioned"}
        ])),
        Ok(())
    );
}

// --- three layers -------------------------------------------------------------------

#[test]
fn the_most_specific_rule_holds_and_says_where_it_came_from() {
    let declared = policy(&json!([
        {"layer": "domain", "history": "latest", "lineage": "audit"},
        {"layer": "type", "target": "text", "history": "versioned"},
        {"layer": "prefix", "target": "law/", "history": "immutable"},
        {"layer": "prefix", "target": "law/drafts/", "history": "versioned"},
    ]));
    let at = |type_name: &str, path: Option<&str>| declared.effective(type_name, path);
    assert_eq!(
        at("text", Some("law/drafts/a.md")).history,
        (
            History::Versioned,
            Source::Rule(Layer::Prefix("law/drafts/".to_owned()))
        )
    );
    assert_eq!(
        at("text", Some("law/a.md")).history,
        (
            History::Immutable,
            Source::Rule(Layer::Prefix("law/".to_owned()))
        )
    );
    assert_eq!(
        at("text", Some("notes/a.md")).history,
        (
            History::Versioned,
            Source::Rule(Layer::Type("text".to_owned()))
        )
    );
    assert_eq!(
        at("task", None).history,
        (History::Latest, Source::Rule(Layer::Domain))
    );
    assert_eq!(
        at("task", None).lineage,
        (Lineage::Audit, Source::Rule(Layer::Domain))
    );
    let none = Policy::default().effective("task", None);
    assert_eq!(none.history, (History::Versioned, Source::Default));
}

// --- the write a promise refuses ----------------------------------------------------

fn id(value: &str) -> ItemId {
    ItemId::try_from(value).unwrap()
}

fn envelope(kind: &str, path: &str, payload: Value) -> Envelope {
    Envelope {
        kind: kind.to_owned(),
        target: Target::Path {
            path: Path::try_from(path).unwrap(),
            item_id: id("minted"),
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

/// Judge one envelope against a text `law/a.md` and `notes/a.md` that
/// stand, under `declared`.
fn judge(declared: &Policy, written: Envelope) -> Verdict {
    let model = ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item: 2,
        },
        policy: declared.clone(),
        covenant: Covenant::default(),
    };
    let standing = |path: &str| ItemView {
        item_id: id(&format!("item-{path}")),
        path: Some(Path::try_from(path).unwrap()),
        version: Version::from(NonZeroU64::MIN),
        value: ItemValue::Text {
            body: "kept".to_owned(),
            derivations: Vec::new(),
        },
    };
    let mut session = start(
        &model,
        &Batch {
            envelopes: vec![written],
        },
    );
    let mut step = session.step(Supplied::Missing);
    loop {
        match step {
            Step::Need(needs) => {
                let supplied = match &needs[0] {
                    Need::ItemByPath { path, .. } => Supplied::Item(
                        ["law/a.md", "notes/a.md"]
                            .contains(&path.as_str())
                            .then(|| standing(path.as_str())),
                    ),
                    Need::Schema { .. } => Supplied::Schema(Schema::empty()),
                    Need::EdgeCount { .. } => Supplied::Count(0),
                    Need::ItemById { item_id } => Supplied::Item(
                        ["law/a.md", "notes/a.md"]
                            .iter()
                            .find(|path| format!("item-{path}") == item_id.as_str())
                            .map(|path| standing(path)),
                    ),
                    // No item here was erased.
                    Need::Erased { .. } => Supplied::Erased(None),
                    other => panic!("not asked here: {other:?}"),
                };
                step = session.step(supplied);
            }
            Step::Done(verdict) => return verdict,
        }
    }
}

fn code(verdict: &Verdict) -> Option<ErrorCode> {
    match verdict {
        Verdict::Reject { violations } => Some(violations[0].code),
        Verdict::Accept { .. } => None,
    }
}

#[test]
fn under_an_immutable_prefix_a_text_is_appended_to_and_nothing_else() {
    let declared = policy(&json!([{"layer": "prefix", "target": "law/", "history": "immutable"}]));
    let put = |path| envelope("text_put", path, json!({"form": "text", "body": "changed"}));
    let append = |path| {
        envelope(
            "text_append",
            path,
            json!({"form": "text_append", "addition": " more"}),
        )
    };
    let moved = |path| {
        envelope(
            "item_move",
            path,
            json!({"form": "move", "to": "elsewhere.md"}),
        )
    };
    let deleted = |path| envelope("item_delete", path, json!({"form": "delete"}));
    for (case, written) in [
        ("overwrite", put("law/a.md")),
        ("move away", moved("law/a.md")),
        ("delete", deleted("law/a.md")),
    ] {
        assert_eq!(
            code(&judge(&declared, written)),
            Some(ErrorCode::ImmutableValue),
            "{case}"
        );
    }
    let edited = Envelope {
        kind: "text_edit".to_owned(),
        target: Target::Item {
            item_id: id("item-law/a.md"),
        },
        payload: json!({"form": "text_edit", "edits": [{"range": {"start": 0, "end": 4}, "new_text": "lost"}]}),
        based_on: Some(Version::from(NonZeroU64::MIN)),
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "test".to_owned(),
            occurred_at: "unix:1".to_owned(),
            parent_tx: None,
        },
    };
    assert_eq!(
        code(&judge(&declared, edited)),
        Some(ErrorCode::ImmutableValue),
        "an edit replaces parts"
    );
    assert_eq!(code(&judge(&declared, append("law/a.md"))), None, "append");
    assert_eq!(code(&judge(&declared, put("law/b.md"))), None, "a new text");
    for written in [put("notes/a.md"), deleted("notes/a.md")] {
        assert_eq!(code(&judge(&declared, written)), None, "outside the prefix");
    }
    assert_eq!(
        code(&judge(&Policy::default(), put("law/a.md"))),
        None,
        "without the rule"
    );
}

/// Full lineage over a latest history is refused wherever the two meet,
/// not only where the lineage rule is placed: a latest history under a
/// prefix or on a type, beneath full lineage of the domain or of the type,
/// is the same promise. Each pair placed apart, and kept apart, decides.
/// Judging only the lineage rule's own target turns this red.
#[test]
fn full_lineage_over_a_latest_history_is_refused_wherever_they_meet() {
    for (case, rules) in [
        (
            "domain lineage, prefix history",
            json!([
                {"layer": "domain", "lineage": "full"},
                {"layer": "prefix", "target": "raw/", "history": "latest"},
            ]),
        ),
        (
            "domain lineage, type history",
            json!([
                {"layer": "domain", "lineage": "full"},
                {"layer": "type", "target": "task", "history": "latest"},
            ]),
        ),
        (
            "media lineage, prefix history",
            json!([
                {"layer": "type", "target": "media", "lineage": "full"},
                {"layer": "prefix", "target": "raw/", "history": "latest"},
            ]),
        ),
    ] {
        assert_eq!(
            checked(&rules),
            Err(ErrorCode::LineageNeedsHistory),
            "{case}"
        );
    }
    // Every type a rule names is versioned, and a type no rule names, one
    // declared later, still keeps the latest only under full lineage.
    assert_eq!(
        checked(&json!([
            {"layer": "domain", "lineage": "full", "history": "latest"},
            {"layer": "prefix", "target": "raw/", "history": "versioned"},
            {"layer": "type", "target": "text", "history": "versioned"},
            {"layer": "type", "target": "media", "history": "versioned"},
            {"layer": "type", "target": "task", "history": "versioned"},
        ])),
        Err(ErrorCode::LineageNeedsHistory),
        "a type no rule names"
    );
    assert_eq!(
        checked(&json!([
            {"layer": "domain", "lineage": "full"},
            {"layer": "prefix", "target": "raw/", "history": "immutable"},
        ])),
        Ok(())
    );
}

// --- how a rule is read and named ---------------------------------------------------

/// An empty target is no target: a type rule and a prefix rule each name
/// theirs, and the refusal says so rather than looking the name up.
#[test]
fn an_empty_target_is_refused_as_no_target() {
    for rules in [
        json!([{"layer": "type", "target": "", "history": "latest"}]),
        json!([{"layer": "prefix", "target": "", "history": "latest"}]),
    ] {
        let refused = policy(&rules)
            .check(&["task"], &Facts::default())
            .unwrap_err();
        assert_eq!(
            (refused.code, refused.message.as_str()),
            (
                ErrorCode::InvalidRequest,
                "a type rule names its type and a prefix rule its prefix"
            ),
            "{rules}"
        );
    }
}

/// A refusal names the target of the rules it is about as they name it.
#[test]
fn a_conflict_names_the_target_it_is_on() {
    for (rules, named) in [
        (
            json!([{"layer": "domain", "history": "latest"}, {"layer": "domain", "history": "versioned"}]),
            "the domain",
        ),
        (
            json!([{"layer": "type", "target": "task", "history": "latest"}, {"layer": "type", "target": "task", "history": "versioned"}]),
            "type `task`",
        ),
        (
            json!([{"layer": "prefix", "target": "law/", "history": "latest"}, {"layer": "prefix", "target": "law/", "history": "versioned"}]),
            "prefix `law/`",
        ),
    ] {
        let refused = policy(&rules)
            .check(&["task"], &Facts::default())
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::PolicyConflict, "{rules}");
        assert!(
            refused
                .message
                .starts_with(&format!("two rules for {named} give")),
            "{}",
            refused.message
        );
    }
}

/// Where a policy's answer came from is said as a rule says it: the
/// layer's name and its target.
#[test]
fn a_layer_says_its_name_and_its_target() {
    let (domain, task, law) = (
        Layer::Domain,
        Layer::Type("task".to_owned()),
        Layer::Prefix("law/".to_owned()),
    );
    assert_eq!(
        [domain.parts(), task.parts(), law.parts()],
        [
            ("domain", None),
            ("type", Some("task")),
            ("prefix", Some("law/"))
        ]
    );
}

/// A covenant keeps its policy as an object: an empty one is no rules, and
/// one that does not read is refused, not taken for the default.
#[test]
fn a_policy_reads_from_a_covenant_s_object_or_is_refused() {
    let read = |value: Value| Policy::parse(value.as_object().unwrap());
    assert_eq!(read(json!({})).unwrap().rules.len(), 0);
    assert_eq!(
        read(json!({"rules": [{"layer": "domain", "history": "latest"}]}))
            .unwrap()
            .rules
            .len(),
        1
    );
    let refused = read(json!({"rules": [{"layer": "nowhere"}]})).unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
}
