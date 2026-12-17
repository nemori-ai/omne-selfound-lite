//! Nodes and edges: every cell of the totalization table for their writes,
//! and the one row deletion gains.
//!
//! Property guarded: structure is written only as its declared type admits,
//! an address names at most one current item, and no current edge hangs.
//! Each test is a row of the table and says so in its name. One element
//! reports at most one violation, in the order of the rows; a refused
//! element takes the whole batch with it.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::collections::BTreeMap;
use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Path, Version};
use engram_kernel::{
    ActiveModel, AtomicOp, Attribution, Batch, Envelope, FieldValue, ItemValue, ItemView, Limits,
    Need, Ref, Schema, Settled, Step, Supplied, Target, Verdict, Violation, start,
};
use serde_json::{Value, json};

fn model() -> ActiveModel {
    ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1024,
            media_bytes: 1024,
            sources_per_item: 2,
        },
        policy: engram_kernel::policy::Policy::default(),
        covenant: engram_kernel::constraint::Covenant::default(),
    }
}

fn id(value: &str) -> ItemId {
    ItemId::try_from(value).unwrap()
}

fn version(value: u64) -> Version {
    Version::from(NonZeroU64::new(value).unwrap())
}

fn attribution() -> Attribution {
    Attribution {
        initiated_by: "agent-a".to_owned(),
        intent: "test".to_owned(),
        occurred_at: "unix:1".to_owned(),
        parent_tx: None,
    }
}

fn envelope(kind: &str, target: Target, payload: Value) -> Envelope {
    Envelope {
        kind: kind.to_owned(),
        target,
        payload,
        based_on: None,
        attribution: attribution(),
    }
}

fn declaration(name: &str, payload: Value) -> Envelope {
    envelope(
        "type_declare",
        Target::Type {
            name: name.to_owned(),
        },
        payload,
    )
}

/// A node write; `minted` is the identifier it takes if it creates the node.
fn node(node_type: &str, key: &str, fields: Value, minted: &str) -> Envelope {
    let mut payload = json!({"form": "node"});
    payload["fields"] = fields;
    envelope(
        "node_put",
        Target::Key {
            node_type: node_type.to_owned(),
            key: key.to_owned(),
            item_id: id(minted),
        },
        payload,
    )
}

/// A node write worked out from a version the writer read.
fn node_based_on(node_type: &str, key: &str, fields: Value, minted: &str, base: u64) -> Envelope {
    let mut written = node(node_type, key, fields, minted);
    written.based_on = Some(version(base));
    written
}

fn keyed(node_type: &str, key: &str) -> Ref {
    Ref::Key {
        node_type: node_type.to_owned(),
        key: key.to_owned(),
    }
}

fn edge(edge_type: &str, from: Ref, to: Ref, fields: Value, minted: &str) -> Envelope {
    let mut payload = json!({"form": "edge"});
    payload["fields"] = fields;
    envelope(
        "edge_put",
        Target::Ends {
            edge_type: edge_type.to_owned(),
            from,
            to,
            item_id: id(minted),
        },
        payload,
    )
}

fn drop_item(item: &str) -> Envelope {
    envelope(
        "item_delete",
        Target::Item { item_id: id(item) },
        json!({"form": "delete"}),
    )
}

fn display(value: &str) -> Value {
    json!([{"name": "display", "type": "text", "value": value}])
}

/// What the host holds: the schema, every current item by identifier, and
/// how many current edges end at each.
#[derive(Clone, Default)]
struct World {
    schema: Option<Schema>,
    items: BTreeMap<String, ItemView>,
    paths: BTreeMap<String, String>,
}

impl World {
    fn schema(&self) -> Schema {
        self.schema.clone().unwrap_or_else(Schema::empty)
    }

    fn number(&self, name: &str) -> u64 {
        self.schema().find(name).unwrap().number
    }

    fn by_key(&self, type_number: u64, key: &str) -> Option<ItemView> {
        self.items
            .values()
            .find(|view| {
                matches!(&view.value, ItemValue::Node { type_number: held, key: at, .. }
                    if *held == type_number && at == key)
            })
            .cloned()
    }

    fn by_ends(&self, type_number: u64, from: &ItemId, to: &ItemId) -> Option<ItemView> {
        self.items
            .values()
            .find(|view| {
                matches!(&view.value, ItemValue::Edge { type_number: held, from: a, to: b, .. }
                    if *held == type_number && a == from && b == to)
            })
            .cloned()
    }

    fn edges_at(&self, item: &ItemId) -> u64 {
        self.items
            .values()
            .filter(|view| {
                matches!(&view.value, ItemValue::Edge { from, to, .. } if from == item || to == item)
            })
            .count()
            .try_into()
            .unwrap()
    }

    fn text(&mut self, item: &str, path: &str) {
        self.paths.insert(path.to_owned(), item.to_owned());
        self.items.insert(
            item.to_owned(),
            ItemView {
                item_id: id(item),
                path: Some(Path::try_from(path).unwrap()),
                version: version(1),
                value: ItemValue::Text {
                    body: "a text".to_owned(),
                    derivations: Vec::new(),
                },
            },
        );
    }

    /// Judge a batch, answering each need from what the world holds.
    fn judge(&self, envelopes: Vec<Envelope>) -> Verdict {
        let mut session = start(&model(), &Batch { envelopes });
        let mut step = session.step(Supplied::Missing);
        loop {
            match step {
                Step::Need(needs) => {
                    assert_eq!(needs.len(), 1, "one need at a time");
                    let supplied = match &needs[0] {
                        Need::Schema { .. } => Supplied::Schema(self.schema()),
                        Need::NodeByKey {
                            type_number, key, ..
                        } => Supplied::Item(self.by_key(*type_number, key)),
                        Need::EdgeByEnds {
                            type_number,
                            from,
                            to,
                            ..
                        } => Supplied::Item(self.by_ends(*type_number, from, to)),
                        Need::ItemById { item_id } => {
                            Supplied::Item(self.items.get(item_id.as_str()).cloned())
                        }
                        Need::EdgeCount { item_id } => Supplied::Count(self.edges_at(item_id)),
                        Need::Steps { .. } => panic!("these tests edit no text"),
                        // Nothing here was erased: an item that is not
                        // there is simply not there.
                        Need::Erased { .. } => Supplied::Erased(None),
                        Need::Adjacent { .. } | Need::EraseTarget { .. } | Need::Now => {
                            panic!("these tests do not erase");
                        }
                        Need::ItemByPath { path, .. } => Supplied::Item(
                            self.paths
                                .get(path.as_str())
                                .and_then(|item| self.items.get(item))
                                .cloned(),
                        ),
                        Need::ItemVersion { item_id, version } => Supplied::Item(
                            self.items
                                .get(item_id.as_str())
                                .filter(|view| view.version.get() == version.get())
                                .cloned(),
                        ),
                    };
                    step = session.step(supplied);
                }
                Step::Done(verdict) => return verdict,
            }
        }
    }

    /// Apply an accepted batch to the world and say what each envelope
    /// settled on.
    fn accept(&mut self, envelopes: Vec<Envelope>) -> (Vec<AtomicOp>, Vec<Settled>) {
        match self.judge(envelopes) {
            Verdict::Accept {
                effects, settled, ..
            } => {
                for effect in &effects {
                    match effect {
                        AtomicOp::PutType {
                            decl,
                            schema_version,
                            next_type,
                            next_field,
                        } => {
                            let mut schema = self.schema();
                            schema.types.retain(|known| known.name != decl.name);
                            schema.types.push(decl.clone());
                            schema.version = *schema_version;
                            schema.next_type = *next_type;
                            schema.next_field = *next_field;
                            self.schema = Some(schema);
                        }
                        AtomicOp::PutStruct {
                            item_id,
                            version,
                            value,
                            ..
                        } => {
                            self.items.insert(
                                item_id.to_string(),
                                ItemView {
                                    item_id: item_id.clone(),
                                    path: None,
                                    version: version.clone(),
                                    value: value.clone(),
                                },
                            );
                        }
                        AtomicOp::DeleteStruct { item_id, .. } => {
                            self.items.remove(item_id.as_str());
                        }
                        AtomicOp::DeleteNode { item_id, path, .. } => {
                            self.items.remove(item_id.as_str());
                            self.paths.remove(path.as_str());
                        }
                        AtomicOp::PutNode(_)
                        | AtomicOp::EditText { .. }
                        | AtomicOp::Erase { .. } => panic!("these tests write no text"),
                    }
                }
                (effects, settled)
            }
            Verdict::Reject { violations } => panic!("expected accept, got {violations:?}"),
        }
    }

    fn refused(&self, envelopes: Vec<Envelope>) -> Violation {
        match self.judge(envelopes) {
            Verdict::Reject { mut violations } => {
                assert_eq!(violations.len(), 1, "{violations:?}");
                violations.remove(0)
            }
            Verdict::Accept { .. } => panic!("expected a refusal"),
        }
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

/// person (display required, nick optional, age integer, score number,
/// active boolean, joined time), component, and two edge types: owns from
/// person to component or text (since: time, required), knows person to
/// person. One text at notes/a.md.
fn seeded() -> World {
    let mut world = World::default();
    world.accept(vec![
        declaration(
            "person",
            json!({"form": "type", "kind": "node", "fields": [
                {"name": "display", "value": "text", "required": true},
                {"name": "nick", "value": "text"},
                {"name": "age", "value": "integer"},
                {"name": "score", "value": "number"},
                {"name": "active", "value": "boolean"},
                {"name": "joined", "value": "time"}
            ]}),
        ),
        declaration("component", json!({"form": "type", "kind": "node"})),
        declaration(
            "owns",
            json!({"form": "type", "kind": "edge", "from": ["person"], "to": ["component", "text"],
                "fields": [{"name": "since", "value": "time", "required": true}]}),
        ),
        declaration(
            "knows",
            json!({"form": "type", "kind": "edge", "from": ["person"], "to": ["person"]}),
        ),
    ]);
    world.text("text-1", "notes/a.md");
    world
}

fn since() -> Value {
    json!([{"name": "since", "type": "time", "value": "2026-01-02T03:04:05Z"}])
}

/// seeded, plus ada, bob and the component billing, and ada owns billing.
fn populated() -> World {
    let mut world = seeded();
    world.accept(vec![
        node("person", "ada", display("Ada"), "n-ada"),
        node("person", "bob", display("Bob"), "n-bob"),
        node("component", "billing", json!([]), "n-billing"),
        edge(
            "owns",
            keyed("person", "ada"),
            keyed("component", "billing"),
            since(),
            "e-1",
        ),
    ]);
    world
}

// --- the rows -----------------------------------------------------------------

#[test]
fn a_type_that_is_not_declared_or_of_the_other_kind_or_built_in_is_not_found() {
    let world = seeded();
    for name in ["team", "owns", "text", "media"] {
        let refused = world.refused(vec![node(name, "k", json!([]), "n-1")]);
        assert_eq!(refused.code, ErrorCode::TypeNotFound, "{name}");
        assert_eq!(detail(&refused, "declared"), "component, person");
    }
    for name in ["cites", "person", "text"] {
        let refused = world.refused(vec![edge(
            name,
            keyed("person", "ada"),
            keyed("person", "bob"),
            json!([]),
            "e-1",
        )]);
        assert_eq!(refused.code, ErrorCode::TypeNotFound, "{name}");
        assert_eq!(detail(&refused, "declared"), "knows, owns");
    }
}

#[test]
fn a_key_that_is_empty_or_too_long_is_an_invalid_request() {
    let world = seeded();
    for key in [String::new(), "k".repeat(257), "a\0b".to_owned()] {
        let refused = world.refused(vec![node("person", &key, display("x"), "n-1")]);
        assert_eq!(
            refused.code,
            ErrorCode::InvalidRequest,
            "{} bytes",
            key.len()
        );
    }
    let mut world = world;
    world.accept(vec![node("person", &"k".repeat(256), display("x"), "n-1")]);
}

#[test]
fn a_field_that_is_not_declared_is_refused_with_the_declared_ones() {
    let world = populated();
    let fields = json!([
        {"name": "display", "type": "text", "value": "Ada"},
        {"name": "email", "type": "text", "value": "a@b"}
    ]);
    let refused = world.refused(vec![node("person", "cy", fields, "n-1")]);
    assert_eq!(refused.code, ErrorCode::FieldUndeclared);
    assert!(refused.message.contains("email"), "{}", refused.message);
    assert_eq!(
        detail(&refused, "declared"),
        "display, nick, age, score, active, joined"
    );

    let on_edge = world.refused(vec![edge(
        "knows",
        keyed("person", "ada"),
        keyed("person", "bob"),
        json!([{"name": "since", "type": "time", "value": "2026-01-02T03:04:05Z"}]),
        "e-2",
    )]);
    assert_eq!(on_edge.code, ErrorCode::FieldUndeclared);
    assert_eq!(detail(&on_edge, "declared"), "");
}

#[test]
fn a_value_that_is_not_of_the_declared_type_is_refused() {
    let world = populated();
    for wrong in [
        json!({"name": "display", "type": "integer", "value": 7}),
        json!({"name": "age", "type": "text", "value": "seven"}),
        json!({"name": "age", "type": "number", "value": 7.5}),
        json!({"name": "active", "type": "text", "value": "true"}),
        json!({"name": "joined", "type": "text", "value": "2026-01-02T03:04:05Z"}),
        json!({"name": "joined", "type": "time", "value": "yesterday"}),
        json!({"name": "joined", "type": "time", "value": "2026-13-02T03:04:05Z"}),
        json!({"name": "joined", "type": "time", "value": "2026-01-02 03:04:05"}),
    ] {
        let mut fields = vec![json!({"name": "display", "type": "text", "value": "Cy"})];
        if wrong["name"] == "display" {
            fields.clear();
        }
        fields.push(wrong.clone());
        let refused = world.refused(vec![node("person", "cy", Value::Array(fields), "n-1")]);
        assert_eq!(refused.code, ErrorCode::FieldType, "{wrong}");
        assert!(
            refused.message.contains(wrong["name"].as_str().unwrap()),
            "{}",
            refused.message
        );
        // What would have been accepted: the declared type, by its word.
        let expected = match wrong["name"].as_str().unwrap() {
            "display" => "text",
            "age" => "integer",
            "active" => "boolean",
            "joined" => "time",
            other => panic!("the case names a field the test does not know: {other}"),
        };
        assert_eq!(
            refused.details,
            [("expected".to_owned(), expected.to_owned())],
            "{wrong}"
        );
    }
    let on_edge = world.refused(vec![edge(
        "owns",
        keyed("person", "bob"),
        keyed("component", "billing"),
        json!([{"name": "since", "type": "text", "value": "2026"}]),
        "e-2",
    )]);
    assert_eq!(on_edge.code, ErrorCode::FieldType);
}

#[test]
fn every_value_type_is_kept_as_it_was_given() {
    let mut world = seeded();
    let fields = json!([
        {"name": "display", "type": "text", "value": "Ada"},
        {"name": "age", "type": "integer", "value": -36},
        {"name": "score", "type": "number", "value": 0.5},
        {"name": "active", "type": "boolean", "value": true},
        {"name": "joined", "type": "time", "value": "2026-01-02T03:04:05.250+08:00"}
    ]);
    world.accept(vec![node("person", "ada", fields, "n-ada")]);
    let ItemValue::Node { fields, key, .. } = &world.items["n-ada"].value else {
        panic!("a node was written");
    };
    assert_eq!(key, "ada");
    let schema = world.schema();
    let number = |name: &str| {
        let person = schema.find("person").unwrap();
        person
            .fields
            .iter()
            .find(|field| field.name == name)
            .unwrap()
            .number
    };
    assert_eq!(
        fields,
        &[
            (number("display"), FieldValue::Text("Ada".to_owned())),
            (number("age"), FieldValue::Integer(-36)),
            (number("score"), FieldValue::Number(0.5)),
            (number("active"), FieldValue::Boolean(true)),
            (
                number("joined"),
                FieldValue::Time("2026-01-02T03:04:05.250+08:00".to_owned())
            ),
        ]
    );
}

#[test]
fn a_missing_required_field_is_refused_and_named() {
    let world = populated();
    let refused = world.refused(vec![node(
        "person",
        "cy",
        json!([{"name": "nick", "type": "text", "value": "c"}]),
        "n-1",
    )]);
    assert_eq!(refused.code, ErrorCode::FieldMissing);
    assert_eq!(detail(&refused, "missing"), "display");

    // A node written again must carry them too: the value is replaced whole.
    let again = world.refused(vec![node("person", "ada", json!([]), "n-2")]);
    assert_eq!(again.code, ErrorCode::FieldMissing);

    let on_edge = world.refused(vec![edge(
        "owns",
        keyed("person", "bob"),
        keyed("component", "billing"),
        json!([]),
        "e-2",
    )]);
    assert_eq!(on_edge.code, ErrorCode::FieldMissing);
    assert_eq!(detail(&on_edge, "missing"), "since");
}

#[test]
fn a_field_given_twice_is_an_invalid_request() {
    let world = seeded();
    let refused = world.refused(vec![node(
        "person",
        "cy",
        json!([
            {"name": "display", "type": "text", "value": "a"},
            {"name": "display", "type": "text", "value": "b"}
        ]),
        "n-1",
    )]);
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
}

#[test]
fn an_end_that_is_no_current_item_is_refused_and_the_end_is_named() {
    let world = populated();
    for (from, to, end) in [
        (
            keyed("person", "nobody"),
            keyed("component", "billing"),
            "from",
        ),
        (keyed("person", "ada"), keyed("component", "nothing"), "to"),
        (
            Ref::Item(id("no-such-item")),
            keyed("component", "billing"),
            "from",
        ),
        (keyed("person", "ada"), Ref::Item(id("no-such-item")), "to"),
        (keyed("team", "x"), keyed("component", "billing"), "from"),
    ] {
        let refused = world.refused(vec![edge("owns", from, to, since(), "e-2")]);
        assert_eq!(refused.code, ErrorCode::EndpointNotFound, "{end}");
        assert_eq!(detail(&refused, "end"), end);
    }
}

#[test]
fn an_end_of_a_type_the_edge_does_not_admit_is_refused_with_the_admitted_ones() {
    let world = populated();
    // owns goes from a person; a component cannot be its start.
    let refused = world.refused(vec![edge(
        "owns",
        keyed("component", "billing"),
        keyed("component", "billing"),
        since(),
        "e-2",
    )]);
    assert_eq!(refused.code, ErrorCode::EndpointType);
    assert_eq!(
        (detail(&refused, "end"), detail(&refused, "admitted")),
        ("from", "person")
    );

    // knows ends at a person; a text, by identifier, does not qualify, and
    // neither does an edge.
    for to in ["text-1", "e-1"] {
        let refused = world.refused(vec![edge(
            "knows",
            keyed("person", "ada"),
            Ref::Item(id(to)),
            json!([]),
            "e-2",
        )]);
        assert_eq!(refused.code, ErrorCode::EndpointType, "{to}");
        assert_eq!(
            (detail(&refused, "end"), detail(&refused, "admitted")),
            ("to", "person")
        );
    }
}

#[test]
fn an_edge_may_end_at_a_text_and_at_a_node_named_by_identifier() {
    let mut world = populated();
    let (_, settled) = world.accept(vec![
        edge(
            "owns",
            Ref::Item(id("n-ada")),
            Ref::Item(id("text-1")),
            since(),
            "e-2",
        ),
        edge(
            "knows",
            Ref::Item(id("n-ada")),
            keyed("person", "bob"),
            json!([]),
            "e-3",
        ),
    ]);
    assert_eq!(
        settled,
        [
            Settled {
                item_id: id("e-2"),
                version: version(1)
            },
            Settled {
                item_id: id("e-3"),
                version: version(1)
            }
        ]
    );
    let ItemValue::Edge { from, to, .. } = &world.items["e-2"].value else {
        panic!("an edge was written");
    };
    assert_eq!((from, to), (&id("n-ada"), &id("text-1")));
}

#[test]
fn a_node_written_earlier_in_the_batch_can_be_an_end() {
    let mut world = seeded();
    let (effects, settled) = world.accept(vec![
        node("person", "ada", display("Ada"), "n-ada"),
        node("component", "billing", json!([]), "n-billing"),
        edge(
            "owns",
            keyed("person", "ada"),
            keyed("component", "billing"),
            since(),
            "e-1",
        ),
    ]);
    assert_eq!(effects.len(), 3);
    assert_eq!(
        settled
            .iter()
            .map(|settled| settled.item_id.as_str())
            .collect::<Vec<_>>(),
        ["n-ada", "n-billing", "e-1"]
    );
    // The other order does not hold: the edge is judged before its ends exist.
    let refused = seeded().refused(vec![
        edge(
            "owns",
            keyed("person", "ada"),
            keyed("component", "billing"),
            since(),
            "e-1",
        ),
        node("person", "ada", display("Ada"), "n-ada"),
        node("component", "billing", json!([]), "n-billing"),
    ]);
    assert_eq!(refused.code, ErrorCode::EndpointNotFound);
    assert_eq!(refused.index, 0);
}

#[test]
fn an_address_that_holds_the_same_value_is_already_in_the_target_state() {
    let world = populated();
    match world.judge(vec![
        node("person", "ada", display("Ada"), "n-other"),
        edge(
            "owns",
            keyed("person", "ada"),
            keyed("component", "billing"),
            since(),
            "e-other",
        ),
    ]) {
        Verdict::Accept {
            effects, settled, ..
        } => {
            assert!(effects.is_empty(), "nothing is written: {effects:?}");
            assert_eq!(
                settled,
                [
                    Settled {
                        item_id: id("n-ada"),
                        version: version(1)
                    },
                    Settled {
                        item_id: id("e-1"),
                        version: version(1)
                    }
                ]
            );
        }
        Verdict::Reject { violations } => panic!("{violations:?}"),
    }
}

#[test]
fn a_keyed_write_based_on_a_version_refuses_anything_but_that_version() {
    let mut world = populated();
    // Ada stands at version 1.
    let ahead = world.refused(vec![node_based_on(
        "person",
        "ada",
        display("Ada L."),
        "n-other",
        2,
    )]);
    assert_eq!(ahead.code, ErrorCode::VersionConflict);
    assert!(
        ahead.message.contains("based on version 2"),
        "{}",
        ahead.message
    );
    assert!(
        ahead.message.contains("the current version is 1"),
        "{}",
        ahead.message
    );
    let (_, settled) = world.accept(vec![node_based_on(
        "person",
        "ada",
        display("Ada L."),
        "n-other",
        1,
    )]);
    assert_eq!(
        settled,
        [Settled {
            item_id: id("n-ada"),
            version: version(2)
        }]
    );
    // The version it was written from has moved on, so the next one from 1
    // is stale and one from 2 lands.
    let behind = world.refused(vec![node_based_on(
        "person",
        "ada",
        display("Ada M."),
        "n-other",
        1,
    )]);
    assert_eq!(behind.code, ErrorCode::VersionConflict);
    assert!(
        behind.message.contains("the current version is 2"),
        "{}",
        behind.message
    );
    // A key no node stands at has no version to be based on.
    let absent = world.refused(vec![node_based_on(
        "person",
        "zed",
        display("Zed"),
        "n-zed",
        1,
    )]);
    assert_eq!(absent.code, ErrorCode::VersionConflict);
    assert!(
        absent.message.contains("no current node has this key"),
        "{}",
        absent.message
    );
}

#[test]
fn an_address_that_holds_another_value_takes_the_next_version_and_keeps_its_identity() {
    let mut world = populated();
    let (effects, settled) = world.accept(vec![node(
        "person",
        "ada",
        json!([
            {"name": "display", "type": "text", "value": "Ada L."},
            {"name": "nick", "type": "text", "value": "al"}
        ]),
        "n-other",
    )]);
    assert_eq!(
        settled,
        [Settled {
            item_id: id("n-ada"),
            version: version(2)
        }]
    );
    let [
        AtomicOp::PutStruct {
            item_id,
            version: written,
            schema_version,
            value,
        },
    ] = &effects[..]
    else {
        panic!("one put: {effects:?}");
    };
    assert_eq!(
        (item_id, written.get(), *schema_version),
        (&id("n-ada"), 2, world.schema().version)
    );
    let ItemValue::Node { fields, .. } = value else {
        panic!("a node");
    };
    assert_eq!(fields.len(), 2, "the value is replaced whole");

    // Written again without the nick, the nick is gone: nothing is merged.
    world.accept(vec![node("person", "ada", display("Ada L."), "n-other")]);
    let ItemValue::Node { fields, .. } = &world.items["n-ada"].value else {
        panic!("a node");
    };
    assert_eq!(fields.len(), 1);
    assert_eq!(world.items["n-ada"].version.get(), 3);

    let (_, settled) = world.accept(vec![edge(
        "owns",
        keyed("person", "ada"),
        keyed("component", "billing"),
        json!([{"name": "since", "type": "time", "value": "2027-01-01T00:00:00Z"}]),
        "e-other",
    )]);
    assert_eq!(
        settled,
        [Settled {
            item_id: id("e-1"),
            version: version(2)
        }]
    );
}

#[test]
fn a_new_address_creates_an_item_under_the_minted_identifier_at_version_one() {
    let mut world = seeded();
    let (effects, settled) = world.accept(vec![node("person", "ada", display("Ada"), "n-ada")]);
    assert_eq!(
        settled,
        [Settled {
            item_id: id("n-ada"),
            version: version(1)
        }]
    );
    assert!(matches!(
        &effects[..],
        [AtomicOp::PutStruct { value: ItemValue::Node { type_number, key, .. }, .. }]
            if *type_number == world.number("person") && key == "ada"
    ));
    // The same key under another type is another node.
    world.accept(vec![node("component", "ada", json!([]), "n-comp")]);
    assert_eq!(world.items.len(), 3);
}

#[test]
fn two_writes_of_one_address_in_a_batch_are_two_versions_of_one_item() {
    let mut world = seeded();
    let (effects, settled) = world.accept(vec![
        node("person", "ada", display("Ada"), "n-1"),
        node("person", "ada", display("Ada L."), "n-2"),
    ]);
    assert_eq!(effects.len(), 2);
    assert_eq!(
        settled,
        [
            Settled {
                item_id: id("n-1"),
                version: version(1)
            },
            Settled {
                item_id: id("n-1"),
                version: version(2)
            }
        ]
    );
}

#[test]
fn a_refused_element_names_its_place_and_takes_the_batch_with_it() {
    let world = seeded();
    match world.judge(vec![
        node("person", "ada", display("Ada"), "n-1"),
        node("person", "bob", json!([]), "n-2"),
        node("team", "x", json!([]), "n-3"),
    ]) {
        Verdict::Reject { violations } => {
            assert_eq!(
                violations
                    .iter()
                    .map(|violation| (violation.index, violation.code))
                    .collect::<Vec<_>>(),
                [(1, ErrorCode::FieldMissing), (2, ErrorCode::TypeNotFound)]
            );
            assert!(violations.iter().all(|violation| violation.path.is_none()));
        }
        Verdict::Accept { .. } => panic!("two elements are refused"),
    }
}

// --- provenance -----------------------------------------------------------------

fn derived(mut envelope: Envelope, sources: &Value) -> Envelope {
    envelope.payload["derivation"] =
        json!({"kind": "extraction", "processor": "agent-a", "sources": sources});
    envelope
}

#[test]
fn a_node_and_an_edge_carry_where_they_came_from() {
    let mut world = populated();
    let cite = json!([{"item_id": "text-1", "version": 1, "range": {"unit": "bytes", "start": 0, "end": 3}, "at": null}]);
    world.accept(vec![
        derived(node("person", "cy", display("Cy"), "n-cy"), &cite),
        derived(
            edge(
                "knows",
                keyed("person", "ada"),
                keyed("person", "cy"),
                json!([]),
                "e-2",
            ),
            &cite,
        ),
    ]);
    for item in ["n-cy", "e-2"] {
        let derivations = match &world.items[item].value {
            ItemValue::Node { derivations, .. } | ItemValue::Edge { derivations, .. } => {
                derivations
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(derivations.len(), 1, "{item}");
        assert_eq!(derivations[0].kind, "extraction");
        assert_eq!(derivations[0].span, None, "structure has no body to span");
        assert_eq!(derivations[0].citations[0].item_id, id("text-1"));
    }

    // The same fields with the same claim change nothing; with another
    // claim, or with none, the node takes a new version.
    let same = derived(node("person", "cy", display("Cy"), "n-x"), &cite);
    assert!(
        matches!(world.judge(vec![same]), Verdict::Accept { effects, .. } if effects.is_empty())
    );
    world.accept(vec![node("person", "cy", display("Cy"), "n-x")]);
    assert_eq!(world.items["n-cy"].version.get(), 2);
}

#[test]
fn a_claim_that_does_not_hold_refuses_the_element_as_it_does_a_text() {
    let world = populated();
    let cases = [
        (
            json!([{"item_id": "gone", "version": 1, "range": null, "at": null}]),
            ErrorCode::SourceNotFound,
        ),
        (
            json!([{"item_id": "text-1", "version": 9, "range": null, "at": null}]),
            ErrorCode::SourceNotFound,
        ),
        (
            json!([{"item_id": "text-1", "version": 1, "range": {"unit": "bytes", "start": 0, "end": 99}, "at": null}]),
            ErrorCode::RangeInvalid,
        ),
        (
            json!([
                {"item_id": "text-1", "version": 1, "range": null, "at": null},
                {"item_id": "text-1", "version": 1, "range": null, "at": null},
                {"item_id": "text-1", "version": 1, "range": null, "at": null}
            ]),
            ErrorCode::TooManySources,
        ),
        // Structure has no body: a citation cannot say which part it supports.
        (
            json!([{"item_id": "text-1", "version": 1, "range": null, "at": {"start": 0, "end": 1}}]),
            ErrorCode::InvalidRequest,
        ),
    ];
    for (sources, code) in cases {
        let refused = world.refused(vec![derived(
            node("person", "cy", display("Cy"), "n-1"),
            &sources,
        )]);
        assert_eq!(refused.code, code, "{sources}");
        let on_edge = world.refused(vec![derived(
            edge(
                "knows",
                keyed("person", "ada"),
                keyed("person", "bob"),
                json!([]),
                "e-2",
            ),
            &sources,
        )]);
        assert_eq!(on_edge.code, code);
    }
}

// --- deletion -------------------------------------------------------------------

#[test]
fn an_item_that_is_still_an_end_of_an_edge_cannot_be_deleted() {
    let mut world = populated();
    world.accept(vec![
        edge(
            "owns",
            keyed("person", "ada"),
            Ref::Item(id("text-1")),
            since(),
            "e-2",
        ),
        edge(
            "knows",
            keyed("person", "ada"),
            keyed("person", "bob"),
            json!([]),
            "e-3",
        ),
    ]);
    for (item, edges) in [("n-ada", "3"), ("n-billing", "1"), ("n-bob", "1")] {
        let refused = world.refused(vec![drop_item(item)]);
        assert_eq!(refused.code, ErrorCode::HasEdges, "{item}");
        assert_eq!(detail(&refused, "edges"), edges);
    }
    // A text is held by its edges too, by the path it is deleted at.
    let text = envelope(
        "item_delete",
        Target::Path {
            path: Path::try_from("notes/a.md").unwrap(),
            item_id: id("unused"),
        },
        json!({"form": "delete"}),
    );
    let refused = world.refused(vec![text.clone()]);
    assert_eq!(refused.code, ErrorCode::HasEdges);
    assert_eq!(detail(&refused, "edges"), "1");

    // With its edges gone the same deletions go through, and leave tombstones.
    for edge_id in ["e-1", "e-2", "e-3"] {
        let (effects, settled) = world.accept(vec![drop_item(edge_id)]);
        assert!(matches!(
            &effects[..],
            [AtomicOp::DeleteStruct { item_id, version }] if item_id == &id(edge_id) && version.get() == 2
        ));
        assert_eq!(
            settled,
            [Settled {
                item_id: id(edge_id),
                version: version(2)
            }]
        );
    }
    world.accept(vec![drop_item("n-ada")]);
    world.accept(vec![text]);
    assert!(world.by_key(world.number("person"), "ada").is_none());

    // The freed key takes a new node with a new identifier.
    let (_, settled) = world.accept(vec![node("person", "ada", display("Ada"), "n-new")]);
    assert_eq!(
        settled,
        [Settled {
            item_id: id("n-new"),
            version: version(1)
        }]
    );
}

#[test]
fn deleting_by_identifier_what_is_not_there_or_is_not_structure_is_refused() {
    let world = populated();
    let missing = world.refused(vec![drop_item("no-such-item")]);
    assert_eq!(missing.code, ErrorCode::NotFound);
    let text = world.refused(vec![drop_item("text-1")]);
    assert_eq!(text.code, ErrorCode::InvalidRequest);
    assert!(text.message.contains("path"), "{}", text.message);
}

#[test]
fn a_stale_base_on_a_deletion_by_identifier_is_a_version_conflict() {
    let world = populated();
    let mut stale = drop_item("n-bob");
    stale.based_on = Some(version(4));
    assert_eq!(world.refused(vec![stale]).code, ErrorCode::VersionConflict);
    let mut current = drop_item("n-bob");
    current.based_on = Some(version(1));
    assert!(matches!(world.judge(vec![current]), Verdict::Accept { .. }));
}

/// After any sequence of accepted batches, both ends of every current edge
/// are current items. A batch holds one to three envelopes, mixing writes
/// and deletions of nodes and edges, so an envelope is often judged against
/// what an earlier one of its own batch did; whatever is refused leaves the
/// world as it was.
#[test]
fn no_current_edge_ever_hangs() {
    let people = ["ada", "bob", "cy", "di"];
    let (mut accepted, mut refused, mut edges_seen) = (0u32, 0u32, 0u32);
    for seed in 0..40u64 {
        let mut world = seeded();
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for step in 0..60 {
            let mut batch = Vec::new();
            for part in 0..=next() % 3 {
                let a = people[usize::try_from(next() % 4).unwrap()];
                let b = people[usize::try_from(next() % 4).unwrap()];
                let minted = format!("m-{seed}-{step}-{part}");
                let knows = world.number("knows");
                let held = world
                    .items
                    .values()
                    .filter(|view| {
                        matches!(&view.value, ItemValue::Edge { type_number, .. } if *type_number == knows)
                    })
                    .nth(usize::try_from(next() % 3).unwrap());
                match next() % 7 {
                    0 | 1 => batch.push(node("person", a, display(a), &minted)),
                    2 => batch.push(edge(
                        "knows",
                        keyed("person", a),
                        keyed("person", b),
                        json!([]),
                        &minted,
                    )),
                    3 => {
                        if let Some(view) = world.by_key(world.number("person"), a) {
                            batch.push(drop_item(view.item_id.as_str()));
                        }
                    }
                    4 => {
                        if let Some(view) = held {
                            batch.push(drop_item(view.item_id.as_str()));
                        }
                    }
                    // An edge and then the deletion of one of its ends: the
                    // deletion must see the edge its own batch wrote.
                    5 => {
                        if let Some(view) = world.by_key(world.number("person"), a) {
                            batch.push(edge(
                                "knows",
                                keyed("person", a),
                                keyed("person", b),
                                json!([]),
                                &minted,
                            ));
                            batch.push(drop_item(view.item_id.as_str()));
                        }
                    }
                    // The deletion of an edge and then of one of its ends:
                    // the second must see that the first freed the end.
                    _ => {
                        if let Some(view) = held
                            && let ItemValue::Edge { from, .. } = &view.value
                        {
                            batch.push(drop_item(view.item_id.as_str()));
                            batch.push(drop_item(from.as_str()));
                        }
                    }
                }
            }
            if batch.is_empty() {
                continue;
            }
            if matches!(world.judge(batch.clone()), Verdict::Accept { .. }) {
                world.accept(batch);
                accepted += 1;
            } else {
                refused += 1;
            }
            for view in world.items.values() {
                if let ItemValue::Edge { from, to, .. } = &view.value {
                    edges_seen += 1;
                    assert!(
                        world.items.contains_key(from.as_str()),
                        "seed {seed} step {step}: from hangs"
                    );
                    assert!(
                        world.items.contains_key(to.as_str()),
                        "seed {seed} step {step}: to hangs"
                    );
                }
            }
        }
    }
    // The sequences did exercise the rule: batches were accepted, deletions
    // of held nodes and edges with missing ends were refused, and edges stood.
    assert!(accepted > 500, "{accepted} batches accepted");
    assert!(refused > 100, "{refused} batches refused");
    assert!(edges_seen > 500, "{edges_seen} edge observations");
}

/// The limit on sources is the most a value may cite, not one more than it.
#[test]
fn a_node_may_cite_exactly_as_many_sources_as_the_limit() {
    let mut world = populated();
    let two = json!([
        {"item_id": "text-1", "version": 1, "range": null, "at": null},
        {"item_id": "text-1", "version": 1, "range": {"unit": "bytes", "start": 0, "end": 0}, "at": null}
    ]);
    world.accept(vec![derived(
        node("person", "cy", display("Cy"), "n-cy"),
        &two,
    )]);
    match &world.items["n-cy"].value {
        ItemValue::Node { derivations, .. } => assert_eq!(derivations[0].citations.len(), 2),
        other => panic!("{other:?}"),
    }
}

/// A batch is judged as one: an edge an earlier envelope wrote holds its
/// ends when a later envelope tries to delete one, whether or not the host
/// had been asked about that end before. Counting only what the host has
/// committed turns this red.
#[test]
fn an_edge_of_the_batch_holds_its_ends_for_the_rest_of_the_batch() {
    let world = populated();
    let knows = |from: &str, to: &str| {
        edge(
            "knows",
            keyed("person", from),
            keyed("person", to),
            json!([]),
            "e-new",
        )
    };
    for (batch, edges) in [
        // Bob has no committed edge; the batch gives him one.
        (vec![knows("bob", "ada"), drop_item("n-bob")], "1"),
        // Ada has one committed edge; the batch gives her a second.
        (vec![knows("ada", "bob"), drop_item("n-ada")], "2"),
        // An edge from a node to itself is one edge at that node.
        (vec![knows("bob", "bob"), drop_item("n-bob")], "1"),
    ] {
        let refused = world.refused(batch);
        assert_eq!(refused.code, ErrorCode::HasEdges);
        assert_eq!(refused.index, 1, "the deletion is refused, not the edge");
        assert_eq!(detail(&refused, "edges"), edges);
    }
}

/// And the other way: an edge an earlier envelope deleted no longer holds
/// its ends, so one batch can take an edge and both of its ends away.
#[test]
fn an_edge_deleted_by_the_batch_frees_its_ends_for_the_rest_of_the_batch() {
    let mut world = populated();
    let (effects, _) = world.accept(vec![
        drop_item("e-1"),
        drop_item("n-billing"),
        drop_item("n-ada"),
    ]);
    assert_eq!(effects.len(), 3);
    assert!(world.by_key(world.number("person"), "ada").is_none());
    assert!(world.by_key(world.number("component"), "billing").is_none());
}

fn delete_at(path: &str) -> Envelope {
    envelope(
        "item_delete",
        Target::Path {
            path: Path::try_from(path).unwrap(),
            item_id: id("unused"),
        },
        json!({"form": "delete"}),
    )
}

/// A text the batch has deleted is no end for a later edge of the batch,
/// and a text the batch has tied an edge to is not deleted later in it.
/// Asking the host about the identifier after the batch changed the item
/// turns the first half red.
#[test]
fn a_text_changed_by_the_batch_is_judged_as_the_batch_left_it() {
    let world = populated();
    let to_text = || {
        edge(
            "owns",
            keyed("person", "bob"),
            Ref::Item(id("text-1")),
            since(),
            "e-new",
        )
    };
    let gone = world.refused(vec![delete_at("notes/a.md"), to_text()]);
    assert_eq!(gone.code, ErrorCode::EndpointNotFound);
    assert_eq!((gone.index, detail(&gone, "end")), (1, "to"));

    let held = world.refused(vec![to_text(), delete_at("notes/a.md")]);
    assert_eq!(held.code, ErrorCode::HasEdges);
    assert_eq!((held.index, detail(&held, "edges")), (1, "1"));
}
