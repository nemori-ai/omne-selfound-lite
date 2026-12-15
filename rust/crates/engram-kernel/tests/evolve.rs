//! Evolution classes: the table, the SMT classifier's answers, and
//! soundness on random definitions and instances.
//!
//! Guards C19 in the kernel: each row of the classification table gives its
//! class and names what caused it; a whole change is the join of its parts;
//! on a field's presence and on degree bounds every pair of definitions
//! gets the class the SMT classifier in the evolution verification gives
//! (its answers are kept in a fixture it generated); and whenever a change
//! is classified relaxing, every instance the old definition admits the new
//! one admits too. Looking at one bound of an interval only, or calling a
//! changed guard relaxing, turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

use engram_kernel::constraint::ConstraintDecl;
use engram_kernel::evolution::{Class, Definition, admits, classify};
use engram_kernel::policy::Policy;
use engram_kernel::{FieldDecl, FieldType, FieldValue, TypeDecl, TypeKind};
use serde_json::{Value, json};

fn optional(number: u64, name: &str) -> FieldDecl {
    FieldDecl {
        number,
        name: name.to_owned(),
        value: FieldType::Text,
        required: false,
    }
}

fn required(number: u64, name: &str) -> FieldDecl {
    FieldDecl {
        required: true,
        ..optional(number, name)
    }
}

fn node(number: u64, name: &str, fields: Vec<FieldDecl>) -> TypeDecl {
    TypeDecl {
        number,
        kind: TypeKind::Node,
        name: name.to_owned(),
        fields,
        from: Vec::new(),
        to: Vec::new(),
    }
}

fn edge(number: u64, name: &str, from: Vec<u64>, to: Vec<u64>) -> TypeDecl {
    TypeDecl {
        number,
        kind: TypeKind::Edge,
        name: name.to_owned(),
        fields: Vec::new(),
        from,
        to,
    }
}

/// `task` with an optional `owner`, `team`, and `depends_on` from a task to
/// a task.
fn base() -> Vec<TypeDecl> {
    vec![
        node(3, "task", vec![optional(1, "owner")]),
        node(4, "team", Vec::new()),
        edge(5, "depends_on", vec![3], vec![3]),
    ]
}

fn constraints(values: &[Value]) -> Vec<ConstraintDecl> {
    values
        .iter()
        .map(|value| serde_json::from_value(value.clone()).unwrap())
        .collect()
}

fn class_of(
    old: (&[TypeDecl], &[ConstraintDecl]),
    new: (&[TypeDecl], &[ConstraintDecl]),
) -> (Class, Vec<String>) {
    let classified = classify(
        &Definition {
            types: old.0,
            constraints: old.1,
            policy: &Policy::default(),
        },
        &Definition {
            types: new.0,
            constraints: new.1,
            policy: &Policy::default(),
        },
    );
    (
        classified.class,
        classified
            .causes
            .iter()
            .map(|cause| cause.element.clone())
            .collect(),
    )
}

fn types_only(new: &[TypeDecl]) -> (Class, Vec<String>) {
    class_of((&base(), &[]), (new, &[]))
}

fn shape(properties: &Value) -> Value {
    let mut declared = json!({"kind": "shape", "name": "s", "edge_type": "depends_on"});
    for (property, value) in properties.as_object().unwrap() {
        declared[property] = value.clone();
    }
    declared
}

fn guard(program: &str) -> Value {
    json!({"kind": "guard", "name": "g", "on_type": "task", "program": program})
}

fn constraints_only(old: &[Value], new: &[Value]) -> Class {
    let types = base();
    class_of((&types, &constraints(old)), (&types, &constraints(new))).0
}

// --- the table, row by row ------------------------------------------------------

#[test]
fn layer_one_relaxations_are_relaxing() {
    let mut added_type = base();
    added_type.push(node(6, "goal", Vec::new()));
    let mut added_field = base();
    added_field[0].fields.push(optional(2, "due"));
    let mut more_ends = base();
    more_ends[2].to.push(4);
    for (case, new) in [
        ("a type", added_type),
        ("an optional field", added_field),
        ("an end type", more_ends),
    ] {
        assert_eq!(types_only(&new).0, Class::Relaxing, "{case}");
    }
    let mut was_required = base();
    was_required[0].fields[0].required = true;
    let (class, _) = class_of((&was_required, &[]), (&base(), &[]));
    assert_eq!(class, Class::Relaxing, "required to optional");
}

#[test]
fn layer_one_tightenings_are_tightening_and_name_their_element() {
    let mut was_required = base();
    was_required[0].fields[0].required = true;
    assert_eq!(
        types_only(&was_required),
        (Class::Tightening, vec!["task.owner".to_owned()])
    );
    let mut fewer_ends = base();
    fewer_ends[2].to.clear();
    assert_eq!(
        types_only(&fewer_ends).0,
        Class::Tightening,
        "an end type removed"
    );
    let mut no_team = base();
    no_team.remove(1);
    assert_eq!(
        types_only(&no_team),
        (Class::Tightening, vec!["team".to_owned()])
    );
    let mut no_owner = base();
    no_owner[0].fields.clear();
    assert_eq!(
        types_only(&no_owner).0,
        Class::Tightening,
        "a field removed"
    );
    let mut new_required = base();
    new_required[0].fields.push(required(2, "due"));
    assert_eq!(
        types_only(&new_required).0,
        Class::Tightening,
        "a new required field"
    );
    let mut retyped = base();
    retyped[0].fields[0].value = FieldType::Integer;
    assert_eq!(
        types_only(&retyped).0,
        Class::Incomparable,
        "a value type changed"
    );
}

#[test]
fn shapes_grow_and_shrink_by_their_properties_and_bounds() {
    let acyclic = shape(&json!({"acyclic": true}));
    let tree = shape(&json!({"acyclic": true, "functional": true}));
    assert_eq!(
        constraints_only(&[], std::slice::from_ref(&acyclic)),
        Class::Tightening
    );
    assert_eq!(
        constraints_only(std::slice::from_ref(&acyclic), std::slice::from_ref(&tree)),
        Class::Tightening
    );
    assert_eq!(
        constraints_only(std::slice::from_ref(&tree), std::slice::from_ref(&acyclic)),
        Class::Relaxing
    );
    let narrow = shape(&json!({"out": {"max": 2}}));
    let wide = shape(&json!({"out": {"max": 5}}));
    assert_eq!(
        constraints_only(std::slice::from_ref(&wide), std::slice::from_ref(&narrow)),
        Class::Tightening
    );
    assert_eq!(constraints_only(&[narrow], &[wide]), Class::Relaxing);
    let functional = shape(&json!({"functional": true}));
    assert_eq!(
        constraints_only(std::slice::from_ref(&acyclic), &[functional]),
        Class::Incomparable,
        "a property gained and one lost"
    );
    let inverse = shape(&json!({"inverse_functional": true}));
    assert_eq!(
        constraints_only(&[], std::slice::from_ref(&inverse)),
        Class::Tightening
    );
    assert_eq!(constraints_only(&[inverse], &[]), Class::Relaxing);
    // A bound that only warns refuses nothing.
    let warned = shape(&json!({"out": {"max": 1}, "severity": "warning"}));
    assert_eq!(constraints_only(&[], &[warned]), Class::Equivalent);
    // Names do not matter: the same properties under another name.
    let mut renamed = acyclic.clone();
    renamed["name"] = json!("other");
    assert_eq!(constraints_only(&[acyclic], &[renamed]), Class::Equivalent);
}

#[test]
fn a_guard_added_tightens_removed_relaxes_and_changed_is_incomparable() {
    let titled = guard("has(self.owner)");
    assert_eq!(
        constraints_only(&[], std::slice::from_ref(&titled)),
        Class::Tightening
    );
    assert_eq!(
        constraints_only(std::slice::from_ref(&titled), &[]),
        Class::Relaxing
    );
    assert_eq!(
        constraints_only(std::slice::from_ref(&titled), &[guard("self.owner != ''")]),
        Class::Incomparable
    );
    let mut warned = titled.clone();
    warned["severity"] = json!("warning");
    assert_eq!(
        constraints_only(std::slice::from_ref(&titled), &[warned]),
        Class::Relaxing
    );
    assert_eq!(
        constraints_only(std::slice::from_ref(&titled), std::slice::from_ref(&titled)),
        Class::Equivalent
    );
}

#[test]
fn a_whole_change_is_the_join_of_its_parts() {
    assert_eq!(types_only(&base()), (Class::Equivalent, Vec::new()));
    let mut both = base();
    both[0].fields[0].required = true;
    both.push(node(6, "goal", Vec::new()));
    let (class, causes) = types_only(&both);
    assert_eq!(class, Class::Incomparable);
    assert_eq!(causes, ["task.owner", "goal"]);
    let mut two = base();
    two[0].fields[0].required = true;
    two[2].to.clear();
    assert_eq!(types_only(&two).0, Class::Tightening);
}

// --- against the SMT classifier's answers -------------------------------------------

fn answers() -> Value {
    serde_json::from_str(include_str!("fixtures/evolve-answers.json")).unwrap()
}

fn expected(class: &Value) -> Class {
    match class.as_str().unwrap() {
        "WIDENING" => Class::Relaxing,
        "NARROWING" => Class::Tightening,
        "EQUIVALENT" => Class::Equivalent,
        _ => Class::Incomparable,
    }
}

#[test]
fn a_field_s_presence_is_classified_as_the_smt_classifier_answers() {
    let answers = answers();
    let pairs = answers["fields"].as_array().unwrap();
    assert_eq!(pairs.len(), 4);
    for pair in pairs {
        let mut old = base();
        old[0].fields[0].required = pair["old_required"].as_bool().unwrap();
        let mut new = base();
        new[0].fields[0].required = pair["new_required"].as_bool().unwrap();
        let (class, _) = class_of((&old, &[]), (&new, &[]));
        assert_eq!(class, expected(&pair["class"]), "{pair}");
    }
}

#[test]
fn every_pair_of_degree_bounds_is_classified_as_the_smt_classifier_answers() {
    let answers = answers();
    let pairs = answers["degrees"].as_array().unwrap();
    assert!(pairs.len() > 150, "the fixture holds the whole grid");
    let declared = |bounds: &Value| -> Vec<Value> {
        let mut out = serde_json::Map::new();
        if bounds["min"].as_u64() != Some(0) {
            out.insert("min".to_owned(), bounds["min"].clone());
        }
        if !bounds["max"].is_null() {
            out.insert("max".to_owned(), bounds["max"].clone());
        }
        if out.is_empty() {
            Vec::new()
        } else {
            vec![shape(&json!({"out": out}))]
        }
    };
    for (way, side) in [("out", "out"), ("in", "in")] {
        for pair in pairs {
            let rename = |declared: Vec<Value>| -> Vec<Value> {
                declared
                    .into_iter()
                    .map(|mut shape| {
                        let bounds = shape["out"].take();
                        shape.as_object_mut().unwrap().remove("out");
                        shape[side] = bounds;
                        shape
                    })
                    .collect()
            };
            let class = constraints_only(
                &rename(declared(&pair["old"])),
                &rename(declared(&pair["new"])),
            );
            assert_eq!(class, expected(&pair["class"]), "{way}: {pair}");
        }
    }
}

// --- soundness on random definitions and instances ----------------------------------

/// A small, seeded generator: the same seed gives the same cases.
struct Choose(u64);

impl Choose {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }

    fn flip(&mut self) -> bool {
        self.below(2) == 1
    }
}

/// `task` with three optional or required fields.
fn task(required: [bool; 3]) -> TypeDecl {
    node(
        3,
        "task",
        ["a", "b", "c"]
            .iter()
            .zip(1..)
            .zip(required)
            .map(|((name, number), needed)| FieldDecl {
                required: needed,
                ..optional(number, name)
            })
            .collect(),
    )
}

#[test]
fn a_change_classified_relaxing_admits_every_instance_the_old_one_admits() {
    let mut choose = Choose(0x5851_f42d_4c95_7f2d);
    let mut relaxing = 0;
    for _ in 0..2_000 {
        let old = task([choose.flip(), choose.flip(), choose.flip()]);
        let new = task([choose.flip(), choose.flip(), choose.flip()]);
        let bound = |choose: &mut Choose| -> (u64, Option<u64>) {
            let low = choose.below(3);
            let high = (choose.below(3) > 0).then(|| low + choose.below(3));
            (low, high)
        };
        let (old_bound, new_bound) = (bound(&mut choose), bound(&mut choose));
        let declared = |(low, high): (u64, Option<u64>)| {
            let mut out = json!({"min": low});
            if let Some(high) = high {
                out["max"] = json!(high);
            }
            constraints(&[shape(&json!({"out": out}))])
        };
        let old_types = [old.clone(), edge(5, "depends_on", vec![3], vec![3])];
        let new_types = [new.clone(), edge(5, "depends_on", vec![3], vec![3])];
        let (old_constraints, new_constraints) = (declared(old_bound), declared(new_bound));
        let class = classify(
            &Definition {
                types: &old_types,
                constraints: &old_constraints,
                policy: &Policy::default(),
            },
            &Definition {
                types: &new_types,
                constraints: &new_constraints,
                policy: &Policy::default(),
            },
        )
        .class;
        if !matches!(class, Class::Relaxing | Class::Equivalent) {
            continue;
        }
        relaxing += 1;
        for _ in 0..8 {
            let fields: Vec<(u64, FieldValue)> = (1..=3)
                .filter(|_| choose.flip())
                .map(|number| (number, FieldValue::Text("x".to_owned())))
                .collect();
            if admits(&old, &fields).is_empty() {
                assert!(
                    admits(&new, &fields).is_empty(),
                    "{old:?} -> {new:?} drops {fields:?}"
                );
            }
            let degree = choose.below(6);
            let within = |(low, high): (u64, Option<u64>)| {
                degree >= low && high.is_none_or(|high| degree <= high)
            };
            if within(old_bound) {
                assert!(
                    within(new_bound),
                    "{old_bound:?} -> {new_bound:?} drops degree {degree}"
                );
            }
        }
    }
    assert!(
        relaxing > 50,
        "enough relaxing cases to mean something: {relaxing}"
    );
}

#[test]
fn a_value_is_admitted_only_with_every_required_field_of_its_type() {
    let decl = task([true, false, false]);
    assert!(admits(&decl, &[(1, FieldValue::Text("x".to_owned()))]).is_empty());
    let missing = admits(&decl, &[(2, FieldValue::Text("x".to_owned()))]);
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].code, engram_contract::ErrorCode::FieldMissing);
    let mistyped = admits(&decl, &[(1, FieldValue::Integer(1))]);
    assert_eq!(mistyped[0].code, engram_contract::ErrorCode::FieldType);
    let undeclared = admits(
        &decl,
        &[
            (1, FieldValue::Text("x".to_owned())),
            (9, FieldValue::Boolean(true)),
        ],
    );
    assert_eq!(
        undeclared[0].code,
        engram_contract::ErrorCode::FieldUndeclared
    );
}

// --- the class's name, the policy, a type that changes kind -------------------

#[test]
fn each_class_answers_by_its_name() {
    assert_eq!(
        [
            Class::Equivalent,
            Class::Relaxing,
            Class::Tightening,
            Class::Incomparable
        ]
        .map(Class::as_str),
        ["equivalent", "relaxing", "tightening", "incomparable"]
    );
}

fn policy(rules: &Value) -> Policy {
    serde_json::from_value(json!({ "rules": rules })).unwrap()
}

fn policy_class(old: &Value, new: &Value) -> (Class, Vec<String>) {
    let types = base();
    let (old, new) = (policy(old), policy(new));
    let classified = classify(
        &Definition {
            types: &types,
            constraints: &[],
            policy: &old,
        },
        &Definition {
            types: &types,
            constraints: &[],
            policy: &new,
        },
    );
    (
        classified.class,
        classified
            .causes
            .iter()
            .map(|cause| cause.element.clone())
            .collect(),
    )
}

/// Policies are not ordered: a rule added, removed or changed is
/// incomparable; the same rules in another order are no change.
#[test]
fn a_policy_changed_in_any_way_is_incomparable_and_its_rules_reordered_are_not() {
    let latest = || json!({"layer": "domain", "history": "latest"});
    let immutable = || json!({"layer": "prefix", "target": "law/", "history": "immutable"});
    let versioned = || json!({"layer": "domain", "history": "versioned"});
    assert_eq!(
        policy_class(
            &json!([latest(), immutable()]),
            &json!([immutable(), latest()])
        ),
        (Class::Equivalent, Vec::new())
    );
    for (old, new) in [
        (json!([latest()]), json!([latest(), immutable()])),
        (json!([latest(), immutable()]), json!([latest()])),
        (json!([latest()]), json!([versioned()])),
    ] {
        assert_eq!(
            policy_class(&old, &new),
            (Class::Incomparable, vec!["policy".to_owned()]),
            "{old} to {new}"
        );
    }
}

/// A type that turns from a node into an edge, or back, is incomparable:
/// none of its values can stand as the other kind.
#[test]
fn a_type_that_changes_kind_is_incomparable() {
    let mut changed = base();
    changed[1] = edge(4, "team", vec![3], vec![3]);
    assert_eq!(
        types_only(&changed),
        (Class::Incomparable, vec!["team".to_owned()])
    );
}

/// A time field admits a moment and nothing that does not read as one.
#[test]
fn a_time_field_admits_a_moment() {
    let decl = TypeDecl {
        number: 3,
        kind: TypeKind::Node,
        name: "task".to_owned(),
        fields: vec![FieldDecl {
            number: 1,
            name: "due".to_owned(),
            value: FieldType::Time,
            required: true,
        }],
        from: Vec::new(),
        to: Vec::new(),
    };
    assert!(
        admits(
            &decl,
            &[(1, FieldValue::Time("2026-12-15T08:00:00Z".to_owned()))]
        )
        .is_empty()
    );
    let mistyped = admits(&decl, &[(1, FieldValue::Time("tomorrow".to_owned()))]);
    assert_eq!(mistyped[0].code, engram_contract::ErrorCode::FieldType);
}
