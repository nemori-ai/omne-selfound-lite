//! What the store offers a caller now: the answer `describe` serves.
//!
//! It carries nothing that was stored. The caller, the limits, the service
//! and the tool list are handed in by the face; what is read from the store
//! is the position and, for keyword search, the answer of the same
//! [`readiness`] a keyword search is admitted by, so what this says and what
//! a search does cannot disagree.

use engram_contract::{
    AccessPath, AccessPathName, AccessPathStatus, CallerInfo, DescribeResult, ErrorCode, Position,
    ServiceInfo, ServiceLimits, TenantId, ToolSummary,
};

use crate::current::CurrentState;
use crate::project::{Projector, Readiness, readiness};
use crate::read::{ReadError, Source, not_reached};

/// What the description says about reaching its tools. A session whose host
/// loads tools on demand can hold some of them only; this is said where it
/// looks when one is missing.
pub const TOOLS_NOTE: &str = "Every tool listed here is served now. If your host loads tools on \
demand and one of them is not loaded in your session, look it up by its bare name with your tool \
search; that search reaches every tool listed here.";

/// The nine access paths, in the contract's order.
const ACCESS_PATHS: [AccessPathName; 9] = [
    AccessPathName::ByPath,
    AccessPathName::ByVersion,
    AccessPathName::History,
    AccessPathName::ByPrefix,
    AccessPathName::LiteralSearch,
    AccessPathName::KeywordSearch,
    AccessPathName::SemanticSearch,
    AccessPathName::Lineage,
    AccessPathName::MediaRange,
];

/// What the running service assembled, as the face knows it.
#[derive(Clone, Copy, Debug)]
pub struct Wiring<'a> {
    pub service: &'a ServiceInfo,
    pub limits: &'a ServiceLimits,
    /// The keyword index, when a provider is installed.
    pub keyword: Option<&'a Projector>,
    /// The base URL `media_read` hands out, when a content endpoint is served.
    pub content_base: Option<&'a str>,
}

/// Describe the store to `caller` from `source`.
///
/// # Errors
/// `maintenance` when the current state cannot be read: the description
/// fails whole rather than listing every path as broken.
pub fn describe(
    source: &Source<'_>,
    caller: &CallerInfo,
    wiring: &Wiring<'_>,
    tools: &[ToolSummary],
    at_least: Option<&Position>,
) -> Result<DescribeResult, ReadError> {
    let state = source.state.read().map_err(|_| {
        ReadError::new(ErrorCode::Maintenance, "the current state lock is poisoned")
    })?;
    let position = state.watermark.clone();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(DescribeResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let access_paths = ACCESS_PATHS
        .iter()
        .map(|&name| access_path(name, wiring, &state, source.tenant))
        .collect();
    Ok(DescribeResult::Served {
        service: wiring.service.clone(),
        caller: caller.clone(),
        position,
        tools: tools.to_vec(),
        tools_note: TOOLS_NOTE.to_owned(),
        limits: wiring.limits.clone(),
        access_paths,
    })
}

/// One row of totalization table seven.
fn access_path(
    name: AccessPathName,
    wiring: &Wiring<'_>,
    state: &CurrentState,
    tenant: &TenantId,
) -> AccessPath {
    match name {
        AccessPathName::ByPath
        | AccessPathName::ByVersion
        | AccessPathName::History
        | AccessPathName::ByPrefix
        | AccessPathName::LiteralSearch
        | AccessPathName::Lineage => answered(name, AccessPathStatus::Ready),
        AccessPathName::MediaRange => match wiring.content_base {
            Some(_) => answered(name, AccessPathStatus::Ready),
            None => noted(
                name,
                AccessPathStatus::Unsupported,
                "no content endpoint is served",
            ),
        },
        AccessPathName::SemanticSearch => noted(
            name,
            AccessPathStatus::Unsupported,
            "no semantic index provider is installed",
        ),
        AccessPathName::KeywordSearch => match wiring.keyword {
            None => noted(
                name,
                AccessPathStatus::Unsupported,
                "no keyword index provider is installed; literal search is available",
            ),
            Some(projector) => keyword(projector, state, tenant),
        },
    }
}

/// The keyword row: the admission decision a keyword search would get now.
fn keyword(projector: &Projector, state: &CurrentState, tenant: &TenantId) -> AccessPath {
    let name = AccessPathName::KeywordSearch;
    let degraded = |detail: String| noted(name, AccessPathStatus::Degraded, &detail);
    match readiness(projector, state, tenant) {
        Ok(Readiness::Ready) => answered(name, AccessPathStatus::Ready),
        Ok(Readiness::Stale) => match projector.mark(tenant) {
            Ok(mark) => AccessPath {
                name,
                status: AccessPathStatus::Stale,
                watermark: Some(mark.map_or_else(|| Position::from(0u64), |mark| mark.watermark)),
                head: Some(state.watermark.clone()),
                note: None,
            },
            Err(error) => degraded(format!("the keyword index mark is unreadable: {error:?}")),
        },
        Err(error) => degraded(format!("{error:?}")),
    }
}

fn answered(name: AccessPathName, status: AccessPathStatus) -> AccessPath {
    AccessPath {
        name,
        status,
        watermark: None,
        head: None,
        note: None,
    }
}

fn noted(name: AccessPathName, status: AccessPathStatus, note: &str) -> AccessPath {
    AccessPath {
        note: Some(note.to_owned()),
        ..answered(name, status)
    }
}
