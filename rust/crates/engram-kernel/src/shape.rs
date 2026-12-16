//! Layer 3: what the shapes of a covenant say of a write, judged only on
//! what the write touches.
//!
//! Each property has one criterion. Functionality and the degree bounds
//! look at the edges at the new edge's ends; acyclicity searches from the
//! new edge's end for its start, asking the host for one node's edges at a
//! time; lower bounds are judged when an edge goes, and the center of a
//! star when its node goes. Each criterion holds the batch to the state
//! the envelopes before it left, so it sees the batch's own edges too. A
//! criterion is sound only on a state that keeps the shape, which is the
//! state every accepted write leaves.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use engram_contract::{ErrorCode, ItemId};

use crate::constraint::{
    ACYCLIC, Bounds, CENTER, FUNCTIONAL, IN_DEGREE, INVERSE_FUNCTIONAL, Layer, OUT_DEGREE, Rule,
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
    let shapes: Vec<&Shape> = session.covenant().shapes_on(&decl.name).collect();
    let mut found = Vec::new();
    if shapes.is_empty() {
        return Ok(found);
    }
    // Each side is asked for only when a shape counts edges there.
    let counted = |side: fn(&Shape) -> bool, item: &ItemId, way: Way| {
        if shapes.iter().any(|shape| side(shape)) {
            session.adjacent(item, way, decl.number)
        } else {
            Ok(Vec::new())
        }
    };
    let leaving = counted(
        |shape| shape.functional || shape.out.max.is_some(),
        from,
        Way::Out,
    )?;
    let arriving = counted(
        |shape| shape.inverse_functional || shape.into.max.is_some(),
        to,
        Way::In,
    )?;
    for shape in shapes {
        let name = &shape.name;
        if shape.functional && !leaving.is_empty() {
            found.push(violated(
                shape,
                FUNCTIONAL,
                format!("`{name}`: the start of a `{}` already has one", decl.name),
            ));
        }
        if shape.inverse_functional && !arriving.is_empty() {
            found.push(violated(
                shape,
                INVERSE_FUNCTIONAL,
                format!("`{name}`: the end of a `{}` already has one", decl.name),
            ));
        }
        for (rule, edges, bounds, way) in [
            (OUT_DEGREE, &leaving, shape.out, "leave"),
            (IN_DEGREE, &arriving, shape.into, "arrive at"),
        ] {
            if let Some(max) = bounds.max
                && len(edges) >= max
            {
                found.push(violated(
                    shape,
                    rule,
                    format!(
                        "`{name}`: at most {max} `{}` may {way} a node, and this is one more",
                        decl.name
                    ),
                ));
            }
        }
        if shape.acyclic {
            match session.reach(decl.number, to, from)? {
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
            }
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
    let shapes: Vec<&Shape> = session
        .covenant()
        .shapes_on(&decl.name)
        .filter(|shape| shape.out.min.is_some() || shape.into.min.is_some())
        .collect();
    let mut found = Vec::new();
    if shapes.is_empty() {
        return Ok(found);
    }
    let left = |item: &ItemId, way: Way| -> Result<u64, Wanted> {
        let edges = session.adjacent(item, way, decl.number)?;
        Ok(len(&edges) - u64::from(edges.iter().any(|adjacent| adjacent.edge == *edge)))
    };
    let leaving = left(from, Way::Out)?;
    let arriving = left(to, Way::In)?;
    for shape in shapes {
        for (rule, remaining, bounds, way) in [
            (OUT_DEGREE, leaving, shape.out, "leave"),
            (IN_DEGREE, arriving, shape.into, "arrive at"),
        ] {
            if let Bounds { min: Some(min), .. } = bounds
                && remaining < min
            {
                found.push(violated(
                    shape,
                    rule,
                    format!(
                        "`{}`: at least {min} `{}` must {way} a node, and this leaves {remaining}",
                        shape.name, decl.name
                    ),
                ));
            }
        }
    }
    Ok(found)
}

/// What the shapes say of taking away a node of type `type_number` keyed
/// `key`: the stars it is the center of.
pub(crate) fn on_drop_node(session: &Session, type_number: u64, key: &str) -> Vec<Violation> {
    session
        .covenant()
        .shapes()
        .iter()
        .filter(|shape| {
            shape
                .center
                .as_ref()
                .is_some_and(|(center, types)| center == key && types.contains(&type_number))
        })
        .map(|shape| {
            violated(
                shape,
                CENTER,
                format!(
                    "`{}`: `{key}` is the center the `{}` edges hang on",
                    shape.name, shape.edge_type
                ),
            )
        })
        .collect()
}

/// What the shapes on `decl` say of the edges that stand: each node that
/// has more of them one way than its shape allows, and a cycle when the
/// shape is acyclic. Lower bounds and centers are judged only when an edge
/// or a node goes, so a state is not held to them here.
pub(crate) fn standing(
    shapes: &[&Shape],
    decl: &TypeDecl,
    edges: &[(ItemId, ItemId)],
) -> Vec<Violation> {
    let mut leaving: BTreeMap<&ItemId, u64> = BTreeMap::new();
    let mut arriving: BTreeMap<&ItemId, u64> = BTreeMap::new();
    for (from, to) in edges {
        *leaving.entry(from).or_default() += 1;
        *arriving.entry(to).or_default() += 1;
    }
    let mut found = Vec::new();
    for shape in shapes {
        let name = &shape.name;
        let limits = [
            (FUNCTIONAL, &leaving, shape.functional.then_some(1), "leave"),
            (
                INVERSE_FUNCTIONAL,
                &arriving,
                shape.inverse_functional.then_some(1),
                "arrive at",
            ),
            (OUT_DEGREE, &leaving, shape.out.max, "leave"),
            (IN_DEGREE, &arriving, shape.into.max, "arrive at"),
        ];
        for (rule, degrees, limit, way) in limits {
            let Some(limit) = limit else { continue };
            for (item, count) in degrees.iter().filter(|(_, count)| **count > limit) {
                let mut broken = violated(
                    shape,
                    rule,
                    format!(
                        "`{name}`: {count} `{}` {way} a node, and at most {limit} may",
                        decl.name
                    ),
                );
                broken
                    .details
                    .push(("item_id".to_owned(), item.as_str().to_owned()));
                found.push(broken);
            }
        }
        if shape.acyclic && cyclic(edges) {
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
