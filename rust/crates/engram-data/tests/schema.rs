//! Declared types in the data plane: committed like any write, folded into
//! current state, and read back as the schema the kernel judges against.
//!
//! Property guarded: a type is data in the log. The schema a restarted
//! process folds from the log is the one the running process holds; a
//! record names the schema version its batch was judged against; and a
//! declaration that brings nothing new appends nothing.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::everything;

use common::mem::{Rig, attribution, wait};
use engram_data::record::{RecordedEffect, RecordedSettled};
use engram_data::{Answer, state};
use engram_kernel::{Batch, Envelope, FieldType, Target, TypeKind};
use serde_json::{Value, json};

fn declaration(name: &str, payload: Value) -> Envelope {
    Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type {
            name: name.to_owned(),
        },
        payload,
        based_on: None,
        attribution: attribution("agent-a", "tool:type_define"),
    }
}

fn declare(rig: &Rig, name: &str, payload: Value) -> Answer {
    wait(rig.writer.settle(
        None,
        &Batch {
            envelopes: vec![declaration(name, payload)],
        },
        &owner(),
    ))
}

fn person() -> Value {
    json!({"form": "type", "kind": "node", "fields": [
        {"name": "display", "value": "text", "required": true},
        {"name": "age", "value": "integer"}
    ]})
}

fn seeded() -> Rig {
    let rig = Rig::new();
    for (name, payload) in [
        ("person", person()),
        ("component", json!({"form": "type", "kind": "node"})),
        (
            "owns",
            json!({"form": "type", "kind": "edge", "from": ["person"], "to": ["component", "text"]}),
        ),
    ] {
        match declare(&rig, name, payload) {
            Answer::Applied { .. } => {}
            other => panic!("{name}: {other:?}"),
        }
    }
    rig
}

#[test]
fn declared_types_are_read_back_as_the_schema_they_left() {
    let rig = seeded();
    let schema = wait(state::schema(rig.view().as_ref(), "default")).unwrap();
    assert_eq!(
        (schema.version, schema.next_type, schema.next_field),
        (3, 6, 3)
    );
    // Every domain's covenant and changeset types come first; they are not
    // declared and take no number from the counter.
    let (fixed, declared) = schema.types.split_at(2);
    assert_eq!(fixed, engram_kernel::Schema::domain_types().as_slice());
    assert_eq!(
        declared
            .iter()
            .map(|decl| (decl.name.as_str(), decl.number, decl.kind))
            .collect::<Vec<_>>(),
        [
            ("component", 4, TypeKind::Node),
            ("owns", 5, TypeKind::Edge),
            ("person", 3, TypeKind::Node)
        ],
        "types read back in name order, under the numbers they were given"
    );
    let person = schema.find("person").unwrap();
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
    let owns = schema.find("owns").unwrap();
    assert_eq!((owns.from.clone(), owns.to.clone()), (vec![3], vec![4, 1]));
    assert_eq!(
        wait(state::schema_version(rig.view().as_ref(), "default")).unwrap(),
        3
    );
}

/// The fold of a declaration takes nothing from outside its record: a
/// restarted process holds the same types, key for key.
#[test]
fn refolding_the_log_reproduces_the_declared_types() {
    let rig = seeded();
    let running = rig.snapshot().raw;
    assert_eq!(rig.refold().raw, running, "the refolded state differs");
    let of_family = |family: u8| {
        running
            .iter()
            .filter(|(key, _)| key.first() == Some(&family))
            .count()
    };
    assert_eq!((of_family(b't'), of_family(b's')), (3, 1));
}

#[test]
fn a_record_names_the_schema_version_its_batch_was_judged_against() {
    let rig = seeded();
    match rig.write("notes/a.md", "body", None) {
        engram_contract::SubmitResult::Applied { .. } => {}
        other => panic!("{other:?}"),
    }
    let records = rig.log.records();
    assert_eq!(
        records
            .iter()
            .map(|record| record.schema_version)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3],
        "each record is judged against the schema the ones before it left"
    );
    match &records[0].effects[..] {
        [
            RecordedEffect::PutType {
                type_,
                schema_version,
                next_type,
                next_field,
            },
        ] => {
            assert_eq!(type_.name, "person");
            assert_eq!((*schema_version, *next_type, *next_field), (1, 4, 3));
        }
        other => panic!("a declaration leaves one type effect, got {other:?}"),
    }
    match &records[0].receipt.settled[..] {
        [
            RecordedSettled::Type {
                name,
                schema_version,
                type_,
            },
        ] => {
            assert_eq!((name.as_str(), *schema_version), ("person", 1));
            assert_eq!(type_.fields.len(), 2);
        }
        other => panic!("a declaration settles on its type, got {other:?}"),
    }
}

#[test]
fn a_declaration_that_brings_nothing_new_appends_nothing() {
    let rig = seeded();
    let before = rig.log.len();
    match declare(&rig, "person", person()) {
        Answer::Unchanged { settled, position } => {
            assert_eq!(position.0, 3);
            assert!(matches!(
                &settled[..],
                [RecordedSettled::Type { name, schema_version: 3, .. }] if name == "person"
            ));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.log.len(), before);

    // A refused one appends nothing either, and says why.
    let refused = declare(
        &rig,
        "person",
        json!({"form": "type", "kind": "node", "fields": [{"name": "age", "value": "text"}]}),
    );
    match refused {
        Answer::Rejected { violations } => {
            assert_eq!(violations.len(), 1);
            assert_eq!(
                violations[0].code,
                engram_contract::ErrorCode::EvolutionNotRelaxing
            );
            assert!(violations[0].path.is_none(), "a declaration has no path");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.log.len(), before);
}

/// Two declarations in one group: the second is judged against the schema
/// the first leaves, before either has reached the log.
#[test]
fn a_later_declaration_of_a_batch_sees_an_earlier_one() {
    let rig = Rig::new();
    let answer = wait(rig.writer.settle(
        None,
        &Batch {
            envelopes: vec![
                declaration("person", person()),
                declaration(
                    "knows",
                    json!({"form": "type", "kind": "edge", "from": ["person"], "to": ["person"]}),
                ),
            ],
        },
        &owner(),
    ));
    match answer {
        Answer::Applied { receipt, .. } => {
            let versions: Vec<u64> = receipt
                .settled
                .iter()
                .map(|settled| match settled {
                    RecordedSettled::Type { schema_version, .. } => *schema_version,
                    RecordedSettled::Item { .. } => panic!("a declaration settles on a type"),
                })
                .collect();
            assert_eq!(versions, [1, 2]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.log.len(), 1, "one batch, one record");
    assert_eq!(
        wait(state::schema_version(rig.view().as_ref(), "default")).unwrap(),
        2
    );
}

/// The listing a caller reads: the two built-in types with the count of
/// current items, then the declared ones in name order, ends by name.
#[test]
fn the_listing_names_types_fields_and_ends_and_counts_current_items() {
    use engram_contract::{Position, TypeListResult};
    use engram_data::graph::{list_types, type_as_it_stands};

    let rig = seeded();
    for (path, body) in [("a.md", "one"), ("b.md", "two"), ("c.md", "three")] {
        assert!(matches!(
            rig.write(path, body, None),
            engram_contract::SubmitResult::Applied { .. }
        ));
    }
    assert!(matches!(
        rig.delete("c.md", None),
        engram_contract::SubmitResult::Applied { .. }
    ));
    assert!(matches!(
        rig.media_write("m.bin", 0, None),
        engram_contract::SubmitResult::Applied { .. }
    ));

    let view = rig.view();
    let listed = wait(list_types(view.as_ref(), everything(), None)).unwrap();
    let TypeListResult::Served {
        types,
        schema_version,
        position,
    } = listed
    else {
        panic!("the listing is served");
    };
    assert_eq!((schema_version, position.0), (3, 8));
    let seen = serde_json::to_value(&types).unwrap();
    assert_eq!(
        seen,
        json!([
            {"kind": "node", "name": "text", "fields": [], "count": 2, "builtin": true},
            {"kind": "node", "name": "media", "fields": [], "count": 1, "builtin": true},
            {"kind": "node", "name": "component", "fields": [], "count": 0, "builtin": false},
            {
                "kind": "edge",
                "name": "owns",
                "fields": [],
                "from": ["person"],
                "to": ["component", "text"],
                "count": 0,
                "builtin": false
            },
            {
                "kind": "node",
                "name": "person",
                "fields": [
                    {"name": "display", "value": "text", "required": true},
                    {"name": "age", "value": "integer", "required": false}
                ],
                "count": 0,
                "builtin": false
            }
        ])
    );

    // A type a record kept reads the same way through its number.
    let kept = match &rig.log.records()[2].receipt.settled[..] {
        [RecordedSettled::Type { type_, .. }] => type_.clone(),
        other => panic!("{other:?}"),
    };
    let owns = wait(type_as_it_stands(view.as_ref(), "default", &kept)).unwrap();
    assert_eq!(serde_json::to_value(&owns).unwrap(), seen[3]);

    match wait(list_types(
        view.as_ref(),
        everything(),
        Some(&Position::from(9)),
    ))
    .unwrap()
    {
        TypeListResult::NotCaughtUp {
            requested,
            watermark,
        } => assert_eq!((requested.0, watermark.0), (9, 8)),
        TypeListResult::Served { .. } => panic!("the view is behind what was asked"),
    }
}

/// The count of a built-in type looks at every path, however many pages of
/// keys that is: one more path than a page holds is still counted.
#[test]
fn the_built_in_counts_cover_more_paths_than_one_page_of_keys() {
    use engram_contract::TypeListResult;
    use engram_data::graph::list_types;

    let rig = Rig::new();
    let texts = 513;
    for index in 0..texts {
        assert!(matches!(
            rig.write(&format!("n/{index:04}.md"), "x", None),
            engram_contract::SubmitResult::Applied { .. }
        ));
    }
    let view = rig.view();
    let TypeListResult::Served { types, .. } =
        wait(list_types(view.as_ref(), everything(), None)).unwrap()
    else {
        panic!("the listing is served");
    };
    assert_eq!(types[0].count, texts);
    assert_eq!(types[1].count, 0);
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}
