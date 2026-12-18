//! Layer-2 guards: registration and judgment.
//!
//! Guards C14 in the kernel: a guard is registered only when it compiles,
//! reads only the names its type gives it and calls only the standard
//! library; a literal `true` or `false` is reported degenerate and every
//! other guard undecided; a write that breaks a guard is refused under the
//! guard's name with its layer, severity and aggregation key; a guard that
//! fails, runs past its budget or is not a boolean refuses the write under
//! `guard.error` or `guard.budget`; a warning lets the write through and is
//! told on the receipt. Evaluating without a budget, letting a failure
//! pass, or stopping at the first problem turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Version};
use engram_kernel::constraint::{self, Covenant, GUARD_BUDGET, Layer, Liveness, Severity};
use engram_kernel::{
    ActiveModel, Attribution, Batch, Envelope, FieldDecl, FieldType, ItemValue, ItemView, Limits,
    Need, Ref, Schema, Step, Supplied, Target, TypeDecl, TypeKind, Verdict, Violation, start,
};
use serde_json::{Value, json};

fn field(number: u64, name: &str, value: FieldType) -> FieldDecl {
    FieldDecl {
        number,
        name: name.to_owned(),
        value,
        required: false,
    }
}

/// `task` with a title, a count and two times; `depends_on` between tasks.
fn schema() -> Schema {
    Schema {
        version: 2,
        next_type: 5,
        next_field: 5,
        types: vec![
            TypeDecl {
                number: 3,
                kind: TypeKind::Node,
                name: "task".to_owned(),
                fields: vec![
                    field(1, "title", FieldType::Text),
                    field(2, "n", FieldType::Integer),
                    field(3, "started_at", FieldType::Time),
                    field(4, "done_at", FieldType::Time),
                ],
                from: Vec::new(),
                to: Vec::new(),
            },
            TypeDecl {
                number: 4,
                kind: TypeKind::Edge,
                name: "depends_on".to_owned(),
                fields: Vec::new(),
                from: vec![3],
                to: vec![3],
            },
        ],
    }
}

fn kinds() -> Vec<TypeDecl> {
    schema().types
}

fn guard(name: &str, on_type: &str, program: &str) -> Value {
    json!({"kind": "guard", "name": name, "on_type": on_type, "program": program})
}

fn compiled(constraints: &[Value]) -> (Covenant, Vec<constraint::Check>) {
    constraint::compile(constraints, &kinds()).unwrap()
}

const DONE_AFTER_START: &str = "!has(self.done_at) || self.done_at >= self.started_at";

// --- registration --------------------------------------------------------------

#[test]
fn every_problem_of_a_covenant_is_reported_by_name() {
    let problems = constraint::compile(
        &[
            guard("syntax", "task", "self.n +"),
            guard("stranger", "task", "other.n == 1"),
            guard("clock", "task", "now() > self.started_at"),
            guard("nowhere", "ghost", "true"),
            guard("fine", "task", "self.n > 0"),
            guard("fine", "task", "self.n > 1"),
            json!({"kind": "shape", "name": "acyclic"}),
        ],
        &kinds(),
    )
    .unwrap_err();
    let named: Vec<(&str, &str)> = problems
        .iter()
        .map(|problem| (problem.constraint.as_str(), problem.rule))
        .collect();
    assert_eq!(
        named,
        [
            ("syntax", "guard.compile"),
            ("stranger", "guard.variable"),
            ("clock", "guard.function"),
            ("nowhere", "constraint.type"),
            ("fine", "constraint.duplicate"),
            ("acyclic", "constraint.shape"),
        ]
    );
}

#[test]
fn a_guard_on_an_edge_reads_its_ends_and_a_guard_on_a_node_only_itself() {
    compiled(&[guard("apart", "depends_on", "from.title != to.title")]);
    let problems = constraint::compile(
        &[guard("apart", "task", "from.title != self.title")],
        &kinds(),
    )
    .unwrap_err();
    assert_eq!(problems[0].rule, "guard.variable");
    assert!(
        problems[0].message.contains("`from`"),
        "{}",
        problems[0].message
    );
}

#[test]
fn registration_reports_a_literal_as_degenerate_and_the_rest_undecided() {
    let (_, checks) = compiled(&[
        guard("always", "task", "true"),
        guard("never", "task", "(false)"),
        guard("depends", "task", DONE_AFTER_START),
    ]);
    let liveness: Vec<(&str, Liveness)> = checks
        .iter()
        .map(|check| (check.guard.as_str(), check.liveness))
        .collect();
    assert_eq!(
        liveness,
        [
            ("always", Liveness::AlwaysAccepts),
            ("never", Liveness::AlwaysRejects),
            ("depends", Liveness::Undecided),
        ]
    );
}

// --- judgment, value by value --------------------------------------------------

fn task(fields: &[(u64, engram_kernel::FieldValue)]) -> Vec<(u64, engram_kernel::FieldValue)> {
    fields.to_vec()
}

fn time(text: &str) -> engram_kernel::FieldValue {
    engram_kernel::FieldValue::Time(text.to_owned())
}

fn judged(program: &str, fields: &[(u64, engram_kernel::FieldValue)]) -> Vec<Violation> {
    let (covenant, _) = compiled(&[guard("rule", "task", program)]);
    covenant.judge(&schema().types[0], fields, None)
}

fn rule_of(violation: &Violation) -> (&str, Severity, &str, Layer) {
    let rule = violation.rule.as_ref().unwrap();
    (
        rule.name.as_str(),
        rule.severity,
        rule.aggregation_key.as_str(),
        rule.layer,
    )
}

#[test]
fn a_guard_past_its_budget_is_refused_by_name() {
    let ten = "[1,2,3,4,5,6,7,8,9,10]";
    let heavy = format!("{ten}.all(a, {ten}.all(b, {ten}.all(c, a + b + c > self.n)))");
    let found = judged(&heavy, &task(&[(2, engram_kernel::FieldValue::Integer(0))]));
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].code, ErrorCode::ConstraintViolated);
    assert_eq!(
        rule_of(&found[0]),
        (
            "guard.budget",
            Severity::Error,
            "guard.budget @ task",
            Layer::Guards
        )
    );
    assert!(
        found[0].message.contains(&GUARD_BUDGET.to_string()),
        "{}",
        found[0].message
    );
    // Within the budget the same shape is judged.
    let light = format!("{ten}.all(a, a > self.n)");
    assert!(judged(&light, &task(&[(2, engram_kernel::FieldValue::Integer(0))])).is_empty());
}

#[test]
fn a_guard_that_fails_or_is_not_a_boolean_refuses_under_guard_error() {
    let n = task(&[(2, engram_kernel::FieldValue::Integer(4))]);
    for program in ["self.n / 0 > 1", "self.n + 1", "self.title == 'x'"] {
        let found = judged(program, &n);
        assert_eq!(found.len(), 1, "{program}");
        assert_eq!(
            rule_of(&found[0]),
            (
                "guard.error",
                Severity::Error,
                "guard.error @ task",
                Layer::Guards
            ),
            "{program}"
        );
    }
}

#[test]
fn a_time_compares_as_an_instant_whatever_its_offset() {
    // 10:00 at +08:00 is 02:00 UTC: before 03:00 UTC, so done is after start.
    let held = task(&[
        (3, time("2026-12-14T10:00:00+08:00")),
        (4, time("2026-12-14T03:00:00Z")),
    ]);
    assert!(judged(DONE_AFTER_START, &held).is_empty());
    let broken = task(&[
        (3, time("2026-12-14T03:00:00Z")),
        (4, time("2026-12-14T10:00:00+08:00")),
    ]);
    let found = judged(DONE_AFTER_START, &broken);
    assert_eq!(
        rule_of(&found[0]),
        ("rule", Severity::Error, "rule @ task", Layer::Guards)
    );
    // Without done_at the guard holds.
    assert!(
        judged(
            DONE_AFTER_START,
            &task(&[(3, time("2026-12-14T03:00:00Z"))])
        )
        .is_empty()
    );
}

// --- judgment through a session ------------------------------------------------

fn model(covenant: Covenant) -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item: 2,
        },
        policy: engram_kernel::policy::Policy::default(),
        covenant,
    }
}

fn id(value: &str) -> ItemId {
    ItemId::try_from(value).unwrap()
}

fn envelope(kind: &str, target: Target, payload: Value) -> Envelope {
    Envelope {
        kind: kind.to_owned(),
        target,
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

fn node(key: &str, fields: &Value) -> Envelope {
    envelope(
        "node_put",
        Target::Key {
            node_type: "task".to_owned(),
            key: key.to_owned(),
            item_id: id(&format!("minted-{key}")),
        },
        json!({"form": "node", "fields": fields}),
    )
}

/// Nodes that already stand, by key.
fn standing(nodes: &[(&str, &str)]) -> BTreeMap<String, ItemView> {
    nodes
        .iter()
        .map(|(key, title)| {
            (
                (*key).to_owned(),
                ItemView {
                    item_id: id(&format!("node-{key}")),
                    path: None,
                    version: Version::from(NonZeroU64::MIN),
                    value: ItemValue::Node {
                        type_number: 3,
                        key: (*key).to_owned(),
                        fields: vec![(1, engram_kernel::FieldValue::Text((*title).to_owned()))],
                        derivations: Vec::new(),
                    },
                },
            )
        })
        .collect()
}

fn decide(
    covenant: Covenant,
    nodes: &BTreeMap<String, ItemView>,
    envelopes: Vec<Envelope>,
) -> Verdict {
    let mut session = start(&model(covenant), &Batch { envelopes });
    let mut step = session.step(Supplied::Missing);
    loop {
        match step {
            Step::Need(needs) => {
                let supplied = match &needs[0] {
                    Need::Schema { .. } => Supplied::Schema(schema()),
                    Need::NodeByKey { key, .. } => Supplied::Item(nodes.get(key).cloned()),
                    Need::EdgeByEnds { .. } | Need::ItemById { .. } => Supplied::Item(None),
                    Need::EdgeCount { .. } => Supplied::Count(0),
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

fn times(started: &str, done: &str) -> Value {
    json!([
        {"name": "started_at", "type": "time", "value": started},
        {"name": "done_at", "type": "time", "value": done},
    ])
}

#[test]
fn a_write_that_breaks_a_guard_is_refused_with_its_rule_and_others_go_through() {
    let (covenant, _) = compiled(&[guard("done_after_start", "task", DONE_AFTER_START)]);
    let nodes = BTreeMap::new();
    let early = times("2026-12-14T10:00:00Z", "2026-12-14T09:00:00Z");
    let late = times("2026-12-14T09:00:00Z", "2026-12-14T10:00:00Z");
    match decide(
        covenant.clone(),
        &nodes,
        vec![node("a", &late), node("b", &early)],
    ) {
        Verdict::Reject { violations } => {
            assert_eq!(violations.len(), 1);
            assert_eq!(violations[0].index, 1, "the second envelope broke it");
            assert_eq!(
                rule_of(&violations[0]),
                (
                    "done_after_start",
                    Severity::Error,
                    "done_after_start @ task",
                    Layer::Guards
                )
            );
        }
        other @ Verdict::Accept { .. } => panic!("a broken guard refuses: {other:?}"),
    }
    assert!(matches!(
        decide(covenant, &nodes, vec![node("a", &late)]),
        Verdict::Accept { .. }
    ));
}

#[test]
fn every_guard_a_value_breaks_is_reported() {
    let (covenant, _) = compiled(&[
        guard("titled", "task", "has(self.title)"),
        guard("done_after_start", "task", DONE_AFTER_START),
    ]);
    let early = times("2026-12-14T10:00:00Z", "2026-12-14T09:00:00Z");
    match decide(covenant, &BTreeMap::new(), vec![node("a", &early)]) {
        Verdict::Reject { violations } => {
            let rules: Vec<&str> = violations.iter().map(|v| rule_of(v).0).collect();
            assert_eq!(rules, ["titled", "done_after_start"]);
        }
        other @ Verdict::Accept { .. } => panic!("{other:?}"),
    }
}

#[test]
fn a_warning_lets_the_write_through_and_is_told() {
    let mut warned = guard("titled", "task", "has(self.title)");
    warned["severity"] = json!("warning");
    let (covenant, _) = compiled(&[warned]);
    match decide(covenant, &BTreeMap::new(), vec![node("a", &json!([]))]) {
        Verdict::Accept { warnings, .. } => {
            assert_eq!(warnings.len(), 1);
            assert_eq!(warnings[0].code.as_str(), "constraint");
            assert!(
                warnings[0].message.contains("titled"),
                "{}",
                warnings[0].message
            );
            assert!(
                warnings[0].message.contains("warning"),
                "{}",
                warnings[0].message
            );
        }
        other @ Verdict::Reject { .. } => panic!("a warning does not refuse: {other:?}"),
    }
}

#[test]
fn a_guard_on_an_edge_reads_the_fields_of_its_ends() {
    let (covenant, _) = compiled(&[guard("apart", "depends_on", "from.title != to.title")]);
    let nodes = standing(&[("a", "same"), ("b", "same"), ("c", "other")]);
    let key = |key: &str| Ref::Key {
        node_type: "task".to_owned(),
        key: key.to_owned(),
    };
    let edge = |from: &str, to: &str| {
        envelope(
            "edge_put",
            Target::Ends {
                edge_type: "depends_on".to_owned(),
                from: key(from),
                to: key(to),
                item_id: id(&format!("edge-{from}-{to}")),
            },
            json!({"form": "edge", "fields": []}),
        )
    };
    match decide(covenant.clone(), &nodes, vec![edge("a", "b")]) {
        Verdict::Reject { violations } => assert_eq!(rule_of(&violations[0]).0, "apart"),
        other @ Verdict::Accept { .. } => panic!("{other:?}"),
    }
    assert!(matches!(
        decide(covenant, &nodes, vec![edge("a", "c")]),
        Verdict::Accept { .. }
    ));
}

/// An end whose fields a guard cannot read refuses the edge under
/// `guard.error`, as a value of its own that cannot be read does: the guard
/// is not asked about an end with no fields. A time the first layer admits
/// that the guard's clock cannot hold is such a field. Judging the edge as
/// if its end had no fields turns this red.
#[test]
fn an_end_a_guard_cannot_read_refuses_the_edge() {
    let (covenant, _) = compiled(&[guard(
        "done_in_time",
        "depends_on",
        "!has(from.done_at) || from.done_at < timestamp('2030-01-01T00:00:00Z')",
    )]);
    let mut nodes = standing(&[("b", "later")]);
    nodes.insert(
        "a".to_owned(),
        ItemView {
            item_id: id("node-a"),
            path: None,
            version: Version::from(NonZeroU64::MIN),
            value: ItemValue::Node {
                type_number: 3,
                key: "a".to_owned(),
                fields: vec![(4, time("0000-01-01T00:00:00Z"))],
                derivations: Vec::new(),
            },
        },
    );
    let key = |key: &str| Ref::Key {
        node_type: "task".to_owned(),
        key: key.to_owned(),
    };
    let edge = envelope(
        "edge_put",
        Target::Ends {
            edge_type: "depends_on".to_owned(),
            from: key("a"),
            to: key("b"),
            item_id: id("edge-a-b"),
        },
        json!({"form": "edge", "fields": []}),
    );
    match decide(covenant, &nodes, vec![edge]) {
        Verdict::Reject { violations } => {
            let (rule, severity, _, _) = rule_of(&violations[0]);
            assert_eq!((rule, severity), ("guard.error", Severity::Error));
        }
        other @ Verdict::Accept { .. } => panic!("an end that does not read: {other:?}"),
    }
}

/// A namespaced function the environment does not have is refused at
/// registration, not let through as an operator to fail at every write:
/// the language reads `math.greatest(..)` as a call on a name `math`, and
/// a guard reads no such name.
#[test]
fn a_namespaced_function_the_environment_lacks_is_refused_at_registration() {
    for program in [
        "math.greatest(self.n, 1) > 0",
        "strings.quote(self.title) != ''",
    ] {
        let problems = constraint::compile(&[guard("ns", "task", program)], &schema().types)
            .err()
            .unwrap_or_else(|| panic!("{program} registered"));
        assert!(
            problems
                .iter()
                .any(|problem| ["guard.function", "guard.variable"].contains(&problem.rule)),
            "{program}: {problems:?}"
        );
    }
}

/// A function the environment lacks is refused at registration whatever
/// its name is made of: an underscore is a letter of a function's name,
/// not the sign of an operator.
#[test]
fn a_function_the_environment_lacks_is_refused_even_with_an_underscore_in_its_name() {
    for program in ["send_mail(self.title)", "notify(self.title)"] {
        let problems = constraint::compile(&[guard("calls", "task", program)], &schema().types)
            .err()
            .unwrap_or_else(|| panic!("{program} registered"));
        assert!(
            problems
                .iter()
                .any(|problem| problem.rule == "guard.function"),
            "{program}: {problems:?}"
        );
    }
}

/// The layers are numbered as the contract says: fields 1, guards 2,
/// shapes 3.
#[test]
fn the_layers_are_numbered_one_to_three() {
    assert_eq!(
        [Layer::Fields, Layer::Guards, Layer::Shapes].map(Layer::number),
        [1, 2, 3]
    );
}

/// A constraint may not take a name the fixed rules use: its violations
/// would share their buckets. Names under `guard.` and `topology.` are
/// refused by name; others are as ever.
#[test]
fn a_constraint_named_like_a_fixed_rule_is_refused() {
    for name in ["guard.error", "topology.acyclic"] {
        let problems = constraint::compile(&[guard(name, "task", "true")], &schema().types)
            .err()
            .unwrap_or_else(|| panic!("{name} registered"));
        assert!(
            problems
                .iter()
                .any(|problem| problem.rule == "constraint.reserved"),
            "{name}: {problems:?}"
        );
    }
    compiled(&[guard("guarded", "task", "has(self.title)")]);
}
