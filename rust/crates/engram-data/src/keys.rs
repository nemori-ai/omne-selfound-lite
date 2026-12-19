//! The key layout of current state: one constructor and one parser per family.
//!
//! This is the only place that knows what the bytes of a key look like. A
//! key is a family byte followed by its parts, each led by a zero byte;
//! numbers are eight bytes big-endian, so byte order is numeric order. A
//! variable-length part that is not the last one must not contain a zero
//! byte; item ids are minted by the server and never do.
//!
//! | family | key | value |
//! | --- | --- | --- |
//! | item `n` | item id | the item's entry: kind, address, latest version, provenance |
//! | body `b` | item id | a text's current body, raw |
//! | path `p` | domain, path | the item at the path, with its kind |
//! | version `h` | item id, version | that version's row |
//! | cited `o` | source id, citing id | empty |
//! | type `t` | domain, type name | the declared type as it stands |
//! | schema `s` | domain | the schema version and the two counters |
//! | type count `c` | domain, type number | how many current items have the type |
//! | structure `g` | item id | a node's or an edge's entry: type, address, fields, provenance |
//! | node key `k` | domain, type number, key | the node the type and key name |
//! | ends `e` | domain, type number, from id, to id | the edge of the type between the two |
//! | adjacent `a` | item id, direction, type number, peer id, edge id | empty |
//! | erased `z` | item id | where and as what the item was erased |
//! | erasure `q` | — | the position of the most recent erasure |
//! | refs `r` | digest, item id | how many versions of the item reference the original |
//! | earliest `x` | — | the last position a baseline replaced: history is read after it |

use engram_contract::{ItemId, Path};

use crate::ports::KeyRange;

/// The one domain this program serves. Records carry no domain yet.
pub const DEFAULT_DOMAIN: &str = "default";

const SEP: u8 = 0;
const ITEM: u8 = b'n';
const BODY: u8 = b'b';
const PATH: u8 = b'p';
const VERSION: u8 = b'h';
const CITED: u8 = b'o';
const TYPE: u8 = b't';
const SCHEMA: u8 = b's';
const TYPE_COUNT: u8 = b'c';
const STRUCTURE: u8 = b'g';
const NODE_KEY: u8 = b'k';
const ENDS: u8 = b'e';
const ADJACENT: u8 = b'a';

/// The family of the bytes of one original: digest to the run that holds
/// them and its size.
const RAW: u8 = b'm';

/// The family of items that were erased: where and as what each was erased.
const ERASED: u8 = b'z';

/// The one key that says where the most recent erasure was committed.
const ERASURE: u8 = b'q';

/// The family of items that reference an original, by its digest: how many
/// versions of each item reference it.
const REFS: u8 = b'r';
/// The one key that says the last position a baseline replaced.
const EARLIEST: u8 = b'x';

/// Which way an edge runs from the item an adjacency entry stands at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// The edge leaves the item.
    Out,
    /// The edge arrives at the item.
    In,
}

impl Way {
    fn byte(self) -> u8 {
        match self {
            Self::Out => b'o',
            Self::In => b'i',
        }
    }
}

fn key(family: u8, parts: &[&[u8]]) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + parts.iter().map(|part| part.len() + 1).sum::<usize>());
    key.push(family);
    for part in parts {
        key.push(SEP);
        key.extend_from_slice(part);
    }
    key
}

/// Every key that starts with `prefix`.
fn starting_with(prefix: Vec<u8>) -> KeyRange {
    let mut end = prefix.clone();
    while let Some(last) = end.pop() {
        if let Some(next) = last.checked_add(1) {
            end.push(next);
            break;
        }
    }
    KeyRange { start: prefix, end }
}

/// The smallest key greater than `key`.
fn just_after(mut key: Vec<u8>) -> Vec<u8> {
    key.push(0);
    key
}

fn text(bytes: &[u8]) -> Option<String> {
    String::from_utf8(bytes.to_vec()).ok()
}

// --- item and body: by item id -------------------------------------------------

pub fn item(item_id: &ItemId) -> Vec<u8> {
    key(ITEM, &[item_id.as_bytes()])
}

pub fn items() -> KeyRange {
    starting_with(key(ITEM, &[b""]))
}

pub fn item_of(key: &[u8]) -> Option<ItemId> {
    let id = key.strip_prefix(&[ITEM, SEP])?;
    ItemId::try_from(text(id)?).ok()
}

pub fn body(item_id: &ItemId) -> Vec<u8> {
    key(BODY, &[item_id.as_bytes()])
}

// --- type and schema: by domain ---------------------------------------------------

/// The declared type of a name.
pub fn type_named(domain: &str, name: &str) -> Vec<u8> {
    key(TYPE, &[domain.as_bytes(), name.as_bytes()])
}

/// Every declared type of a domain, in name order.
pub fn types(domain: &str) -> KeyRange {
    starting_with(key(TYPE, &[domain.as_bytes(), b""]))
}

/// The schema version and counters of a domain.
pub fn schema(domain: &str) -> Vec<u8> {
    key(SCHEMA, &[domain.as_bytes()])
}

/// How many current items have the declared type of this number.
pub fn type_count(domain: &str, number: u64) -> Vec<u8> {
    key(TYPE_COUNT, &[domain.as_bytes(), &number.to_be_bytes()])
}

// --- structure: nodes and edges -----------------------------------------------------

/// The entry of a node or an edge.
pub fn structure(item_id: &ItemId) -> Vec<u8> {
    key(STRUCTURE, &[item_id.as_bytes()])
}

/// Every node and edge, current or tombstone.
pub fn structures() -> KeyRange {
    starting_with(vec![STRUCTURE, SEP])
}

pub fn structure_of(key: &[u8]) -> Option<ItemId> {
    let id = key.strip_prefix(&[STRUCTURE, SEP])?;
    ItemId::try_from(text(id)?).ok()
}

/// The node a declared type and a key name.
pub fn node_key(domain: &str, type_number: u64, node_key: &str) -> Vec<u8> {
    key(
        NODE_KEY,
        &[
            domain.as_bytes(),
            &type_number.to_be_bytes(),
            node_key.as_bytes(),
        ],
    )
}

/// The node keys of a type that start with `prefix`, after the key `after`
/// when given. A key holds no zero byte, so byte order is key order.
pub fn node_keys(domain: &str, type_number: u64, prefix: &str, after: Option<&str>) -> KeyRange {
    let mut range = starting_with(node_key(domain, type_number, prefix));
    if let Some(after) = after {
        // A cursor before the prefix does not widen the range.
        range.start = range
            .start
            .max(just_after(node_key(domain, type_number, after)));
    }
    range
}

/// The key of a node, from the entry that leads to it under its type.
pub fn node_key_of(domain: &str, type_number: u64, entry: &[u8]) -> Option<String> {
    text(entry.strip_prefix(node_key(domain, type_number, "").as_slice())?)
}

/// The edge of a declared type from one item to another.
pub fn ends(domain: &str, type_number: u64, from: &ItemId, to: &ItemId) -> Vec<u8> {
    key(
        ENDS,
        &[
            domain.as_bytes(),
            &type_number.to_be_bytes(),
            from.as_bytes(),
            to.as_bytes(),
        ],
    )
}

/// Every current edge of a declared type in a domain.
pub fn edges_of_type(domain: &str, type_number: u64) -> KeyRange {
    starting_with(key(
        ENDS,
        &[domain.as_bytes(), &type_number.to_be_bytes(), b""],
    ))
}

/// One edge as it stands at one of its ends.
pub fn adjacent(
    item: &ItemId,
    way: Way,
    type_number: u64,
    peer: &ItemId,
    edge: &ItemId,
) -> Vec<u8> {
    key(
        ADJACENT,
        &[
            item.as_bytes(),
            &[way.byte()],
            &type_number.to_be_bytes(),
            peer.as_bytes(),
            edge.as_bytes(),
        ],
    )
}

/// Every edge that stands at an item, in either direction.
pub fn adjacency(item: &ItemId) -> KeyRange {
    starting_with(key(ADJACENT, &[item.as_bytes(), b""]))
}

/// The edges that stand at an item one way: all of them, or those of one
/// type.
pub fn adjacent_at(item: &ItemId, way: Way, type_number: Option<u64>) -> KeyRange {
    let way = [way.byte()];
    starting_with(match type_number {
        Some(number) => key(
            ADJACENT,
            &[item.as_bytes(), &way, &number.to_be_bytes(), b""],
        ),
        None => key(ADJACENT, &[item.as_bytes(), &way, b""]),
    })
}

/// What an adjacency entry at `item` one way says: the number of the
/// edge's type, the item at its other end, and the edge.
pub fn adjacent_parts(item: &ItemId, way: Way, entry: &[u8]) -> Option<(u64, ItemId, ItemId)> {
    let rest =
        entry.strip_prefix(key(ADJACENT, &[item.as_bytes(), &[way.byte()], b""]).as_slice())?;
    let (number, rest) = rest.split_first_chunk::<8>()?;
    let mut parts = rest.strip_prefix(&[SEP])?.split(|byte| *byte == SEP);
    let peer = ItemId::try_from(text(parts.next()?)?).ok()?;
    let edge = ItemId::try_from(text(parts.next()?)?).ok()?;
    parts
        .next()
        .is_none()
        .then_some((u64::from_be_bytes(*number), peer, edge))
}

/// The identifier of the edge an adjacency key names: its last part. Item
/// ids hold no zero byte, so the part starts after the key's last one.
pub fn adjacent_edge(key: &[u8]) -> &[u8] {
    key.rsplit(|byte| *byte == SEP).next().unwrap_or(key)
}

// --- path: by domain and path ---------------------------------------------------

pub fn path(domain: &str, path: &Path) -> Vec<u8> {
    key(PATH, &[domain.as_bytes(), path.as_bytes()])
}

/// The paths of a domain that start with `prefix`, after `after` when given.
pub fn paths(domain: &str, prefix: &str, after: Option<&Path>) -> KeyRange {
    let mut range = starting_with(key(PATH, &[domain.as_bytes(), prefix.as_bytes()]));
    if let Some(after) = after {
        // A cursor before the prefix does not widen the range.
        range.start = range.start.max(just_after(path(domain, after)));
    }
    range
}

pub fn path_of(domain: &str, key: &[u8]) -> Option<Path> {
    let rest = key.strip_prefix(&[PATH, SEP])?;
    let rest = rest.strip_prefix(domain.as_bytes())?;
    let path = rest.strip_prefix(&[SEP])?;
    Path::try_from(text(path)?).ok()
}

// --- version: by item id and version -------------------------------------------

pub fn version(item_id: &ItemId, version: u64) -> Vec<u8> {
    key(VERSION, &[item_id.as_bytes(), &version.to_be_bytes()])
}

/// An item's versions below `before`, or all of them.
pub fn versions(item_id: &ItemId, before: Option<u64>) -> KeyRange {
    let mut range = starting_with(key(VERSION, &[item_id.as_bytes(), b""]));
    if let Some(before) = before {
        range.end = version(item_id, before);
    }
    range
}

/// Every version row of every item.
pub fn all_versions() -> KeyRange {
    starting_with(key(VERSION, &[b""]))
}

pub fn version_of(key: &[u8]) -> Option<(ItemId, u64)> {
    let rest = key.strip_prefix(&[VERSION, SEP])?;
    let (rest, number) = rest.split_last_chunk::<8>()?;
    let id = rest.strip_suffix(&[SEP])?;
    Some((
        ItemId::try_from(text(id)?).ok()?,
        u64::from_be_bytes(*number),
    ))
}

// --- cited: by source and citing item --------------------------------------------

pub fn cited(source: &ItemId, citer: &ItemId) -> Vec<u8> {
    key(CITED, &[source.as_bytes(), citer.as_bytes()])
}

/// The items that cite `source`, after `after` when given.
pub fn citers(source: &ItemId, after: Option<&ItemId>) -> KeyRange {
    let mut range = starting_with(key(CITED, &[source.as_bytes(), b""]));
    if let Some(after) = after {
        range.start = just_after(cited(source, after));
    }
    range
}

/// Every (source, citer) pair.
pub fn all_cited() -> KeyRange {
    starting_with(key(CITED, &[b""]))
}

pub fn cited_of(key: &[u8]) -> Option<(ItemId, ItemId)> {
    let rest = key.strip_prefix(&[CITED, SEP])?;
    let split = rest.iter().position(|byte| *byte == SEP)?;
    let (source, citer) = (&rest[..split], &rest[split + 1..]);
    Some((
        ItemId::try_from(text(source)?).ok()?,
        ItemId::try_from(text(citer)?).ok()?,
    ))
}

/// Every path of a domain.
pub fn all_paths(domain: &str) -> KeyRange {
    paths(domain, "", None)
}

// --- original bytes: by digest --------------------------------------------------

pub fn raw(digest: &str) -> Vec<u8> {
    key(RAW, &[digest.as_bytes()])
}

pub fn raw_of(key: &[u8]) -> Option<String> {
    text(key.strip_prefix(&[RAW, SEP])?)
}

pub fn raws() -> KeyRange {
    starting_with(key(RAW, &[b""]))
}

// --- erased: by item id -------------------------------------------------------

/// The last position a baseline replaced: one key, written when a reclaim
/// record is folded. History is read after it.
pub fn earliest() -> Vec<u8> {
    vec![EARLIEST]
}

/// Where the most recent erasure was committed: one key, so a copy of the
/// store can say whether it has applied every erasure.
pub fn last_erasure() -> Vec<u8> {
    vec![ERASURE]
}

pub fn erased(item_id: &ItemId) -> Vec<u8> {
    key(ERASED, &[item_id.as_bytes()])
}

/// The item a key of the erased family names.
pub fn erased_of(key: &[u8]) -> Option<ItemId> {
    text(key.strip_prefix(&[ERASED, SEP])?).and_then(|id| ItemId::try_from(id).ok())
}

/// Every erased item.
pub fn all_erased() -> KeyRange {
    starting_with(key(ERASED, &[b""]))
}

// --- refs: by digest and item id ----------------------------------------------

/// How many versions of `item_id` reference the original bytes of `digest`.
pub fn refs(digest: &str, item_id: &ItemId) -> Vec<u8> {
    key(REFS, &[digest.as_bytes(), item_id.as_bytes()])
}

/// Every item's reference count to an original.
pub fn all_refs() -> KeyRange {
    starting_with(key(REFS, &[b""]))
}

/// Every item whose reference count to the original bytes of `digest` is kept.
pub fn refs_of_digest(digest: &str) -> KeyRange {
    starting_with(key(REFS, &[digest.as_bytes(), b""]))
}

/// The digest and item id a refs key names.
pub fn refs_of(key: &[u8]) -> Option<(String, ItemId)> {
    let rest = key.strip_prefix(&[REFS, SEP])?;
    let split = rest.iter().position(|byte| *byte == SEP)?;
    let (digest, item) = (&rest[..split], &rest[split + 1..]);
    Some((text(digest)?, ItemId::try_from(text(item)?).ok()?))
}
