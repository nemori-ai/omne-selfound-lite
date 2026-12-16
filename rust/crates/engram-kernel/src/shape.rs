//! Layer 3: what the shapes of a covenant say of a write, judged only on
//! what the write touches.
//!
//! A shape draws a few properties on its edge type: at most so many edges
//! one way at a node, functionality and inverse functionality being a
//! ceiling of one; at least so many; no cycle; and the node the edges hang
//! on. Each property has one criterion, and each kind of change asks only
//! the properties it can break: a new edge raises the degree at its two
//! ends and may close a cycle, an edge that goes lowers the degree at its
//! two ends, a node that goes may be a center, and the edges that stand
//! are held to the ceilings and to acyclicity. Whether a new edge closes a
//! cycle is searched from its end for its start, asking the host for one
//! node's edges at a time. Each criterion holds the batch to the state the
//! envelopes before it left, so it sees the batch's own edges too. A
//! criterion is sound only on a state that keeps the shape, which is the
//! state every accepted write leaves.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use engram_contract::{ErrorCode, ItemId};

use crate::constraint::{
    ACYCLIC, CENTER, FUNCTIONAL, IN_DEGREE, INVERSE_FUNCTIONAL, Layer, OUT_DEGREE, Rule,
    SEARCH_BOUND, SEARCH_BOUND_RULE, SEARCH_EDGE_BOUND, Shape,
};
use crate::decide::{Session, Wanted};
use crate::schema::TypeDecl;
use crate::{Adjacent, Violation, Way};

/// How a search for a cycle came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// The target can be reached: the edge would close a cycle.
    Found,
    /// Everything reachable was visited and the target is not among it.
    Clear,
    /// More nodes are reachable than the search may visit.
    Bounded,
}

/// A breadth-first search under way: the nodes still to expand, those seen,
/// and how it came out once it has.
#[derive(Debug)]
pub(crate) struct Search {
    queue: VecDeque<ItemId>,
    seen: BTreeSet<ItemId>,
    /// How many edges the search has read.
    read: usize,
    outcome: Option<Reach>,
}

impl From<ItemId> for Search {
    fn from(start: ItemId) -> Self {
        Self {
            queue: VecDeque::from([start.clone()]),
            seen: BTreeSet::from([start]),
            read: 0,
            outcome: None,
        }
    }
}

impl Search {
    /// Go on until the search comes out or `edges` needs the host.
    pub(crate) fn run(
        &mut self,
        target: &ItemId,
        edges: impl Fn(&ItemId) -> Result<Vec<Adjacent>, Wanted>,
    ) -> Result<Reach, Wanted> {
        loop {
            if let Some(outcome) = self.outcome {
                return Ok(outcome);
            }
            let Some(item) = self.queue.front() else {
                self.outcome = Some(Reach::Clear);
                continue;
            };
            if item == target {
                self.outcome = Some(Reach::Found);
                continue;
            }
            let next = edges(item)?;
            self.queue.pop_front();
            self.read = self.read.saturating_add(next.len());
            if self.read > SEARCH_EDGE_BOUND {
                self.outcome = Some(Reach::Bounded);
                continue;
            }
            for adjacent in next {
                if self.seen.insert(adjacent.peer.clone()) {
                    if self.seen.len() > SEARCH_BOUND {
                        self.outcome = Some(Reach::Bounded);
                        break;
                    }
                    self.queue.push_back(adjacent.peer);
                }
            }
        }
    }
}

/// One property a shape draws on its edge type.
#[derive(Clone, Copy, Debug)]
enum Property<'shape> {
    /// At most so many edges of the type meet a node one way.
    AtMost(Way, Ceiling),
    /// At least so many edges of the type meet a node one way.
    AtLeast(Way, u64),
    /// The edges of the type make no cycle.
    Acyclic,
    /// The node keyed `key`, of one of `types`, is the one the edges hang on.
    Center {
        key: &'shape str,
        types: &'shape [u64],
    },
}

/// The most edges one way a node may have.
#[derive(Clone, Copy, Debug)]
enum Ceiling {
    /// One: functionality for the edges leaving a node, inverse
    /// functionality for those arriving at it.
    One,
    /// A declared upper bound on the degree.
    Degree(u64),
}

impl Ceiling {
    fn max(self) -> u64 {
        match self {
            Self::One => 1,
            Self::Degree(max) => max,
        }
    }

    /// Whether a node with `degree` edges one way has more than allowed.
    fn exceeded(self, degree: u64) -> bool {
        degree > self.max()
    }

    /// The rule a node with too many edges `way` breaks.
    fn rule(self, way: Way) -> &'static str {
        match (self, way) {
            (Self::One, Way::Out) => FUNCTIONAL,
            (Self::One, Way::In) => INVERSE_FUNCTIONAL,
            (Self::Degree(_), way) => degree_rule(way),
        }
    }
}

/// The rule a bound on the degree `way` is told under.
fn degree_rule(way: Way) -> &'static str {
    match way {
        Way::Out => OUT_DEGREE,
        Way::In => IN_DEGREE,
    }
}

/// How a message says that an edge meets a node `way`.
fn verb(way: Way) -> &'static str {
    match way {
        Way::Out => "leave",
        Way::In => "arrive at",
    }
}

/// Which end of an edge meets a node `way`.
fn which_end(way: Way) -> &'static str {
    match way {
        Way::Out => "start",
        Way::In => "end",
    }
}

impl Shape {
    /// The properties the shape draws, in the order its violations are
    /// told.
    fn properties(&self) -> impl Iterator<Item = Property<'_>> {
        [
            self.functional
                .then_some(Property::AtMost(Way::Out, Ceiling::One)),
            self.inverse_functional
                .then_some(Property::AtMost(Way::In, Ceiling::One)),
            self.out
                .max
                .map(|max| Property::AtMost(Way::Out, Ceiling::Degree(max))),
            self.into
                .max
                .map(|max| Property::AtMost(Way::In, Ceiling::Degree(max))),
            self.out.min.map(|min| Property::AtLeast(Way::Out, min)),
            self.into.min.map(|min| Property::AtLeast(Way::In, min)),
            self.acyclic.then_some(Property::Acyclic),
            self.center
                .as_ref()
                .map(|(key, types)| Property::Center { key, types }),
        ]
        .into_iter()
        .flatten()
    }
}

/// Every property `shapes` draw, each with its shape, shape by shape in the
/// order declared.
fn drawn<'covenant>(
    shapes: impl Iterator<Item = &'covenant Shape>,
) -> Vec<(&'covenant Shape, Property<'covenant>)> {
    shapes
        .flat_map(|shape| shape.properties().map(move |property| (shape, property)))
        .collect()
}

/// One thing for each way an edge meets a node.
struct ByWay<T> {
    leaving: T,
    arriving: T,
}

impl<T> ByWay<T> {
    fn at(&self, way: Way) -> &T {
        match way {
            Way::Out => &self.leaving,
            Way::In => &self.arriving,
        }
    }
}

/// The edges of `decl` leaving `from` and arriving at `to`, the two ends
/// of one edge. The host is asked for a side only when `counted` says a
/// property counts the edges there.
fn at_ends(
    session: &Session,
    decl: &TypeDecl,
    from: &ItemId,
    to: &ItemId,
    counted: impl Fn(Way) -> bool,
) -> Result<ByWay<Vec<Adjacent>>, Wanted> {
    let side = |item: &ItemId, way: Way| {
        if counted(way) {
            session.adjacent(item, way, decl.number)
        } else {
            Ok(Vec::new())
        }
    };
    Ok(ByWay {
        leaving: side(from, Way::Out)?,
        arriving: side(to, Way::In)?,
    })
}

/// How many of `edges` leave and arrive at each node.
fn degrees(edges: &[(ItemId, ItemId)]) -> ByWay<BTreeMap<&ItemId, u64>> {
    let mut degrees = ByWay {
        leaving: BTreeMap::new(),
        arriving: BTreeMap::new(),
    };
    for (from, to) in edges {
        *degrees.leaving.entry(from).or_default() += 1;
        *degrees.arriving.entry(to).or_default() += 1;
    }
    degrees
}

/// A violation of a shape on its edge type.
fn violated(shape: &Shape, rule: &str, message: String) -> Violation {
    Violation {
        index: 0,
        code: ErrorCode::ConstraintViolated,
        path: None,
        message,
        details: vec![("shape".to_owned(), shape.name.clone())],
        rule: Some(Box::new(Rule {
            layer: Layer::Shapes,
            name: rule.to_owned(),
            severity: shape.severity,
            aggregation_key: format!("{rule} @ {}", shape.edge_type),
        })),
    }
}

fn len(edges: &[Adjacent]) -> u64 {
    u64::try_from(edges.len()).unwrap_or(u64::MAX)
}

/// What the shapes on `decl` say of a new edge from `from` to `to`: every
/// property it breaks, shape by shape in the order declared.
pub(crate) fn on_put(
    session: &Session,
    decl: &TypeDecl,
    from: &ItemId,
    to: &ItemId,
) -> Result<Vec<Violation>, Wanted> {
    let drawn = drawn(session.covenant().shapes_on(&decl.name));
    let ends = at_ends(session, decl, from, to, |way| {
        drawn
            .iter()
            .any(|(_, property)| matches!(property, Property::AtMost(at, _) if *at == way))
    })?;
    let mut found = Vec::new();
    for (shape, property) in drawn {
        let name = &shape.name;
        match property {
            Property::AtMost(way, ceiling) => {
                if ceiling.exceeded(len(ends.at(way)).saturating_add(1)) {
                    let message = match ceiling {
                        Ceiling::One => format!(
                            "`{name}`: the {} of a `{}` already has one",
                            which_end(way),
                            decl.name
                        ),
                        Ceiling::Degree(max) => format!(
                            "`{name}`: at most {max} `{}` may {} a node, and this is one more",
                            decl.name,
                            verb(way)
                        ),
                    };
                    found.push(violated(shape, ceiling.rule(way), message));
                }
            }
            Property::Acyclic => match session.reach(decl.number, to, from)? {
                Reach::Found => found.push(violated(
                    shape,
                    ACYCLIC,
                    format!("`{name}`: this `{}` closes a cycle", decl.name),
                )),
                Reach::Bounded => found.push(violated(
                    shape,
                    SEARCH_BOUND_RULE,
                    format!(
                        "`{name}`: more than {SEARCH_BOUND} nodes or {SEARCH_EDGE_BOUND} edges are \
                         reachable from the end of this `{}`, so whether it closes a cycle is not \
                         decided and it is refused",
                        decl.name
                    ),
                )),
                Reach::Clear => {}
            },
            // A new edge lowers no degree and takes no node away.
            Property::AtLeast(..) | Property::Center { .. } => {}
        }
    }
    Ok(found)
}

/// What the shapes on `decl` say of taking away the edge `edge` from
/// `from` to `to`: every lower bound it leaves broken.
pub(crate) fn on_drop_edge(
    session: &Session,
    decl: &TypeDecl,
    edge: &ItemId,
    from: &ItemId,
    to: &ItemId,
) -> Result<Vec<Violation>, Wanted> {
    let drawn = drawn(session.covenant().shapes_on(&decl.name));
    let ends = at_ends(session, decl, from, to, |way| {
        drawn
            .iter()
            .any(|(_, property)| matches!(property, Property::AtLeast(at, _) if *at == way))
    })?;
    let mut found = Vec::new();
    for (shape, property) in drawn {
        match property {
            Property::AtLeast(way, min) => {
                let edges = ends.at(way);
                let remaining =
                    len(edges) - u64::from(edges.iter().any(|adjacent| adjacent.edge == *edge));
                if remaining < min {
                    found.push(violated(
                        shape,
                        degree_rule(way),
                        format!(
                            "`{}`: at least {min} `{}` must {} a node, and this leaves {remaining}",
                            shape.name,
                            decl.name,
                            verb(way)
                        ),
                    ));
                }
            }
            // An edge that goes raises no degree, closes no cycle and
            // takes no node away.
            Property::AtMost(..) | Property::Acyclic | Property::Center { .. } => {}
        }
    }
    Ok(found)
}

/// What the shapes say of taking away a node of type `type_number` keyed
/// `key`: the stars it is the center of.
pub(crate) fn on_drop_node(session: &Session, type_number: u64, key: &str) -> Vec<Violation> {
    let mut found = Vec::new();
    for (shape, property) in drawn(session.covenant().shapes().iter()) {
        match property {
            Property::Center { key: center, types } => {
                if center == key && types.contains(&type_number) {
                    found.push(violated(
                        shape,
                        CENTER,
                        format!(
                            "`{}`: `{key}` is the center the `{}` edges hang on",
                            shape.name, shape.edge_type
                        ),
                    ));
                }
            }
            // A node goes only once no edge meets it, so it changes no
            // degree and closes no cycle.
            Property::AtMost(..) | Property::AtLeast(..) | Property::Acyclic => {}
        }
    }
    found
}

/// What the shapes on `decl` say of the edges that stand: each node that
/// has more of them one way than its shape allows, and a cycle when the
/// shape is acyclic.
pub(crate) fn standing(
    shapes: &[&Shape],
    decl: &TypeDecl,
    edges: &[(ItemId, ItemId)],
) -> Vec<Violation> {
    let degrees = degrees(edges);
    let mut found = Vec::new();
    for (shape, property) in drawn(shapes.iter().copied()) {
        let name = &shape.name;
        match property {
            Property::AtMost(way, ceiling) => {
                for (item, degree) in degrees.at(way) {
                    if ceiling.exceeded(*degree) {
                        let mut broken = violated(
                            shape,
                            ceiling.rule(way),
                            format!(
                                "`{name}`: {degree} `{}` {} a node, and at most {} may",
                                decl.name,
                                verb(way),
                                ceiling.max()
                            ),
                        );
                        broken
                            .details
                            .push(("item_id".to_owned(), item.as_str().to_owned()));
                        found.push(broken);
                    }
                }
            }
            Property::Acyclic => {
                if cyclic(edges) {
                    found.push(violated(
                        shape,
                        ACYCLIC,
                        format!(
                            "`{name}`: the `{}` edges that stand make a cycle",
                            decl.name
                        ),
                    ));
                }
            }
            // Lower bounds and centers are judged only when an edge or a
            // node goes, so the edges that stand are not held to them.
            Property::AtLeast(..) | Property::Center { .. } => {}
        }
    }
    found
}

/// Whether the edges make a cycle: take away, again and again, the nodes no
/// edge arrives at; what is left is a cycle or leads into one.
fn cyclic(edges: &[(ItemId, ItemId)]) -> bool {
    let mut arriving: BTreeMap<&ItemId, usize> = BTreeMap::new();
    let mut leaving: BTreeMap<&ItemId, Vec<&ItemId>> = BTreeMap::new();
    for (from, to) in edges {
        arriving.entry(from).or_default();
        *arriving.entry(to).or_default() += 1;
        leaving.entry(from).or_default().push(to);
    }
    let mut free: Vec<&ItemId> = arriving
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(item, _)| *item)
        .collect();
    let mut taken = 0;
    while let Some(item) = free.pop() {
        taken += 1;
        for next in leaving.get(item).into_iter().flatten() {
            if let Some(count) = arriving.get_mut(next) {
                *count -= 1;
                if *count == 0 {
                    free.push(next);
                }
            }
        }
    }
    taken < arriving.len()
}
