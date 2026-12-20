//! The domains of a tenant: the default one, which is always there, and
//! each one created since, kept as a `_domain` node of the system domain
//! whose key is its name.

use engram_contract::{ItemId, Position, Version};
use engram_kernel::{DOMAIN_TYPE, SYSTEM_DOMAIN, Schema};

use crate::keys::DEFAULT_DOMAIN;
use crate::ports::{StateError, StateView};
use crate::structure;

/// The longest name a domain may have, in bytes.
pub const NAME_LIMIT: usize = 63;

/// Whether `name` has the shape of a domain name: lowercase ASCII letters,
/// digits and hyphens, starting with a letter or a digit, at most
/// [`NAME_LIMIT`] bytes. A name that starts with `_` is the system's.
pub fn well_formed(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && name.len() <= NAME_LIMIT
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// The type number of the `_domain` nodes.
pub(crate) fn domain_type() -> u64 {
    Schema::system()
        .find(DOMAIN_TYPE)
        .map(|decl| decl.number)
        .expect("the system schema declares the domain type")
}

/// The node that keeps a created domain, when there is one.
async fn node(view: &dyn StateView, name: &str) -> Result<Option<ItemId>, StateError> {
    structure::node_in(view, SYSTEM_DOMAIN, domain_type(), name).await
}

/// Whether the tenant `view` reads has a domain named `name`.
///
/// # Errors
/// The view cannot be read.
pub async fn exists(view: &dyn StateView, name: &str) -> Result<bool, StateError> {
    Ok(name == DEFAULT_DOMAIN || node(view, name).await?.is_some())
}

/// Every domain the tenant has, in name order: always the default domain,
/// plus each live `_domain` node created in the system domain.
///
/// # Errors
/// The view cannot be read.
pub async fn list(view: &dyn StateView) -> Result<Vec<String>, StateError> {
    let mut names = vec![DEFAULT_DOMAIN.to_owned()];
    let mut after: Option<String> = None;
    loop {
        let page = structure::node_page_in(
            view,
            SYSTEM_DOMAIN,
            domain_type(),
            "",
            after.as_deref(),
            crate::state::SCAN_PAGE,
        )
        .await?;
        let last = page.len() < crate::state::SCAN_PAGE;
        for (key, _) in page {
            if key != DEFAULT_DOMAIN {
                names.push(key.clone());
            }
            after = Some(key);
        }
        if last {
            break;
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Where the domain `name` was created: the position of the record that
/// made it, the start of the log for the default domain, and nothing for a
/// domain that does not exist.
///
/// # Errors
/// The view cannot be read.
pub async fn created_at(view: &dyn StateView, name: &str) -> Result<Option<Position>, StateError> {
    if name == DEFAULT_DOMAIN {
        return Ok(Some(Position::from(0u64)));
    }
    let Some(item_id) = node(view, name).await? else {
        return Ok(None);
    };
    let first = Version::from(std::num::NonZeroU64::MIN);
    Ok(structure::row(view, &item_id, &first)
        .await?
        .map(|row| row.position))
}
