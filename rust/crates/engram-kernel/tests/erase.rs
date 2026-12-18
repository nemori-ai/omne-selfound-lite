//! Erasing an item: the kernel's part of the erase decision table.
//!
//! Properties guarded: the rows of the erase table answer in order -- an
//! item already erased is answered again without an effect; a legal hold
//! still in force refuses with its basis and its end; an effective
//! retention other than erasure on request refuses naming the value and
//! where it comes from; what a delete refuses for edges or a shape's center
//! an erase refuses too; and the rest is erased, whatever its history.
//! Swapping two rows or letting a hold through turns these red. The grant
//! row is judged before the writer by the access boundary, not here.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Path, Version};
use engram_kernel::constraint::{self, Covenant};
use engram_kernel::policy::Policy;
use engram_kernel::{
    ActiveModel, AtomicOp, Attribution, Batch, Envelope, EraseKind, EraseView, ErasedAt, FieldDecl,
    FieldType, ItemValue, ItemView, Limits, Need, SYSTEM_DOMAIN, Schema, Settled, Step, Supplied,
    Target, TypeDecl, TypeKind, Verdict, Violation, start,
};
use serde_json::{Value, json};

fn version(value: u64) -> Version {
    Version::from(NonZeroU64::new(value).unwrap())
}

fn path(value: &str) -> Path {
    Path::try_from(value).unwrap()
}

fn id(value: &str) -> ItemId {
    ItemId::try_from(value).unwrap()
}

fn policy(rules: &Value) -> Policy {
    serde_json::from_value(json!({ "rules": rules })).unwrap()
}

fn model(rules: &Value) -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item: 1024,
        },
        policy: policy(rules),
        covenant: Covenant::default(),
    }
}

fn model_with(rules: &Value, covenant: Covenant) -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item: 1024,
        },
        policy: policy(rules),
        covenant,
    }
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

fn erase_path(at: &str) -> Envelope {
    envelope(
        "item_erase",
        Target::Path {
            path: path(at),
            item_id: id("minted-at-path"),
        },
        json!({"form": "erase"}),
    )
}

fn erase_id(item: &str) -> Envelope {
    envelope(
        "item_erase",
        Target::Item { item_id: id(item) },
        json!({"form": "erase"}),
    )
}

fn erase_type(name: &str) -> Envelope {
    envelope(
        "item_erase",
        Target::Type {
            name: name.to_owned(),
        },
        json!({"form": "erase"}),
    )
}

fn text(id_value: &str, at: &str, at_version: u64) -> ItemView {
    ItemView {
        item_id: id(id_value),
        path: Some(path(at)),
        version: version(at_version),
        value: ItemValue::Text {
            body: "words".to_owned(),
            derivations: Vec::new(),
        },
    }
}

/// What the host answers for one erase batch.
struct World {
    schema: Schema,
    paths: BTreeMap<String, ItemView>,
    targets: BTreeMap<String, EraseView>,
    erased: BTreeMap<String, ErasedAt>,
    edges: u64,
    now: u64,
}

impl Default for World {
    fn default() -> Self {
        Self {
            schema: Schema::empty(),
            paths: BTreeMap::new(),
            targets: BTreeMap::new(),
            erased: BTreeMap::new(),
            edges: 0,
            now: 0,
        }
    }
}

impl World {
    fn with_schema(mut self, schema: Schema) -> Self {
        self.schema = schema;
        self
    }

    fn with_target(mut self, view: EraseView) -> Self {
        self.targets.insert(view.item_id.as_str().to_owned(), view);
        self
    }

    fn with_erased(mut self, item: &str, at: u64, ended: u64) -> Self {
        self.erased.insert(
            item.to_owned(),
            ErasedAt {
                at,
                version: version(ended),
            },
        );
        self
    }

    fn with_edges(mut self, edges: u64) -> Self {
        self.edges = edges;
        self
    }
}

fn run(model: &ActiveModel, envelopes: Vec<Envelope>, world: &World) -> Verdict {
    let mut session = start(model, &Batch { envelopes });
    let mut step = session.step(Supplied::Missing);
    loop {
        match step {
            Step::Need(needs) => {
                assert_eq!(needs.len(), 1, "one need at a time");
                let supplied = match &needs[0] {
                    Need::Schema { .. } => Supplied::Schema(world.schema.clone()),
                    Need::ItemByPath { path, .. } => {
                        Supplied::Item(world.paths.get(path.as_str()).cloned())
                    }
                    Need::EdgeCount { .. } => Supplied::Count(world.edges),
                    Need::EraseTarget { item_id } => {
                        Supplied::EraseTarget(world.targets.get(item_id.as_str()).cloned())
                    }
                    Need::Erased { item_id } => {
                        Supplied::Erased(world.erased.get(item_id.as_str()).cloned())
                    }
                    Need::Now => Supplied::Now(world.now),
                    // A shape's degree reads the edges one way; this world
                    // holds none.
                    Need::Adjacent { .. } => Supplied::Adjacent(Vec::new()),
                    other => panic!("an erase asks nothing else, got {other:?}"),
                };
                step = session.step(supplied);
            }
            Step::Done(verdict) => return verdict,
        }
    }
}

fn refused(verdict: Verdict) -> Violation {
    match verdict {
        Verdict::Reject { mut violations } => {
            assert_eq!(violations.len(), 1, "{violations:?}");
            violations.remove(0)
        }
        Verdict::Accept { .. } => panic!("expected a refusal"),
    }
}

fn accepted(verdict: Verdict) -> (Vec<AtomicOp>, Vec<Settled>) {
    match verdict {
        Verdict::Accept {
            effects, settled, ..
        } => (effects, settled),
        Verdict::Reject { violations } => panic!("expected accept, got {violations:?}"),
    }
}

fn detail<'a>(violation: &'a Violation, key: &str) -> &'a str {
    &violation
        .details
        .iter()
        .find(|(name, _)| name == key)
        .unwrap_or_else(|| panic!("no detail `{key}` in {violation:?}"))
        .1
}

fn on_request() -> Value {
    json!([
        {"layer": "domain", "retention": {"kind": "on_request"}},
        {"layer": "type", "target": "text", "retention": {"kind": "on_request"}},
        {"layer": "type", "target": "media", "retention": {"kind": "on_request"}},
        {"layer": "type", "target": "task", "retention": {"kind": "on_request"}}
    ])
}

// --- table row 2: not an item, or a system type or declaration -----------

#[test]
fn row_two_refuses_what_is_not_an_item_to_erase() {
    let model = model(&on_request());
    let world = World::default();
    for envelope in [
        erase_path("no/such.md"),
        erase_id("no-such-item"),
        erase_type("task"),
    ] {
        let violation = refused(run(&model, vec![envelope], &world));
        assert_eq!(violation.code, ErrorCode::NotFound, "{violation:?}");
    }
    let mut system = model;
    system.domain = SYSTEM_DOMAIN.to_owned();
    let world = World::default().with_schema(Schema {
        version: 0,
        next_type: 3,
        next_field: 1,
        types: Vec::new(),
    });
    let mut world = world;
    world
        .paths
        .insert("a.md".to_owned(), text("item-a", "a.md", 1));
    let violation = refused(run(&system, vec![erase_path("a.md")], &world));
    assert_eq!(violation.code, ErrorCode::NotFound);
}

// --- table row 3: already erased answers with where it was erased --------

#[test]
fn row_three_answers_an_already_erased_item_with_where_it_was_erased() {
    let model = model(&on_request());
    let world = World::default().with_erased("item-a", 42, 3);
    let (effects, settled) = accepted(run(&model, vec![erase_id("item-a")], &world));
    assert!(effects.is_empty(), "{effects:?}");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].item_id, id("item-a"));
    assert_eq!(settled[0].version, version(3));
}

// --- table row 4: legal hold still in force, and its end -----------------

#[test]
fn row_four_refuses_while_a_legal_hold_holds() {
    let held = json!([
        {"layer": "domain", "retention": {"kind": "legal_hold", "basis": "case 12"}}
    ]);
    let world = World {
        paths: BTreeMap::from([("a.md".to_owned(), text("item-a", "a.md", 1))]),
        now: 1_000,
        ..World::default()
    };
    let violation = refused(run(&model(&held), vec![erase_path("a.md")], &world));
    assert_eq!(violation.code, ErrorCode::UnderLegalHold);
    assert_eq!(detail(&violation, "basis"), "case 12");
    assert!(violation.details.iter().all(|(key, _)| key != "until"));
    assert!(
        violation.message.contains("case 12"),
        "{}",
        violation.message
    );

    let until = json!([{
        "layer": "domain",
        "retention": {"kind": "legal_hold", "basis": "case 12", "until": 2000}
    }]);
    let violation = refused(run(&model(&until), vec![erase_path("a.md")], &world));
    assert_eq!(violation.code, ErrorCode::UnderLegalHold);
    assert_eq!(detail(&violation, "until"), "2000");

    // Reaching its end, the hold no longer holds; the domain's declaration
    // answers for retention.
    let mixed = json!([
        {"layer": "domain", "retention": {"kind": "on_request"}},
        {"layer": "prefix", "target": "law/", "retention": {"kind": "legal_hold", "basis": "case 12", "until": 1000}}
    ]);
    let world = World {
        paths: BTreeMap::from([("law/a.md".to_owned(), text("item-a", "law/a.md", 1))]),
        now: 1000,
        ..World::default()
    };
    let (effects, _) = accepted(run(&model(&mixed), vec![erase_path("law/a.md")], &world));
    assert_eq!(
        effects,
        vec![AtomicOp::Erase {
            item_id: id("item-a")
        }]
    );

    // One second past the end the hold still has ended: an expired hold
    // does not hold again on the other side of its end.
    let world = World { now: 1001, ..world };
    let (effects, _) = accepted(run(&model(&mixed), vec![erase_path("law/a.md")], &world));
    assert_eq!(
        effects,
        vec![AtomicOp::Erase {
            item_id: id("item-a")
        }]
    );

    // A hold that has ended over a retention that is not erasure on
    // request falls to the row after it.
    let ended_only = json!([
        {"layer": "domain", "retention": {"kind": "legal_hold", "basis": "case 12", "until": 900}}
    ]);
    let violation = refused(run(
        &model(&ended_only),
        vec![erase_path("law/a.md")],
        &world,
    ));
    assert_eq!(violation.code, ErrorCode::ErasureNotDeclared);
}

// --- table row 5: retention is not erasure on request ---------------------

#[test]
fn row_five_refuses_naming_the_retention_and_where_it_comes_from() {
    let world = World {
        paths: BTreeMap::from([("a.md".to_owned(), text("item-a", "a.md", 1))]),
        ..World::default()
    };
    let violation = refused(run(&model(&json!([])), vec![erase_path("a.md")], &world));
    assert_eq!(violation.code, ErrorCode::ErasureNotDeclared);
    assert_eq!(detail(&violation, "retention"), r#"{"kind":"forever"}"#);
    assert_eq!(detail(&violation, "retention_from"), "the default");
    assert!(
        violation.message.contains("forever"),
        "{}",
        violation.message
    );

    let mixed = json!([
        {"layer": "domain", "retention": {"kind": "on_request"}},
        {"layer": "prefix", "target": "law/", "retention": {"kind": "forever"}}
    ]);
    let world = World {
        paths: BTreeMap::from([("law/a.md".to_owned(), text("item-a", "law/a.md", 1))]),
        ..World::default()
    };
    let violation = refused(run(&model(&mixed), vec![erase_path("law/a.md")], &world));
    assert_eq!(violation.code, ErrorCode::ErasureNotDeclared);
    assert_eq!(detail(&violation, "retention_from"), "prefix `law/`");
}

// --- table row 6: edges and a shape's center, as a delete ----------------

fn node_schema() -> Schema {
    let node = |number, name: &str| TypeDecl {
        number,
        kind: TypeKind::Node,
        name: name.to_owned(),
        fields: Vec::new(),
        from: Vec::new(),
        to: Vec::new(),
    };
    let links = TypeDecl {
        number: 4,
        kind: TypeKind::Edge,
        name: "links".to_owned(),
        fields: vec![FieldDecl {
            number: 1,
            name: "note".to_owned(),
            value: FieldType::Text,
            required: false,
        }],
        from: vec![3],
        to: vec![3],
    };
    Schema {
        version: 1,
        next_type: 5,
        next_field: 2,
        types: vec![node(3, "task"), links],
    }
}

#[test]
fn row_six_refuses_edges_and_a_shapes_center_as_a_delete_does() {
    let world = World {
        paths: BTreeMap::from([("a.md".to_owned(), text("item-a", "a.md", 1))]),
        ..World::default()
    };
    let violation = refused(run(
        &model(&on_request()),
        vec![erase_path("a.md")],
        &world.with_edges(2),
    ));
    assert_eq!(violation.code, ErrorCode::HasEdges);

    let schema = node_schema();
    let covenant = constraint::compile(
        &[json!({
            "kind": "shape",
            "name": "links_to_center",
            "edge_type": "links",
            "center": "hub"
        })],
        &schema.types,
    )
    .unwrap()
    .0;
    let task = EraseView {
        item_id: id("item-task"),
        kind: EraseKind::Node { type_number: 3 },
        path: None,
        version: version(1),
        deleted: false,
        key: Some("hub".to_owned()),
        from: None,
        to: None,
    };
    let world = World {
        schema,
        targets: BTreeMap::from([("item-task".to_owned(), task)]),
        ..World::default()
    };
    let violation = refused(run(
        &model_with(&on_request(), covenant),
        vec![erase_id("item-task")],
        &world,
    ));
    assert!(violation.message.contains("hub"), "{}", violation.message);
    assert!(violation.rule.is_some(), "{violation:?}");
}

// --- what an erase is judged under: the form, the type's name, findings ---

/// An erase envelope whose payload is another kind's form is refused as
/// misread rather than judged as a write.
#[test]
fn an_erase_that_names_another_form_is_refused() {
    let world = World {
        paths: BTreeMap::from([("a.md".to_owned(), text("item-a", "a.md", 1))]),
        ..World::default()
    };
    let wrong = envelope(
        "item_erase",
        Target::Path {
            path: path("a.md"),
            item_id: id("minted-at-path"),
        },
        json!({"form": "text", "body": "words"}),
    );
    // The boundary refuses it before the judgment: an `item_erase`
    // envelope carries the erase form and nothing else.
    let violation = refused(run(&model(&on_request()), vec![wrong], &world));
    assert_eq!(violation.code, ErrorCode::InvalidRequest);
}

/// The retention that governs a text is the type's own name, `text`: a rule
/// at that layer answers, not the domain's.
#[test]
fn a_rule_on_the_type_text_governs_erasing_a_text() {
    let rules = json!([{
        "layer": "type",
        "target": "text",
        "retention": {"kind": "forever"}
    }]);
    let world = World {
        paths: BTreeMap::from([("a.md".to_owned(), text("item-a", "a.md", 1))]),
        ..World::default()
    };
    let violation = refused(run(&model(&rules), vec![erase_path("a.md")], &world));
    assert_eq!(violation.code, ErrorCode::ErasureNotDeclared);
    assert!(
        detail(&violation, "retention").contains("forever"),
        "{}",
        detail(&violation, "retention")
    );
    assert_eq!(detail(&violation, "retention_from"), "type `text`");
}

/// A node's retention is judged under the name its type number declares,
/// found among the domain's types.
#[test]
fn a_rule_on_a_node_type_governs_erasing_its_nodes() {
    let rules = json!([{
        "layer": "type",
        "target": "task",
        "retention": {"kind": "legal_hold", "basis": "case 3"}
    }]);
    let task = EraseView {
        item_id: id("item-task"),
        kind: EraseKind::Node { type_number: 3 },
        path: None,
        version: version(1),
        deleted: false,
        key: Some("hub".to_owned()),
        from: None,
        to: None,
    };
    let world = World {
        schema: node_schema(),
        targets: BTreeMap::from([("item-task".to_owned(), task)]),
        ..World::default()
    };
    let violation = refused(run(&model(&rules), vec![erase_id("item-task")], &world));
    assert_eq!(violation.code, ErrorCode::UnderLegalHold);
    assert_eq!(detail(&violation, "basis"), "case 3");
}

/// An edge is erased when its type's shapes allow it, and the shapes found
/// are the ones of the edge's own type: one on the edge type refuses the
/// drop that would leave a node with none.
#[test]
fn the_shapes_of_the_edges_own_type_judge_erasing_it() {
    let edge = || EraseView {
        item_id: id("item-link"),
        kind: EraseKind::Edge { type_number: 4 },
        path: None,
        version: version(1),
        deleted: false,
        key: None,
        from: Some(id("item-a")),
        to: Some(id("item-b")),
    };
    let world = World {
        schema: node_schema(),
        targets: BTreeMap::from([("item-link".to_owned(), edge())]),
        ..World::default()
    };
    // No shape names the edge type: the drop is allowed.
    let (effects, _) = accepted(run(
        &model(&on_request()),
        vec![erase_id("item-link")],
        &world,
    ));
    assert_eq!(
        effects,
        vec![AtomicOp::Erase {
            item_id: id("item-link")
        }]
    );

    // A shape of the edge type forbids leaving a node with none.
    let schema = node_schema();
    let covenant = constraint::compile(
        &[json!({
            "kind": "shape",
            "name": "links_out",
            "edge_type": "links",
            "out": {"min": 1}
        })],
        &schema.types,
    )
    .unwrap()
    .0;
    let violation = refused(run(
        &model_with(&on_request(), covenant),
        vec![erase_id("item-link")],
        &world,
    ));
    assert!(violation.rule.is_some(), "{violation:?}");
    assert!(
        violation.message.contains("at least 1 `links`"),
        "{}",
        violation.message
    );
}

// --- table row 7: erase a current or deleted item, immutable or not -----

#[test]
fn row_seven_erases_a_current_or_deleted_item_even_when_immutable() {
    let immutable = json!([{
        "layer": "domain",
        "history": "immutable",
        "retention": {"kind": "on_request"}
    }]);
    let world = World {
        paths: BTreeMap::from([("a.md".to_owned(), text("item-a", "a.md", 2))]),
        ..World::default()
    };
    let (effects, settled) = accepted(run(&model(&immutable), vec![erase_path("a.md")], &world));
    assert_eq!(
        effects,
        vec![AtomicOp::Erase {
            item_id: id("item-a")
        }]
    );
    assert_eq!(settled[0].version, version(2));

    let tombstone = EraseView {
        item_id: id("item-deleted"),
        kind: EraseKind::Text,
        path: Some(path("gone.md")),
        version: version(4),
        deleted: true,
        key: None,
        from: None,
        to: None,
    };
    let world = World::default().with_target(tombstone);
    let (effects, settled) = accepted(run(
        &model(&on_request()),
        vec![erase_id("item-deleted")],
        &world,
    ));
    assert_eq!(
        effects,
        vec![AtomicOp::Erase {
            item_id: id("item-deleted")
        }]
    );
    assert_eq!(settled[0].version, version(4));

    let task = EraseView {
        item_id: id("item-task"),
        kind: EraseKind::Node { type_number: 3 },
        path: None,
        version: version(1),
        deleted: false,
        key: Some("plain".to_owned()),
        from: None,
        to: None,
    };
    let schema = node_schema();
    let world = World {
        schema,
        targets: BTreeMap::from([("item-task".to_owned(), task)]),
        ..World::default()
    };
    let (effects, _) = accepted(run(
        &model_with(&on_request(), Covenant::default()),
        vec![erase_id("item-task")],
        &world,
    ));
    assert_eq!(
        effects,
        vec![AtomicOp::Erase {
            item_id: id("item-task")
        }]
    );
}

// --- two rows at once: the earlier one answers ----------------------------

#[test]
fn two_rows_at_once_answer_the_earlier_one() {
    // Row 4 before row 5: a legal hold holds where erasure on request is
    // not declared.
    let held = json!([
        {"layer": "prefix", "target": "law/", "retention": {"kind": "legal_hold", "basis": "case 12"}}
    ]);
    let world = World {
        paths: BTreeMap::from([("law/a.md".to_owned(), text("item-a", "law/a.md", 1))]),
        ..World::default()
    };
    let violation = refused(run(&model(&held), vec![erase_path("law/a.md")], &world));
    assert_eq!(violation.code, ErrorCode::UnderLegalHold);

    // Row 3 before row 4: what was erased stays answered as erased.
    let mixed = json!([
        {"layer": "domain", "retention": {"kind": "legal_hold", "basis": "case 12"}}
    ]);
    let world = World {
        targets: BTreeMap::<String, EraseView>::new(),
        erased: BTreeMap::from([(
            "item-a".to_owned(),
            ErasedAt {
                at: 9,
                version: version(2),
            },
        )]),
        ..World::default()
    };
    let (effects, _) = accepted(run(&model(&mixed), vec![erase_id("item-a")], &world));
    assert_eq!(effects.len(), 0);
}
