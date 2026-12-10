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
