//! Layer-3 shapes: registration, the incremental criteria, and their
//! agreement with a full check.
//!
//! Guards C15 in the kernel: a shape is registered only with at least one
//! property, bounds that can hold, a severity its properties admit and a
//! center an end of its edge type can carry; a new edge that breaks
//! functionality, inverse functionality, an upper degree bound or
//! acyclicity is refused under the property's rule, whether what it breaks
//! with stands or came earlier in the batch; the search for a cycle stops
//! at its bound and refuses by name; a lower bound is judged when an edge
//! goes, the center of a star when its node goes; an upper bound declared
//! as a warning lets the write through and is told once per rule. On
//! random write histories every envelope's verdict is the one a full check
//! of the graph after it gives. Looking only at the batch, searching
//! without the batch's own edges, or stopping at the first shape turns
//! these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use engram_contract::{ErrorCode, ItemId, Version};
use engram_kernel::constraint::{self, Covenant, Layer, SEARCH_BOUND, SEARCH_EDGE_BOUND, Severity};
use engram_kernel::{
    ActiveModel, Adjacent, AtomicOp, Attribution, Batch, Envelope, FieldDecl, FieldType, ItemValue,
    ItemView, Limits, Need, Ref, Schema, Step, Supplied, Target, TypeDecl, TypeKind, Verdict,
    Violation, Way, start,
};
use serde_json::{Value, json};

const TASK: u64 = 3;
const TEAM: u64 = 4;
const DEPENDS_ON: u64 = 5;
const OWNED_BY: u64 = 6;
const LINKS: u64 = 7;

/// `task` and `team`; `depends_on` between tasks, with a note; `owned_by`
/// from a task to a team; `links` between texts.
fn schema() -> Schema {
    let node = |number, name: &str| TypeDecl {
        number,
        kind: TypeKind::Node,
        name: name.to_owned(),
        fields: Vec::new(),
        from: Vec::new(),
        to: Vec::new(),
    };
    let edge = |number, name: &str, from, to| TypeDecl {
        number,
        kind: TypeKind::Edge,
        name: name.to_owned(),
        fields: Vec::new(),
        from: vec![from],
        to: vec![to],
    };
    let mut depends_on = edge(DEPENDS_ON, "depends_on", TASK, TASK);
    depends_on.fields.push(FieldDecl {
        number: 1,
        name: "note".to_owned(),
        value: FieldType::Text,
        required: false,
    });
    Schema {
        version: 2,
        next_type: 8,
        next_field: 2,
        types: vec![
            node(TASK, "task"),
            node(TEAM, "team"),
            depends_on,
            edge(OWNED_BY, "owned_by", TASK, TEAM),
            edge(LINKS, "links", 1, 1),
        ],
    }
}

fn shape(name: &str, edge_type: &str, properties: &Value) -> Value {
    let mut declared = json!({"kind": "shape", "name": name, "edge_type": edge_type});
    for (property, value) in properties.as_object().unwrap() {
        declared[property] = value.clone();
    }
    declared
}

fn covenant(constraints: &[Value]) -> Covenant {
    constraint::compile(constraints, &schema().types).unwrap().0
}

fn id(value: &str) -> ItemId {
    ItemId::try_from(value).unwrap()
}

fn version(value: u64) -> Version {
    Version::from(NonZeroU64::new(value).unwrap())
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

fn type_name(number: u64) -> &'static str {
    match number {
        TASK => "task",
        TEAM => "team",
        DEPENDS_ON => "depends_on",
        OWNED_BY => "owned_by",
        _ => "links",
    }
}

fn node(node_type: u64, key: &str) -> Envelope {
    envelope(
        "node_put",
        Target::Key {
            node_type: type_name(node_type).to_owned(),
            key: key.to_owned(),
            item_id: id(&format!("n-{key}")),
        },
        json!({"form": "node", "fields": []}),
    )
}

/// An edge between two nodes named by key; tasks, unless it is `owned_by`,
/// whose end is a team.
fn edge(edge_type: u64, from: &str, to: &str) -> Envelope {
    edge_with(edge_type, from, to, &json!([]))
}

fn edge_with(edge_type: u64, from: &str, to: &str, fields: &Value) -> Envelope {
    minted_edge(
        edge_type,
        from,
        to,
        fields,
        &format!("e-{edge_type}-{from}-{to}"),
    )
}

fn minted_edge(edge_type: u64, from: &str, to: &str, fields: &Value, minted: &str) -> Envelope {
    let to_type = if edge_type == OWNED_BY { TEAM } else { TASK };
    envelope(
        "edge_put",
        Target::Ends {
            edge_type: type_name(edge_type).to_owned(),
            from: Ref::Key {
                node_type: "task".to_owned(),
                key: from.to_owned(),
            },
            to: Ref::Key {
                node_type: type_name(to_type).to_owned(),
                key: to.to_owned(),
            },
            item_id: id(minted),
        },
        json!({"form": "edge", "fields": fields}),
    )
}

fn drop_edge(edge_type: u64, from: &str, to: &str) -> Envelope {
    drop_item(&format!("e-{edge_type}-{from}-{to}"))
}

fn drop_item(item: &str) -> Envelope {
    envelope(
        "item_delete",
        Target::Item { item_id: id(item) },
        json!({"form": "delete"}),
    )
}

/// What the host holds: every current node and edge, with each item's
/// edges indexed by type and direction.
#[derive(Clone, Default)]
struct World {
    items: BTreeMap<ItemId, ItemView>,
    keys: BTreeMap<(u64, String), ItemId>,
    out: BTreeMap<(ItemId, u64), BTreeMap<ItemId, ItemId>>,
    into: BTreeMap<(ItemId, u64), BTreeMap<ItemId, ItemId>>,
    /// How many adjacency needs the last judgment asked.
    asked: usize,
}

impl World {
    fn with_tasks(keys: &[&str]) -> Self {
        let mut world = Self::default();
        for key in keys {
            world.put_node(TASK, key);
        }
        world
    }

    fn put_node(&mut self, type_number: u64, key: &str) {
        let item_id = id(&format!("n-{key}"));
        self.keys
            .insert((type_number, key.to_owned()), item_id.clone());
        self.items.insert(
            item_id.clone(),
            ItemView {
                item_id,
                path: None,
                version: version(1),
                value: ItemValue::Node {
                    type_number,
                    key: key.to_owned(),
                    fields: Vec::new(),
                    derivations: Vec::new(),
                },
            },
        );
    }

    fn put(&mut self, item_id: &ItemId, version: &Version, value: &ItemValue) {
        match value {
            ItemValue::Node {
                type_number, key, ..
            } => {
                self.keys
                    .insert((*type_number, key.clone()), item_id.clone());
            }
            ItemValue::Edge {
                type_number,
                from,
                to,
                ..
            } => {
                self.out
                    .entry((from.clone(), *type_number))
                    .or_default()
                    .insert(item_id.clone(), to.clone());
                self.into
                    .entry((to.clone(), *type_number))
                    .or_default()
                    .insert(item_id.clone(), from.clone());
            }
            ItemValue::Text { .. } | ItemValue::Media { .. } => panic!("no texts here"),
        }
        self.items.insert(
            item_id.clone(),
            ItemView {
                item_id: item_id.clone(),
                path: None,
                version: version.clone(),
                value: value.clone(),
            },
        );
    }

    fn remove(&mut self, item_id: &ItemId) {
        let Some(view) = self.items.remove(item_id) else {
            return;
        };
        match view.value {
            ItemValue::Node {
                type_number, key, ..
            } => {
                self.keys.remove(&(type_number, key));
            }
            ItemValue::Edge {
                type_number,
                from,
                to,
                ..
            } => {
                if let Some(edges) = self.out.get_mut(&(from, type_number)) {
                    edges.remove(item_id);
                }
                if let Some(edges) = self.into.get_mut(&(to, type_number)) {
                    edges.remove(item_id);
                }
            }
            ItemValue::Text { .. } | ItemValue::Media { .. } => {}
        }
    }

    /// A chain of `length` tasks `c0 -> c1 -> ...` along `depends_on`.
    fn chain(length: usize) -> Self {
        let mut world = Self::default();
        for at in 0..length {
            world.put_node(TASK, &format!("c{at}"));
        }
        for at in 1..length {
            let value = ItemValue::Edge {
                type_number: DEPENDS_ON,
                from: id(&format!("n-c{}", at - 1)),
                to: id(&format!("n-c{at}")),
                fields: Vec::new(),
                derivations: Vec::new(),
            };
            world.put(
                &id(&format!("e-{DEPENDS_ON}-c{}-c{at}", at - 1)),
                &version(1),
                &value,
            );
        }
        world
    }

    fn adjacent(&self, item_id: &ItemId, way: Way, type_number: u64) -> Vec<Adjacent> {
        let index = match way {
            Way::Out => &self.out,
            Way::In => &self.into,
        };
        index
            .get(&(item_id.clone(), type_number))
            .into_iter()
            .flatten()
            .map(|(edge, peer)| Adjacent {
                edge: edge.clone(),
                peer: peer.clone(),
            })
            .collect()
    }

    fn edge_count(&self, item_id: &ItemId) -> u64 {
        let edges: BTreeSet<&ItemId> = self
            .out
            .iter()
            .chain(self.into.iter())
            .filter(|((item, _), _)| item == item_id)
            .flat_map(|(_, edges)| edges.keys())
            .collect();
        u64::try_from(edges.len()).unwrap()
    }

    fn by_ends(&self, type_number: u64, from: &ItemId, to: &ItemId) -> Option<ItemView> {
        self.out
            .get(&(from.clone(), type_number))
            .and_then(|edges| edges.iter().find(|(_, peer)| *peer == to))
            .and_then(|(edge, _)| self.items.get(edge).cloned())
    }

    fn judge(&mut self, covenant: &Covenant, envelopes: Vec<Envelope>) -> Verdict {
        let model = ActiveModel {
            domain: "default".to_owned(),
            limits: Limits {
                text_body_bytes: 1024,
                media_bytes: 1024,
                sources_per_item: 2,
            },
            policy: engram_kernel::policy::Policy::default(),
            covenant: covenant.clone(),
        };
        self.asked = 0;
        let mut session = start(&model, &Batch { envelopes });
        let mut step = session.step(Supplied::Missing);
        loop {
            match step {
                Step::Need(needs) => {
                    assert_eq!(needs.len(), 1, "one need at a time");
                    let supplied = match &needs[0] {
                        Need::Schema { .. } => Supplied::Schema(schema()),
                        Need::NodeByKey {
                            type_number, key, ..
                        } => Supplied::Item(
                            self.keys
                                .get(&(*type_number, key.clone()))
                                .and_then(|item| self.items.get(item))
                                .cloned(),
                        ),
                        Need::EdgeByEnds {
                            type_number,
                            from,
                            to,
                            ..
                        } => Supplied::Item(self.by_ends(*type_number, from, to)),
                        Need::ItemById { item_id } => {
                            Supplied::Item(self.items.get(item_id).cloned())
                        }
                        Need::EdgeCount { item_id } => Supplied::Count(self.edge_count(item_id)),
                        Need::Adjacent {
                            item_id,
                            way,
                            type_number,
                        } => {
                            self.asked += 1;
                            Supplied::Adjacent(self.adjacent(item_id, *way, *type_number))
                        }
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

    /// Judge a batch and, when it is accepted, take its effects in.
    fn write(&mut self, covenant: &Covenant, envelopes: Vec<Envelope>) -> Verdict {
        let verdict = self.judge(covenant, envelopes);
        if let Verdict::Accept { effects, .. } = &verdict {
            for effect in effects {
                match effect {
                    AtomicOp::PutStruct {
                        item_id,
                        version,
                        value,
                        ..
                    } => self.put(item_id, version, value),
                    AtomicOp::DeleteStruct { item_id, .. } => self.remove(item_id),
                    other => panic!("no such effect here: {other:?}"),
                }
            }
        }
        verdict
    }
}

/// The rules a verdict refuses under, in order; empty for an accept.
fn refused(verdict: &Verdict) -> Vec<(usize, String)> {
    match verdict {
        Verdict::Reject { violations } => violations
            .iter()
            .map(|violation| (violation.index, rule_name(violation)))
            .collect(),
        Verdict::Accept { .. } => Vec::new(),
    }
}

fn rule_name(violation: &Violation) -> String {
    violation
        .rule
        .as_ref()
        .map_or_else(|| format!("{:?}", violation.code), |rule| rule.name.clone())
}

fn accepted(verdict: &Verdict) {
    assert!(matches!(verdict, Verdict::Accept { .. }), "{verdict:?}");
}

fn rules(verdict: &Verdict) -> Vec<String> {
    refused(verdict).into_iter().map(|(_, rule)| rule).collect()
}

// --- registration ---------------------------------------------------------------

#[test]
fn every_problem_of_a_shape_is_reported_by_name() {
    let problems = constraint::compile(
        &[
            shape("nothing", "depends_on", &json!({})),
            shape(
                "upside_down",
                "depends_on",
                &json!({"out": {"min": 3, "max": 2}}),
            ),
            shape(
                "soft_tree",
                "depends_on",
                &json!({"functional": true, "severity": "warning"}),
            ),
            shape("on_a_node", "task", &json!({"acyclic": true})),
            shape("nowhere", "ghost", &json!({"acyclic": true})),
            shape("textual", "links", &json!({"center": "hub"})),
            json!({"kind": "guard", "name": "twice", "on_type": "task", "program": "true"}),
            shape("twice", "depends_on", &json!({"acyclic": true})),
            shape(
                "fine",
                "depends_on",
                &json!({"acyclic": true, "out": {"max": 3}}),
            ),
        ],
        &schema().types,
    )
    .unwrap_err();
    let named: Vec<(&str, &str)> = problems
        .iter()
        .map(|problem| (problem.constraint.as_str(), problem.rule))
        .collect();
    assert_eq!(
        named,
        [
            ("nothing", "shape.empty"),
            ("upside_down", "shape.bounds"),
            ("soft_tree", "shape.severity"),
            ("on_a_node", "constraint.type"),
            ("nowhere", "constraint.type"),
            ("textual", "shape.center"),
            ("twice", "constraint.duplicate"),
        ]
    );
    // A degree bound may be a warning; a center on a node end registers;
    // a lower bound equal to the upper one is an exact degree.
    constraint::compile(
        &[
            shape(
                "busy",
                "owned_by",
                &json!({"in": {"max": 3}, "severity": "warning"}),
            ),
            shape("star", "owned_by", &json!({"center": "hub"})),
            shape("pair", "depends_on", &json!({"out": {"min": 2, "max": 2}})),
        ],
        &schema().types,
    )
    .unwrap();
}

// --- the criteria, one property at a time -------------------------------------

#[test]
fn functional_refuses_a_second_edge_from_one_start_standing_or_in_the_batch() {
    let tree = covenant(&[shape(
        "one_parent",
        "depends_on",
        &json!({"functional": true}),
    )]);
    let mut world = World::with_tasks(&["a", "b", "c", "d"]);
    accepted(&world.write(&tree, vec![edge(DEPENDS_ON, "a", "b")]));
    let verdict = world.write(&tree, vec![edge(DEPENDS_ON, "a", "c")]);
    assert_eq!(rules(&verdict), ["topology.functional"]);
    // Another start is free; the batch's own first edge counts.
    let verdict = world.write(
        &tree,
        vec![edge(DEPENDS_ON, "b", "c"), edge(DEPENDS_ON, "b", "d")],
    );
    assert_eq!(refused(&verdict), [(1, "topology.functional".to_owned())]);
    // Gone earlier in the batch, the standing edge no longer counts.
    accepted(&world.write(
        &tree,
        vec![drop_edge(DEPENDS_ON, "a", "b"), edge(DEPENDS_ON, "a", "c")],
    ));
    // The standing edge written again is not a second edge.
    accepted(&world.write(
        &tree,
        vec![edge_with(
            DEPENDS_ON,
            "a",
            "c",
            &json!([{"name": "note", "type": "text", "value": "again"}]),
        )],
    ));
}

#[test]
fn inverse_functional_refuses_a_second_edge_into_one_end() {
    let owner = covenant(&[shape(
        "one_task_each",
        "owned_by",
        &json!({"inverse_functional": true}),
    )]);
    let mut world = World::with_tasks(&["a", "b"]);
    world.put_node(TEAM, "t");
    world.put_node(TEAM, "u");
    accepted(&world.write(&owner, vec![edge(OWNED_BY, "a", "t")]));
    let verdict = world.write(&owner, vec![edge(OWNED_BY, "b", "t")]);
    assert_eq!(rules(&verdict), ["topology.inverse_functional"]);
    accepted(&world.write(&owner, vec![edge(OWNED_BY, "b", "u")]));
}

#[test]
fn an_upper_bound_refuses_past_it_and_as_a_warning_lets_it_through_told_once() {
    let capped = covenant(&[shape(
        "two_at_most",
        "depends_on",
        &json!({"out": {"max": 2}}),
    )]);
    let mut world = World::with_tasks(&["a", "b", "c", "d"]);
    accepted(&world.write(
        &capped,
        vec![edge(DEPENDS_ON, "a", "b"), edge(DEPENDS_ON, "a", "c")],
    ));
    let verdict = world.write(&capped, vec![edge(DEPENDS_ON, "a", "d")]);
    match &verdict {
        Verdict::Reject { violations } => {
            let rule = violations[0].rule.as_ref().unwrap();
            assert_eq!(
                (
                    rule.name.as_str(),
                    rule.layer,
                    rule.severity,
                    rule.aggregation_key.as_str()
                ),
                (
                    "topology.out_degree",
                    Layer::Shapes,
                    Severity::Error,
                    "topology.out_degree @ depends_on"
                )
            );
            assert!(violations[0].message.contains("two_at_most"));
        }
        Verdict::Accept { .. } => panic!("past its bound the edge is refused"),
    }

    let busy = covenant(&[shape(
        "busy",
        "owned_by",
        &json!({"in": {"max": 1}, "severity": "warning"}),
    )]);
    let mut world = World::with_tasks(&["a", "b", "c", "d"]);
    world.put_node(TEAM, "t");
    accepted(&world.write(&busy, vec![edge(OWNED_BY, "a", "t")]));
    match world.write(
        &busy,
        vec![
            edge(OWNED_BY, "b", "t"),
            edge(OWNED_BY, "c", "t"),
            edge(OWNED_BY, "d", "t"),
        ],
    ) {
        Verdict::Accept {
            warnings, effects, ..
        } => {
            assert_eq!(effects.len(), 3, "the three edges are written");
            assert_eq!(warnings.len(), 1, "one warning for one rule: {warnings:?}");
            let told = &warnings[0].message;
            assert!(told.contains("topology.in_degree"), "{told}");
            assert!(told.contains('3'), "{told}");
        }
        Verdict::Reject { violations } => panic!("a warning does not refuse: {violations:?}"),
    }
}

#[test]
fn acyclic_refuses_an_edge_that_closes_a_cycle_standing_or_in_the_batch() {
    let dag = covenant(&[shape("no_loops", "depends_on", &json!({"acyclic": true}))]);
    let mut world = World::with_tasks(&["a", "b", "c", "x", "y"]);
    accepted(&world.write(
        &dag,
        vec![edge(DEPENDS_ON, "a", "b"), edge(DEPENDS_ON, "b", "c")],
    ));
    assert_eq!(
        rules(&world.write(&dag, vec![edge(DEPENDS_ON, "c", "a")])),
        ["topology.acyclic"]
    );
    assert_eq!(
        rules(&world.write(&dag, vec![edge(DEPENDS_ON, "a", "a")])),
        ["topology.acyclic"],
        "an edge to itself is a cycle"
    );
    assert_eq!(
        refused(&world.write(
            &dag,
            vec![edge(DEPENDS_ON, "x", "y"), edge(DEPENDS_ON, "y", "x")]
        )),
        [(1, "topology.acyclic".to_owned())],
        "the batch's own edge closes the cycle"
    );
    accepted(&world.write(
        &dag,
        vec![drop_edge(DEPENDS_ON, "b", "c"), edge(DEPENDS_ON, "c", "a")],
    ));
}

#[test]
fn the_search_for_a_cycle_stops_at_its_bound_and_refuses_by_name() {
    let dag = covenant(&[shape("no_loops", "depends_on", &json!({"acyclic": true}))]);
    let mut world = World::chain(20_000);
    world.put_node(TASK, "z");
    let verdict = world.judge(&dag, vec![edge(DEPENDS_ON, "z", "c0")]);
    match &verdict {
        Verdict::Reject { violations } => {
            assert_eq!(rule_name(&violations[0]), "topology.search_bound");
            assert!(
                violations[0].message.contains(&SEARCH_BOUND.to_string()),
                "{}",
                violations[0].message
            );
        }
        Verdict::Accept { .. } => panic!("past the bound the write is refused"),
    }
    assert!(
        world.asked <= SEARCH_BOUND + 2,
        "the search asks at most once per node it visits: {}",
        world.asked
    );
    // Within the bound, the cycle is found.
    let mut world = World::chain(5_000);
    let verdict = world.judge(&dag, vec![edge(DEPENDS_ON, "c4999", "c0")]);
    assert_eq!(rules(&verdict), ["topology.acyclic"]);
    let verdict = world.judge(&dag, vec![edge(DEPENDS_ON, "c0", "c4999")]);
    accepted(&verdict);
}

#[test]
fn a_lower_bound_is_judged_when_an_edge_goes_and_not_when_a_node_comes() {
    let needed = covenant(&[shape(
        "depends_on_something",
        "depends_on",
        &json!({"out": {"min": 1}}),
    )]);
    let mut world = World::with_tasks(&["a", "b", "c"]);
    accepted(&world.write(&needed, vec![node(TASK, "fresh")]));
    accepted(&world.write(
        &needed,
        vec![edge(DEPENDS_ON, "a", "b"), edge(DEPENDS_ON, "a", "c")],
    ));
    accepted(&world.write(&needed, vec![drop_edge(DEPENDS_ON, "a", "b")]));
    assert_eq!(
        rules(&world.write(&needed, vec![drop_edge(DEPENDS_ON, "a", "c")])),
        ["topology.out_degree"]
    );
    let into = covenant(&[shape(
        "depended_on",
        "depends_on",
        &json!({"in": {"min": 1}}),
    )]);
    assert_eq!(
        rules(&world.write(&into, vec![drop_edge(DEPENDS_ON, "a", "c")])),
        ["topology.in_degree"]
    );
}

#[test]
fn the_center_of_a_star_cannot_be_deleted() {
    let star = covenant(&[shape(
        "hub_and_spokes",
        "owned_by",
        &json!({"center": "hub"}),
    )]);
    let mut world = World::default();
    world.put_node(TEAM, "hub");
    world.put_node(TEAM, "other");
    world.put_node(TASK, "hub");
    assert_eq!(
        rules(&world.write(&star, vec![drop_item("n-hub")])),
        ["topology.center"]
    );
    accepted(&world.write(&star, vec![drop_item("n-other")]));
}

#[test]
fn every_shape_an_edge_breaks_is_reported() {
    let both = covenant(&[
        shape("one_parent", "depends_on", &json!({"functional": true})),
        shape("no_loops", "depends_on", &json!({"acyclic": true})),
    ]);
    let mut world = World::with_tasks(&["a", "b"]);
    accepted(&world.write(&both, vec![edge(DEPENDS_ON, "b", "a")]));
    accepted(&world.write(&both, vec![node(TASK, "c")]));
    assert_eq!(
        rules(&world.write(&both, vec![edge(DEPENDS_ON, "a", "b")])),
        ["topology.acyclic"]
    );
    accepted(&world.write(&both, vec![edge(DEPENDS_ON, "a", "c")]));
    assert_eq!(
        rules(&world.write(&both, vec![edge(DEPENDS_ON, "a", "b")])),
        ["topology.functional", "topology.acyclic"]
    );
}

/// What a verdict refuses under, rule and message, in order.
fn told(verdict: &Verdict) -> Vec<(String, String)> {
    match verdict {
        Verdict::Reject { violations } => violations
            .iter()
            .map(|violation| (rule_name(violation), violation.message.clone()))
            .collect(),
        Verdict::Accept { .. } => Vec::new(),
    }
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(rule, message)| ((*rule).to_owned(), (*message).to_owned()))
        .collect()
}

/// Each property a change breaks is told under its rule, in the order the
/// shape's properties are listed, in words an agent can act on: which end
/// of the edge, which way, how many.
#[test]
fn each_property_a_change_breaks_is_told_in_order_and_in_words() {
    let strict = covenant(&[shape(
        "strict",
        "depends_on",
        &json!({
            "functional": true,
            "inverse_functional": true,
            "acyclic": true,
            "out": {"min": 1, "max": 1},
            "in": {"min": 1, "max": 1}
        }),
    )]);
    let mut world = World::with_tasks(&["a", "b", "c", "d"]);
    for (from, to) in [("d", "b"), ("b", "a"), ("a", "c")] {
        accepted(&world.write(&strict, vec![edge(DEPENDS_ON, from, to)]));
    }
    // a already has an edge leaving it, b one arriving, and b reaches a.
    assert_eq!(
        told(&world.write(&strict, vec![edge(DEPENDS_ON, "a", "b")])),
        pairs(&[
            (
                "topology.functional",
                "`strict`: the start of a `depends_on` already has one"
            ),
            (
                "topology.inverse_functional",
                "`strict`: the end of a `depends_on` already has one"
            ),
            (
                "topology.out_degree",
                "`strict`: at most 1 `depends_on` may leave a node, and this is one more"
            ),
            (
                "topology.in_degree",
                "`strict`: at most 1 `depends_on` may arrive at a node, and this is one more"
            ),
            (
                "topology.acyclic",
                "`strict`: this `depends_on` closes a cycle"
            ),
        ])
    );
    assert_eq!(
        told(&world.write(&strict, vec![drop_edge(DEPENDS_ON, "a", "c")])),
        pairs(&[
            (
                "topology.out_degree",
                "`strict`: at least 1 `depends_on` must leave a node, and this leaves 0"
            ),
            (
                "topology.in_degree",
                "`strict`: at least 1 `depends_on` must arrive at a node, and this leaves 0"
            ),
        ])
    );
    let depends_on = schema()
        .types
        .into_iter()
        .find(|decl| decl.name == "depends_on")
        .unwrap();
    // a has two edges leaving it, c two arriving.
    let fan = [(id("a"), id("b")), (id("a"), id("c")), (id("b"), id("c"))];
    let at_most_one: Vec<(String, String)> = strict
        .standing(&depends_on, &fan)
        .iter()
        .map(|violation| (rule_name(violation), violation.message.clone()))
        .collect();
    assert_eq!(
        at_most_one,
        pairs(&[
            (
                "topology.functional",
                "`strict`: 2 `depends_on` leave a node, and at most 1 may"
            ),
            (
                "topology.inverse_functional",
                "`strict`: 2 `depends_on` arrive at a node, and at most 1 may"
            ),
            (
                "topology.out_degree",
                "`strict`: 2 `depends_on` leave a node, and at most 1 may"
            ),
            (
                "topology.in_degree",
                "`strict`: 2 `depends_on` arrive at a node, and at most 1 may"
            ),
        ])
    );
    let star = covenant(&[shape("spokes", "owned_by", &json!({"center": "hub"}))]);
    let mut world = World::default();
    world.put_node(TEAM, "hub");
    assert_eq!(
        told(&world.write(&star, vec![drop_item("n-hub")])),
        pairs(&[(
            "topology.center",
            "`spokes`: `hub` is the center the `owned_by` edges hang on"
        )])
    );
}

// --- the incremental verdict against a full check -------------------------------

/// A small, seeded generator: the same seed gives the same history.
struct Choose(u64);

impl Choose {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(bound).unwrap()).unwrap()
    }
}

/// What a full check of the graph says of one envelope: the rules the
/// state after it breaks that the state before it kept, for an added edge;
/// the lower bounds a removed edge leaves broken.
fn full_check(
    shapes: &[(&str, Value)],
    before: &BTreeSet<(usize, usize)>,
    after: &BTreeSet<(usize, usize)>,
    removed: Option<(usize, usize)>,
) -> Vec<String> {
    let count = |edges: &BTreeSet<(usize, usize)>, end: fn(&(usize, usize)) -> usize, node| {
        u64::try_from(edges.iter().filter(|e| end(e) == node).count()).unwrap()
    };
    let out = |edges: &BTreeSet<(usize, usize)>, node| count(edges, |e| e.0, node);
    let into = |edges: &BTreeSet<(usize, usize)>, node| count(edges, |e| e.1, node);
    let cyclic = |edges: &BTreeSet<(usize, usize)>| {
        // A graph of a few nodes: repeatedly take away nodes with no edge in.
        let mut left = edges.clone();
        loop {
            let ends: BTreeSet<usize> = left.iter().map(|e| e.1).collect();
            let before = left.len();
            left.retain(|e| ends.contains(&e.0));
            if left.len() == before {
                return !left.is_empty();
            }
        }
    };
    let mut broken = Vec::new();
    for (_, properties) in shapes {
        let bound = |side: &str, end: &str| properties[side][end].as_u64();
        if let Some((from, to)) = removed {
            if bound("out", "min").is_some_and(|min| out(after, from) < min) {
                broken.push("topology.out_degree".to_owned());
            }
            if bound("in", "min").is_some_and(|min| into(after, to) < min) {
                broken.push("topology.in_degree".to_owned());
            }
            continue;
        }
        let Some(&(from, to)) = after.difference(before).next() else {
            continue;
        };
        if properties["functional"] == true && out(after, from) > 1 {
            broken.push("topology.functional".to_owned());
        }
        if properties["inverse_functional"] == true && into(after, to) > 1 {
            broken.push("topology.inverse_functional".to_owned());
        }
        if bound("out", "max").is_some_and(|max| out(after, from) > max) {
            broken.push("topology.out_degree".to_owned());
        }
        if bound("in", "max").is_some_and(|max| into(after, to) > max) {
            broken.push("topology.in_degree".to_owned());
        }
        if properties["acyclic"] == true && cyclic(after) {
            broken.push("topology.acyclic".to_owned());
        }
    }
    broken
}

#[test]
fn on_random_histories_each_verdict_is_the_one_a_full_check_gives() {
    let coverings: [&[(&str, Value)]; 6] = [
        &[("f", json!({"functional": true}))],
        &[("i", json!({"inverse_functional": true}))],
        &[("a", json!({"acyclic": true}))],
        &[("o", json!({"out": {"min": 1, "max": 2}}))],
        &[("n", json!({"in": {"min": 1, "max": 2}}))],
        &[
            ("a", json!({"acyclic": true})),
            ("f", json!({"functional": true})),
            ("n", json!({"in": {"max": 2}})),
        ],
    ];
    let names = ["t0", "t1", "t2", "t3", "t4", "t5"];
    let mut steps = 0;
    for (round, shapes) in coverings.iter().enumerate() {
        let declared: Vec<Value> = shapes
            .iter()
            .map(|(name, properties)| shape(name, "depends_on", properties))
            .collect();
        let covenant = covenant(&declared);
        let mut world = World::with_tasks(&names);
        let mut edges: BTreeSet<(usize, usize)> = BTreeSet::new();
        let mut ids: BTreeMap<(usize, usize), String> = BTreeMap::new();
        let mut minted = 0_u64;
        let mut choose = Choose(0x9e37_79b9_7f4a_7c15 ^ u64::try_from(round).unwrap());
        for _ in 0..150 {
            // A batch of one to three changes, each an added or a removed edge.
            let mut batch = Vec::new();
            let mut expected = Vec::new();
            let mut state = edges.clone();
            let mut view_ids = ids.clone();
            for index in 0..=choose.below(3) {
                let before = (state.clone(), view_ids.clone());
                let removing = !state.is_empty() && choose.below(3) == 0;
                let (envelope, removed) = if removing {
                    let pick = *state.iter().nth(choose.below(state.len())).unwrap();
                    state.remove(&pick);
                    (drop_item(&view_ids.remove(&pick).unwrap()), Some(pick))
                } else {
                    let pick = (choose.below(names.len()), choose.below(names.len()));
                    state.insert(pick);
                    minted += 1;
                    let minted = view_ids.entry(pick).or_insert_with(|| format!("e{minted}"));
                    let envelope =
                        minted_edge(DEPENDS_ON, names[pick.0], names[pick.1], &json!([]), minted);
                    (envelope, None)
                };
                let broken = full_check(shapes, &before.0, &state, removed);
                if !broken.is_empty() {
                    // A refused envelope leaves the batch's view as it was.
                    (state, view_ids) = before;
                }
                expected.extend(broken.into_iter().map(|rule| (index, rule)));
                batch.push(envelope);
            }
            let verdict = world.write(&covenant, batch);
            assert_eq!(refused(&verdict), expected, "round {round}, step {steps}");
            if expected.is_empty() {
                edges = state;
                ids = view_ids;
            }
            let held: BTreeSet<(usize, usize)> = world
                .out
                .iter()
                .flat_map(|((from, _), ends)| {
                    ends.values().map(move |to| {
                        let at = |item: &ItemId| {
                            names
                                .iter()
                                .position(|name| String::from(item.clone()) == format!("n-{name}"))
                                .unwrap()
                        };
                        (at(from), at(to))
                    })
                })
                .collect();
            assert_eq!(held, edges, "round {round}, step {steps}");
            steps += 1;
        }
    }
    assert_eq!(steps, 900);
}

#[test]
fn a_refusal_names_the_shape_and_the_ends() {
    let tree = covenant(&[shape(
        "one_parent",
        "depends_on",
        &json!({"functional": true}),
    )]);
    let mut world = World::with_tasks(&["a", "b", "c"]);
    accepted(&world.write(&tree, vec![edge(DEPENDS_ON, "a", "b")]));
    match world.write(&tree, vec![edge(DEPENDS_ON, "a", "c")]) {
        Verdict::Reject { violations } => {
            let details: BTreeMap<&str, &str> = violations[0]
                .details
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            assert_eq!(details.get("shape"), Some(&"one_parent"));
            assert_eq!(violations[0].code, ErrorCode::ConstraintViolated);
        }
        Verdict::Accept { .. } => panic!("refused"),
    }
}

/// The search for a cycle is bounded by the edges it reads as well as by
/// the nodes it visits: a dense graph where few nodes hold many edges is
/// refused by name before the search has read them all. Counting nodes
/// alone turns this red.
#[test]
fn the_search_for_a_cycle_stops_at_its_bound_on_edges_too() {
    let dag = covenant(&[shape("no_loops", "depends_on", &json!({"acyclic": true}))]);
    let mut world = World::default();
    let width = 400;
    world.put_node(TASK, "z");
    world.put_node(TASK, "s");
    for at in 0..width {
        world.put_node(TASK, &format!("a{at}"));
        world.put_node(TASK, &format!("b{at}"));
    }
    let link = |world: &mut World, from: &str, to: &str| {
        let value = ItemValue::Edge {
            type_number: DEPENDS_ON,
            from: id(&format!("n-{from}")),
            to: id(&format!("n-{to}")),
            fields: Vec::new(),
            derivations: Vec::new(),
        };
        world.put(&id(&format!("e-{from}-{to}")), &version(1), &value);
    };
    for at in 0..width {
        link(&mut world, "s", &format!("a{at}"));
        for to in 0..width {
            link(&mut world, &format!("a{at}"), &format!("b{to}"));
        }
    }
    let verdict = world.judge(&dag, vec![edge(DEPENDS_ON, "z", "s")]);
    assert_eq!(rules(&verdict), ["topology.search_bound"]);
    assert!(
        world.asked < 2 * width + 2,
        "it stopped on the edges it read, not on the nodes it visited: {}",
        world.asked
    );
}

// --- the edges that stand, as an activation judges them --------------------------

/// What the shapes say of the `depends_on` edges `edges` as they stand,
/// as (rule, the node named) sorted.
fn standing(constraints: &[Value], edges: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
    let decl = schema()
        .types
        .into_iter()
        .find(|decl| decl.name == "depends_on")
        .unwrap();
    let edges: Vec<(ItemId, ItemId)> = edges.iter().map(|(from, to)| (id(from), id(to))).collect();
    let mut found: Vec<(String, Option<String>)> = covenant(constraints)
        .standing(&decl, &edges)
        .into_iter()
        .map(|violation| {
            (
                rule_name(&violation),
                violation
                    .details
                    .iter()
                    .find(|(key, _)| key == "item_id")
                    .map(|(_, item)| item.clone()),
            )
        })
        .collect();
    found.sort();
    found
}

fn named(rule: &str, item: Option<&str>) -> (String, Option<String>) {
    (rule.to_owned(), item.map(str::to_owned))
}

/// An activation holds the edges that stand to the shapes as a whole: each
/// node with more edges one way than a shape allows is named once, a
/// cycle is named when the shape is acyclic and only then, and a node at
/// its limit is not over it.
#[test]
fn the_edges_that_stand_are_judged_by_their_degrees_and_by_a_cycle() {
    // a has two edges leaving it, c two arriving; b one of each.
    let fan = [("a", "b"), ("a", "c"), ("b", "c")];
    assert_eq!(
        standing(
            &[shape("tree", "depends_on", &json!({"functional": true}))],
            &fan
        ),
        [named("topology.functional", Some("a"))]
    );
    assert_eq!(
        standing(
            &[shape(
                "one_up",
                "depends_on",
                &json!({"inverse_functional": true})
            )],
            &fan
        ),
        [named("topology.inverse_functional", Some("c"))]
    );
    assert_eq!(
        standing(
            &[shape("two", "depends_on", &json!({"out": {"max": 2}}))],
            &fan
        ),
        Vec::new(),
        "two leaving is at the bound, not over it"
    );
    assert_eq!(
        standing(
            &[shape("one", "depends_on", &json!({"in": {"max": 1}}))],
            &fan
        ),
        [named("topology.in_degree", Some("c"))]
    );
    assert_eq!(
        standing(
            &[shape("few", "depends_on", &json!({"out": {"max": 1}}))],
            &[("a", "b"), ("a", "c"), ("a", "d"), ("e", "f"), ("e", "g")]
        ),
        [
            named("topology.out_degree", Some("a")),
            named("topology.out_degree", Some("e")),
        ]
    );
    let dag = [shape("no_loops", "depends_on", &json!({"acyclic": true}))];
    let diamond = [("a", "b"), ("a", "c"), ("b", "d"), ("c", "d")];
    assert_eq!(
        standing(&dag, &diamond),
        Vec::new(),
        "a diamond is no cycle"
    );
    for (cycle, what) in [
        (vec![("a", "b"), ("b", "c"), ("c", "a")], "three"),
        (
            vec![("x", "a"), ("a", "b"), ("b", "a"), ("b", "y")],
            "two, with a way in and out",
        ),
        (vec![("a", "a")], "a node on itself"),
    ] {
        assert_eq!(
            standing(&dag, &cycle),
            [named("topology.acyclic", None)],
            "{what}"
        );
    }
    // A cycle where no shape is acyclic says nothing.
    assert_eq!(
        standing(
            &[shape("tree", "depends_on", &json!({"functional": true}))],
            &[("a", "b"), ("b", "a")]
        ),
        Vec::new()
    );
}

/// The search for a cycle is refused past its bound and not at it: a
/// chain of exactly as many nodes as the bound is searched to its end.
#[test]
fn the_search_for_a_cycle_is_refused_only_past_its_bound_on_nodes() {
    let dag = covenant(&[shape("no_loops", "depends_on", &json!({"acyclic": true}))]);
    for (length, refused) in [(SEARCH_BOUND, false), (SEARCH_BOUND + 1, true)] {
        let mut world = World::chain(length);
        world.put_node(TASK, "z");
        let verdict = world.judge(&dag, vec![edge(DEPENDS_ON, "z", "c0")]);
        if refused {
            assert_eq!(rules(&verdict), ["topology.search_bound"], "{length}");
        } else {
            accepted(&verdict);
        }
    }
}

/// The same on edges: a search that reads exactly as many edges as the
/// bound goes on to its end; one more is refused.
#[test]
fn the_search_for_a_cycle_is_refused_only_past_its_bound_on_edges() {
    let dag = covenant(&[shape("no_loops", "depends_on", &json!({"acyclic": true}))]);
    // s leads to 100 nodes; each of them to the same 999 others: the search
    // from s reads 100 + 100 * 999 edges, the bound exactly.
    let (wide, deep) = (100, (SEARCH_EDGE_BOUND - 100) / 100);
    assert_eq!(wide + wide * deep, SEARCH_EDGE_BOUND);
    for (extra, refused) in [(false, false), (true, true)] {
        let mut world = World::default();
        world.put_node(TASK, "z");
        world.put_node(TASK, "s");
        for at in 0..wide {
            world.put_node(TASK, &format!("a{at}"));
        }
        for at in 0..=deep {
            world.put_node(TASK, &format!("b{at}"));
        }
        let link = |world: &mut World, from: &str, to: &str| {
            let value = ItemValue::Edge {
                type_number: DEPENDS_ON,
                from: id(&format!("n-{from}")),
                to: id(&format!("n-{to}")),
                fields: Vec::new(),
                derivations: Vec::new(),
            };
            world.put(&id(&format!("e-{from}-{to}")), &version(1), &value);
        };
        for at in 0..wide {
            link(&mut world, "s", &format!("a{at}"));
            for to in 0..deep {
                link(&mut world, &format!("a{at}"), &format!("b{to}"));
            }
        }
        if extra {
            link(&mut world, "a0", &format!("b{deep}"));
        }
        let verdict = world.judge(&dag, vec![edge(DEPENDS_ON, "z", "s")]);
        if refused {
            assert_eq!(rules(&verdict), ["topology.search_bound"]);
        } else {
            accepted(&verdict);
        }
    }
}
