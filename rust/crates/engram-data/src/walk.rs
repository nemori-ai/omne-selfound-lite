//! Walking along edges: from one item, step by step, within bounds.
//!
//! A walk takes the starting item's edges, then the edges of the items
//! those reached, and so on for as many steps as asked. Three things bound
//! it: the number of steps, the number of edges it returns, and that an
//! item is reached once. The last is what makes it stop where edges form a
//! ring: an item already reached is not walked from again.
//!
//! The walk reads adjacency from one view of current state. It never loads
//! a subgraph: each step asks only for the edges at the items of the step
//! before, and stops asking when the edge bound is met.

use std::collections::BTreeSet;
use std::num::NonZeroU64;

use engram_contract::{
    ErrorCode, GraphWalkResult, ItemId, NodeKey, NodeRef, Position, TypeName, WalkDirection,
    WalkedEdge, WalkedItem,
};
use engram_kernel::{Schema, TypeKind};

use crate::graph::{declared, type_name_of};
use crate::keys::Way;
use crate::offset;
use crate::ports::StateView;
use crate::read::{DEFAULT_LIMIT, MAX_LIMIT, ReadError, not_reached};
use crate::scope::ReadScope;
use crate::state::{self, ItemKind};
use crate::structure::{self, StructKind};

/// How many steps a walk takes when the caller does not say.
pub const DEFAULT_DEPTH: u64 = 1;
/// The most steps a walk takes.
pub const MAX_DEPTH: u64 = 3;

/// What a caller asks of a walk.
#[derive(Clone, Copy, Debug)]
pub struct Walk<'a> {
    pub from: &'a NodeRef,
    /// Only edges of these types are followed; all types when empty.
    pub edge_types: &'a [TypeName],
    pub direction: Option<WalkDirection>,
    pub depth: Option<u64>,
    /// The most edges the walk returns.
    pub limit: Option<u64>,
}

fn damaged(what: &str) -> ReadError {
    ReadError::new(
        ErrorCode::Maintenance,
        format!("current state holds {what}"),
    )
}

/// A bound the caller gave, or its default, refused by name outside
/// `1..=most`.
fn bounded(given: Option<u64>, default: u64, most: u64, what: &str) -> Result<u64, ReadError> {
    let value = given.unwrap_or(default);
    if value == 0 || value > most {
        return Err(ReadError::new(
            ErrorCode::LimitTooLarge,
            format!("the {what} is {value}; it must be between 1 and {most}"),
        ));
    }
    Ok(value)
}

/// The numbers of the edge types a walk follows: `None` for all of them.
/// A name that is not a declared edge type is refused with the ones that
/// are.
fn followed_types(schema: &Schema, names: &[TypeName]) -> Result<Option<Vec<u64>>, ReadError> {
    if names.is_empty() {
        return Ok(None);
    }
    let numbers: BTreeSet<u64> = names
        .iter()
        .map(|name| declared(schema, name, TypeKind::Edge).map(|decl| decl.number))
        .collect::<Result<_, _>>()?;
    Ok(Some(numbers.into_iter().collect()))
}

/// The current item a walk starts at: a node by its type and key, or a
/// node, a text or a media item by its identifier. An edge is no place to
/// start: no edge ends at an edge.
async fn start_of(
    view: &dyn StateView,
    domain: &str,
    schema: &Schema,
    from: &NodeRef,
) -> Result<Option<ItemId>, ReadError> {
    match from {
        NodeRef::KeyRef(by_key) => {
            let decl = declared(schema, &by_key.type_, TypeKind::Node)?;
            Ok(structure::node_in(view, domain, decl.number, &by_key.key).await?)
        }
        NodeRef::ItemRef(by_id) => {
            let node = structure::entry(view, &by_id.id)
                .await?
                .is_some_and(|entry| {
                    !entry.deleted && entry.kind == StructKind::Node && entry.domain == domain
                });
            let item = state::item(view, &by_id.id)
                .await?
                .is_some_and(|entry| !entry.deleted && entry.domain == domain);
            Ok((node || item).then(|| by_id.id.clone()))
        }
    }
}

/// An item a walk reached, as a caller reads it: a node by its type and
/// key, a text or a media item by its path.
async fn reached(
    view: &dyn StateView,
    schema: &Schema,
    item_id: &ItemId,
    depth: NonZeroU64,
) -> Result<WalkedItem, ReadError> {
    if let Some(node) = structure::entry(view, item_id).await? {
        if node.deleted || node.kind != StructKind::Node {
            return Err(damaged("an edge that ends at no current node"));
        }
        let key = node
            .key
            .as_deref()
            .map(NodeKey::try_from)
            .transpose()
            .map_err(|_| damaged("a key the contract does not admit"))?;
        return Ok(WalkedItem {
            item_id: item_id.clone(),
            type_: type_name_of(schema, node.type_number)?,
            key,
            path: None,
            version: node.version,
            depth,
        });
    }
    let item = state::item(view, item_id)
        .await?
        .filter(|entry| !entry.deleted)
        .ok_or_else(|| damaged("an edge that ends at no current item"))?;
    let built_in = match item.kind {
        ItemKind::Text => "text",
        ItemKind::Media => "media",
    };
    Ok(WalkedItem {
        item_id: item_id.clone(),
        type_: TypeName::try_from(built_in)
            .map_err(|_| damaged("a built-in type the contract does not name"))?,
        key: None,
        path: Some(item.path),
        version: item.version,
        depth,
    })
}

/// A walk in progress: what it reads from, its edge bound, and what it has
/// gathered so far.
struct Walker<'a> {
    view: &'a dyn StateView,
    scope: &'a ReadScope,
    schema: &'a Schema,
    /// The most edges the walk returns.
    limit: usize,
    edges: Vec<WalkedEdge>,
    items: Vec<WalkedItem>,
    /// Every edge followed; an edge between two items of one step, or an
    /// edge followed both ways, is followed once.
    followed: BTreeSet<ItemId>,
    /// Every item reached, the start among them.
    seen: BTreeSet<ItemId>,
}

/// The edges a step asks for at one item: one way, of one type or of all.
#[derive(Clone, Copy)]
struct Side {
    way: Way,
    type_number: Option<u64>,
}

impl Walker<'_> {
    /// Follow one side of the edges at `item`, at step `depth`. Items
    /// reached for the first time go on `next`, to be walked from in the
    /// step after. `Ok(false)` when an edge more than the bound was met:
    /// the walk stops there.
    async fn follow(
        &mut self,
        item: &ItemId,
        side: Side,
        depth: NonZeroU64,
        next: &mut Vec<ItemId>,
    ) -> Result<bool, ReadError> {
        // An edge already followed was counted against the bound when it
        // was followed, so one more entry than the bound always holds an
        // edge that is new, or shows that there is none left.
        let page = structure::edges_at(
            self.view,
            item,
            side.way,
            side.type_number,
            self.limit.saturating_add(1),
        )
        .await?;
        for adjacent in page {
            if !self.followed.insert(adjacent.edge.clone()) {
                continue;
            }
            // An edge or an item the caller does not see is not shown, and
            // the walk does not go on through it.
            let edge_type = type_name_of(self.schema, adjacent.type_number)?;
            if !self.scope.sees_type(&edge_type)
                || !self.scope.sees(self.view, &adjacent.peer).await?
            {
                continue;
            }
            if self.edges.len() >= self.limit {
                return Ok(false);
            }
            let (from, to) = match side.way {
                Way::Out => (item.clone(), adjacent.peer.clone()),
                Way::In => (adjacent.peer.clone(), item.clone()),
            };
            self.edges.push(WalkedEdge {
                item_id: adjacent.edge,
                type_: edge_type,
                from,
                to,
                depth,
            });
            if self.seen.insert(adjacent.peer.clone()) {
                self.items
                    .push(reached(self.view, self.schema, &adjacent.peer, depth).await?);
                next.push(adjacent.peer);
            }
        }
        Ok(true)
    }
}

/// Walk from one item along current edges.
///
/// The result lists the edges followed and the items reached, each with
/// the step it was reached at. When the edge bound stops the walk, the
/// result is partial and names the step it stopped in; every step before
/// that one is complete.
pub async fn walk(
    view: &dyn StateView,
    scope: &ReadScope,
    asked: Walk<'_>,
    at_least: Option<&Position>,
) -> Result<GraphWalkResult, ReadError> {
    let position = view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(GraphWalkResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let depth = bounded(asked.depth, DEFAULT_DEPTH, MAX_DEPTH, "depth")?;
    let limit = offset::bound(bounded(asked.limit, DEFAULT_LIMIT, MAX_LIMIT, "limit")?);
    let schema = state::schema(view, scope.domain()).await?;
    let types: Vec<Option<u64>> = match followed_types(&schema, asked.edge_types)? {
        Some(numbers) => numbers.into_iter().map(Some).collect(),
        None => vec![None],
    };
    let ways: &[Way] = match asked.direction.unwrap_or(WalkDirection::Out) {
        WalkDirection::Out => &[Way::Out],
        WalkDirection::In => &[Way::In],
        WalkDirection::Both => &[Way::Out, Way::In],
    };
    let sides: Vec<Side> = ways
        .iter()
        .flat_map(|way| {
            types.iter().map(|type_number| Side {
                way: *way,
                type_number: *type_number,
            })
        })
        .collect();
    if let NodeRef::KeyRef(by_key) = asked.from {
        scope.admit_type(&by_key.type_)?;
    }
    let start = match start_of(view, scope.domain(), &schema, asked.from).await? {
        // A start the caller does not see is not there.
        Some(start) if scope.sees(view, &start).await? => start,
        Some(_) | None => {
            return Ok(GraphWalkResult::NotFound {
                from: asked.from.clone(),
            });
        }
    };

    let mut walker = Walker {
        view,
        scope,
        schema: &schema,
        limit,
        edges: Vec::new(),
        items: Vec::new(),
        followed: BTreeSet::new(),
        seen: BTreeSet::from([start.clone()]),
    };
    let mut stopped_at = None;
    let mut frontier = vec![start.clone()];
    'steps: for step in 1..=depth {
        let Some(step) = NonZeroU64::new(step) else {
            continue;
        };
        let mut next = Vec::new();
        for item in &frontier {
            for side in &sides {
                if !walker.follow(item, *side, step, &mut next).await? {
                    stopped_at = Some(step);
                    break 'steps;
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    Ok(GraphWalkResult::Served {
        start,
        edges: walker.edges,
        items: walker.items,
        partial: stopped_at.is_some(),
        stopped_at,
        position,
    })
}
