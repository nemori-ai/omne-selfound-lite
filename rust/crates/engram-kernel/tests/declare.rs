//! Type declarations: every cell of the totalization table.
//!
//! Property guarded: a type is declared before it is used, and a declaration
//! that is not a relaxation is refused by name. The table has ten rows and
//! two columns, node types and edge types; each test below is one row, and
//! says in its name what the row is. Numbers are assigned by the kernel and
//! never reused; a declaration that brings nothing new changes nothing, the
//! schema version included.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_contract::ErrorCode;
use engram_kernel::{
    ActiveModel, AtomicOp, Attribution, Batch, Envelope, FieldType, Limits, Need, Schema, Step,
    Supplied, Target, TypeDecl, TypeKind, Verdict, Violation, start,
};
use serde_json::{Value, json};

fn model() -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item: 16,
        },
        policy: engram_kernel::policy::Policy::default(),
        covenant: engram_kernel::constraint::Covenant::default(),
    }
}

fn declaration(name: &str, payload: Value) -> Envelope {
    Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type {
            name: name.to_owned(),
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

fn node(name: &str, fields: Value) -> Envelope {
    let mut payload = json!({"form": "type", "kind": "node"});
    payload["fields"] = fields;
    declaration(name, payload)
}

fn edge(name: &str, fields: Value, from: &[&str], to: &[&str]) -> Envelope {
    let mut payload = json!({"form": "type", "kind": "edge", "from": from, "to": to});
    payload["fields"] = fields;
    declaration(name, payload)
}

/// Judge a batch against a schema; the host answers the one need there is.
fn judge(schema: &Schema, envelopes: Vec<Envelope>) -> Verdict {
    let mut session = start(&model(), &Batch { envelopes });
    let mut step = session.step(Supplied::Missing);
    loop {
        match step {
            Step::Need(needs) => {
                assert_eq!(needs.len(), 1, "one need at a time");
                assert!(
                    matches!(&needs[0], Need::Schema { domain } if domain == "default"),
                    "a declaration needs the schema and nothing else: {needs:?}"
                );
                step = session.step(Supplied::Schema(schema.clone()));
            }
            Step::Done(verdict) => return verdict,
        }
    }
}

/// The schema after an accepted batch, and the types it declared or found.
fn accepted(schema: &Schema, envelopes: Vec<Envelope>) -> (Schema, Vec<(TypeDecl, u64)>) {
    match judge(schema, envelopes) {
        Verdict::Accept {
            effects, declared, ..
        } => {
            let mut next = schema.clone();
            for effect in effects {
                let AtomicOp::PutType {
                    decl,
                    schema_version,
                    next_type,
                    next_field,
                } = effect
                else {
                    panic!("a declaration leaves only type effects");
                };
                next.types.retain(|known| known.name != decl.name);
                next.types.push(decl);
                next.version = schema_version;
                next.next_type = next_type;
                next.next_field = next_field;
            }
            let standing = declared
                .into_iter()
                .map(|standing| (standing.decl, standing.schema_version))
                .collect();
            (next, standing)
        }
        Verdict::Reject { violations } => panic!("expected accept, got {violations:?}"),
    }
}

fn refused(schema: &Schema, envelope: Envelope) -> Violation {
    match judge(schema, vec![envelope]) {
        Verdict::Reject { mut violations } => {
            assert_eq!(
                violations.len(),
                1,
                "a declaration reports at most one violation"
            );
            violations.remove(0)
        }
        Verdict::Accept { .. } => panic!("expected a refusal"),
    }
}

/// A schema with `person` (display required, nick optional), `component`
/// and the edge `owns` from person to component.
fn seeded() -> Schema {
    let (schema, _) = accepted(
        &Schema::empty(),
        vec![
            node(
                "person",
                json!([
                    {"name": "display", "value": "text", "required": true},
                    {"name": "nick", "value": "text"}
                ]),
            ),
            node("component", json!([])),
            edge(
                "owns",
                json!([{"name": "since", "value": "time", "required": true}]),
                &["person"],
                &["component"],
            ),
        ],
    );
    schema
}

fn known<'a>(schema: &'a Schema, name: &str) -> &'a TypeDecl {
    schema.types.iter().find(|decl| decl.name == name).unwrap()
}

#[test]
fn row_1_a_built_in_name_cannot_be_declared() {
    for name in ["text", "media"] {
        for envelope in [
            node(name, json!([])),
            edge(name, json!([]), &["text"], &["text"]),
        ] {
            let violation = refused(&seeded(), envelope);
            assert_eq!(violation.code, ErrorCode::TypeConflict, "{name}");
            assert!(
                violation.message.contains("built-in"),
                "{}",
                violation.message
            );
        }
    }
}

#[test]
fn row_2_a_field_value_type_outside_the_five_is_an_invalid_request() {
    let violation = refused(
        &Schema::empty(),
        node("person", json!([{"name": "photo", "value": "blob"}])),
    );
    assert_eq!(violation.code, ErrorCode::InvalidRequest);
    for value in ["text", "integer", "number", "boolean", "time"] {
        let (schema, _) = accepted(
            &Schema::empty(),
            vec![node("thing", json!([{"name": "f", "value": value}]))],
        );
        assert_eq!(known(&schema, "thing").fields.len(), 1, "{value}");
    }
}

#[test]
fn row_3_a_new_node_type_takes_the_next_numbers_and_one_schema_version() {
    let (schema, declared) = accepted(
        &Schema::empty(),
        vec![node(
            "person",
            json!([
                {"name": "display", "value": "text", "required": true},
                {"name": "age", "value": "integer"}
            ]),
        )],
    );
    let person = known(&schema, "person");
    assert_eq!((person.kind, person.number), (TypeKind::Node, 3));
    assert_eq!(
        person
            .fields
            .iter()
            .map(|field| (
                field.name.as_str(),
                field.number,
                field.value,
                field.required
            ))
            .collect::<Vec<_>>(),
        [
            ("display", 1, FieldType::Text, true),
            ("age", 2, FieldType::Integer, false)
        ]
    );
    assert_eq!(
        (schema.version, schema.next_type, schema.next_field),
        (1, 4, 3)
    );
    assert_eq!(declared, [(person.clone(), 1)]);

    // The next type does not reuse a number, of a type or of a field.
    let (schema, _) = accepted(
        &schema,
        vec![node("team", json!([{"name": "display", "value": "text"}]))],
    );
    let team = known(&schema, "team");
    assert_eq!((team.number, team.fields[0].number), (4, 3));
    assert_eq!(
        (schema.version, schema.next_type, schema.next_field),
        (2, 5, 4)
    );
}

#[test]
fn row_3_a_new_edge_type_needs_both_ends_and_declared_node_types_at_them() {
    let schema = seeded();
    let owns = known(&schema, "owns");
    assert_eq!(owns.kind, TypeKind::Edge);
    assert_eq!(
        (owns.from.clone(), owns.to.clone()),
        (
            vec![known(&schema, "person").number],
            vec![known(&schema, "component").number]
        )
    );

    for payload in [
        json!({"form": "type", "kind": "edge", "fields": []}),
        json!({"form": "type", "kind": "edge", "fields": [], "from": ["person"]}),
        json!({"form": "type", "kind": "edge", "fields": [], "from": [], "to": ["person"]}),
    ] {
        let violation = refused(&schema, declaration("cites", payload));
        assert_eq!(violation.code, ErrorCode::InvalidRequest);
        assert!(violation.message.contains("end"), "{}", violation.message);
    }

    // An end may be a built-in type; an undeclared one, or an edge type, may not.
    let (with_text, _) = accepted(
        &schema,
        vec![edge("cites", json!([]), &["person"], &["text", "media"])],
    );
    assert_eq!(known(&with_text, "cites").to, [1, 2]);
    for missing in ["team", "owns"] {
        let violation = refused(&schema, edge("cites", json!([]), &["person"], &[missing]));
        assert_eq!(violation.code, ErrorCode::TypeNotFound, "{missing}");
        let declared = &violation
            .details
            .iter()
            .find(|(key, _)| key == "declared")
            .unwrap()
            .1;
        assert_eq!(declared, "component, media, person, text");
    }
}

#[test]
fn row_3_a_node_type_has_no_ends() {
    let ends: [(&[&str], &[&str]); 3] = [
        (&["person"], &["person"]),
        (&["person"], &[]),
        (&[], &["person"]),
    ];
    for (from, to) in ends {
        let violation = refused(
            &seeded(),
            declaration(
                "team",
                json!({"form": "type", "kind": "node", "fields": [], "from": from, "to": to}),
            ),
        );
        assert_eq!(violation.code, ErrorCode::InvalidRequest, "{from:?} {to:?}");
    }
}

#[test]
fn row_4_a_name_held_by_the_other_kind_is_a_conflict() {
    let schema = seeded();
    let as_edge = refused(&schema, edge("person", json!([]), &["person"], &["person"]));
    assert_eq!(as_edge.code, ErrorCode::TypeConflict);
    let as_node = refused(&schema, node("owns", json!([])));
    assert_eq!(as_node.code, ErrorCode::TypeConflict);
}

#[test]
fn row_5_a_new_required_field_or_an_optional_one_made_required_is_not_relaxing() {
    let schema = seeded();
    for (envelope, field) in [
        (
            node(
                "person",
                json!([{"name": "email", "value": "text", "required": true}]),
            ),
            "email",
        ),
        (
            node(
                "person",
                json!([{"name": "nick", "value": "text", "required": true}]),
            ),
            "nick",
        ),
        (
            edge(
                "owns",
                json!([{"name": "share", "value": "number", "required": true}]),
                &[],
                &[],
            ),
            "share",
        ),
    ] {
        let violation = refused(&schema, envelope);
        assert_eq!(violation.code, ErrorCode::EvolutionNotRelaxing, "{field}");
        assert!(violation.message.contains(field), "{}", violation.message);
    }
}

#[test]
fn row_6_an_existing_field_with_another_value_type_is_not_relaxing() {
    let schema = seeded();
    let violation = refused(
        &schema,
        node("person", json!([{"name": "nick", "value": "integer"}])),
    );
    assert_eq!(violation.code, ErrorCode::EvolutionNotRelaxing);
    assert!(violation.message.contains("nick"), "{}", violation.message);

    // Row 5 is reported before row 6 when a declaration breaks both.
    let both = refused(
        &schema,
        node(
            "person",
            json!([
                {"name": "nick", "value": "integer"},
                {"name": "email", "value": "text", "required": true}
            ]),
        ),
    );
    assert!(both.message.contains("email"), "{}", both.message);
}

#[test]
fn row_7_a_further_end_type_must_be_declared() {
    let schema = seeded();
    let violation = refused(&schema, edge("owns", json!([]), &[], &["team"]));
    assert_eq!(violation.code, ErrorCode::TypeNotFound);
}

#[test]
fn row_8_a_declaration_that_brings_nothing_new_changes_nothing() {
    let schema = seeded();
    for envelope in [
        node("person", json!([])),
        node("person", json!([{"name": "nick", "value": "text"}])),
        node(
            "person",
            json!([{"name": "display", "value": "text", "required": true}]),
        ),
        edge("owns", json!([]), &["person"], &["component"]),
        edge("owns", json!([]), &[], &[]),
    ] {
        let name = match &envelope.target {
            Target::Type { name } => name.clone(),
            other => unreachable!("these are declarations: {other:?}"),
        };
        match judge(&schema, vec![envelope]) {
            Verdict::Accept {
                effects, declared, ..
            } => {
                assert!(effects.is_empty(), "{name}: nothing is written");
                assert_eq!(declared.len(), 1);
                assert_eq!(declared[0].schema_version, schema.version);
                assert_eq!(&declared[0].decl, known(&schema, &name));
            }
            Verdict::Reject { violations } => panic!("{name}: {violations:?}"),
        }
    }
}

#[test]
fn row_9_an_optional_field_or_a_required_one_made_optional_is_a_new_schema_version() {
    let schema = seeded();
    let (grown, _) = accepted(
        &schema,
        vec![node("person", json!([{"name": "email", "value": "text"}]))],
    );
    let person = known(&grown, "person");
    assert_eq!(
        person
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["display", "nick", "email"],
        "fields the declaration did not mention stay as they were"
    );
    assert_eq!(person.number, known(&schema, "person").number);
    assert_eq!(person.fields[2].number, schema.next_field);
    assert_eq!(grown.version, schema.version + 1);

    let (relaxed, _) = accepted(
        &schema,
        vec![node(
            "person",
            json!([{"name": "display", "value": "text"}]),
        )],
    );
    let display = &known(&relaxed, "person").fields[0];
    assert_eq!(
        (display.name.as_str(), display.required, display.number),
        ("display", false, 1)
    );
    assert_eq!(relaxed.version, schema.version + 1);
    assert_eq!(relaxed.next_field, schema.next_field, "no number was spent");

    // Two fields added at once take the next two numbers, in the order given.
    let (two, _) = accepted(
        &schema,
        vec![node(
            "person",
            json!([{"name": "email", "value": "text"}, {"name": "phone", "value": "text"}]),
        )],
    );
    let added: Vec<(&str, u64)> = known(&two, "person").fields[2..]
        .iter()
        .map(|field| (field.name.as_str(), field.number))
        .collect();
    assert_eq!(
        added,
        [
            ("email", schema.next_field),
            ("phone", schema.next_field + 1)
        ]
    );
    assert_eq!(two.next_field, schema.next_field + 2);
}

#[test]
fn row_10_a_further_end_type_of_an_edge_is_a_new_schema_version() {
    let schema = seeded();
    let (wider, _) = accepted(&schema, vec![edge("owns", json!([]), &[], &["text"])]);
    let owns = known(&wider, "owns");
    assert_eq!(owns.to, [known(&schema, "component").number, 1]);
    assert_eq!(owns.from, known(&schema, "owns").from);
    assert_eq!(wider.version, schema.version + 1);
}

/// A later declaration of a batch sees an earlier one, and a refused one
/// takes the whole batch with it.
#[test]
fn a_batch_of_declarations_is_judged_in_order_and_lands_together_or_not_at_all() {
    let (schema, declared) = accepted(
        &Schema::empty(),
        vec![
            node("person", json!([])),
            edge("knows", json!([]), &["person"], &["person"]),
        ],
    );
    assert_eq!(schema.version, 2);
    assert_eq!(
        declared
            .iter()
            .map(|(_, version)| *version)
            .collect::<Vec<_>>(),
        [1, 2]
    );

    match judge(
        &Schema::empty(),
        vec![
            node("person", json!([])),
            edge("knows", json!([]), &["person"], &["team"]),
        ],
    ) {
        Verdict::Reject { violations } => {
            assert_eq!(violations.len(), 1);
            assert_eq!(violations[0].code, ErrorCode::TypeNotFound);
        }
        Verdict::Accept { .. } => panic!("the second declaration names a type that is not there"),
    }
}

#[test]
fn a_declaration_with_a_field_named_twice_or_too_many_fields_is_an_invalid_request() {
    let twice = refused(
        &Schema::empty(),
        node(
            "person",
            json!([{"name": "a", "value": "text"}, {"name": "a", "value": "text"}]),
        ),
    );
    assert_eq!(twice.code, ErrorCode::InvalidRequest);

    let many: Vec<Value> = (0..65)
        .map(|index| json!({"name": format!("f{index}"), "value": "text"}))
        .collect();
    let too_many = refused(&Schema::empty(), node("person", Value::Array(many.clone())));
    assert_eq!(too_many.code, ErrorCode::InvalidRequest);
    let (schema, _) = accepted(
        &Schema::empty(),
        vec![node("person", Value::Array(many[..64].to_vec()))],
    );
    assert_eq!(known(&schema, "person").fields.len(), 64);

    // The bound is on the type, not on one declaration.
    let over = refused(
        &schema,
        node("person", json!([{"name": "one-more", "value": "text"}])),
    );
    assert_eq!(over.code, ErrorCode::InvalidRequest);
    // A type of 63 fields takes one more.
    let (almost, _) = accepted(
        &Schema::empty(),
        vec![node("person", Value::Array(many[..63].to_vec()))],
    );
    let (full, _) = accepted(
        &almost,
        vec![node("person", json!([{"name": "last", "value": "text"}]))],
    );
    assert_eq!(known(&full, "person").fields.len(), 64);
}

/// Relaxation keeps what was valid valid: after any accepted declaration,
/// every field that was there is still there under its number, with its
/// value type, and no field became required.
#[test]
fn an_accepted_declaration_never_narrows_a_type() {
    let mut schema = seeded();
    let attempts = [
        node("person", json!([{"name": "email", "value": "text"}])),
        node("person", json!([{"name": "display", "value": "text"}])),
        node("person", json!([{"name": "nick", "value": "integer"}])),
        node(
            "person",
            json!([{"name": "age", "value": "integer", "required": true}]),
        ),
        edge(
            "owns",
            json!([{"name": "since", "value": "time"}]),
            &["component"],
            &["text"],
        ),
        edge(
            "owns",
            json!([{"name": "since", "value": "text"}]),
            &[],
            &[],
        ),
        node(
            "team",
            json!([{"name": "display", "value": "text", "required": true}]),
        ),
    ];
    for envelope in attempts {
        let before = schema.clone();
        if let Verdict::Accept { .. } = judge(&schema, vec![envelope.clone()]) {
            schema = accepted(&schema, vec![envelope]).0;
        }
        for old in &before.types {
            let new = known(&schema, &old.name);
            assert_eq!((new.number, new.kind), (old.number, old.kind));
            for field in &old.fields {
                let kept = new
                    .fields
                    .iter()
                    .find(|kept| kept.number == field.number)
                    .unwrap();
                assert_eq!(
                    (kept.name.as_str(), kept.value),
                    (field.name.as_str(), field.value)
                );
                assert!(
                    field.required || !kept.required,
                    "{} became required",
                    field.name
                );
            }
            assert!(old.from.iter().all(|end| new.from.contains(end)));
            assert!(old.to.iter().all(|end| new.to.contains(end)));
        }
        assert!(schema.version >= before.version);
    }
    assert_eq!(
        schema.version,
        seeded().version + 4,
        "four of the seven were relaxations"
    );
}

// --- an activation's declarations ---------------------------------------------------

/// What an activation's declarations leave the schema at: each counted
/// once, a type declared again in place of its old declaration, the others
/// kept. A field may become required or start required; one declared
/// optional stays optional. Declared on its own, the same is refused.
#[test]
fn an_activation_s_declarations_may_tighten_and_leave_the_other_types_as_they_were() {
    let (standing, _) = accepted(
        &Schema::empty(),
        vec![
            node(
                "task",
                json!([
                    {"name": "owner", "value": "text"},
                    {"name": "title", "value": "text", "required": true}
                ]),
            ),
            node("team", json!([])),
        ],
    );
    let tightened = node(
        "task",
        json!([
            {"name": "owner", "value": "text", "required": true},
            {"name": "title", "value": "text"},
            {"name": "due", "value": "time", "required": true},
            {"name": "note", "value": "text"}
        ]),
    );
    let after = engram_kernel::evolution::declared(
        &standing,
        std::slice::from_ref(&tightened),
        engram_kernel::Evolving::MayTighten,
    )
    .unwrap();
    assert_eq!(after.version, standing.version + 1);
    let task = after.find("task").unwrap();
    let fields: Vec<(&str, bool)> = task
        .fields
        .iter()
        .map(|field| (field.name.as_str(), field.required))
        .collect();
    assert_eq!(
        fields,
        [
            ("owner", true),
            ("title", false),
            ("due", true),
            ("note", false)
        ]
    );
    assert!(after.find("team").is_some(), "the other types stay");
    assert_eq!(after.types.len(), standing.types.len());
    let refused = engram_kernel::evolution::declared(
        &standing,
        &[tightened],
        engram_kernel::Evolving::RelaxOnly,
    )
    .unwrap_err();
    assert_eq!(refused[0].code, ErrorCode::EvolutionNotRelaxing);
}
