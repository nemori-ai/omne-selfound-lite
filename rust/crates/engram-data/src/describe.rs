//! What the store offers a caller now: the answer `describe` serves.
//!
//! It carries nothing that was stored. The caller, the limits, the service
//! and the tool list are handed in by the face; what is read from the store
//! is the position and, for keyword search, the answer of the same
//! [`readiness`] a keyword search is admitted by, so what this says and what
//! a search does cannot disagree. Who serves each way of reading is read
//! from the plan the process was assembled from, and from nowhere else.

use engram_contract::{
    AccessPath, AccessPathName, AccessPathStatus, BackendInfo, CallerInfo, CompositionInfo,
    CopyStatus, CopyStatusRole, DescribeResult, ErasureInfo, KeyStatus, Position, ServiceInfo,
    ServiceLimits, TenantId, ToolSummary,
};

use crate::composition::{Capability, Plan, Planned};
use crate::keys;
use crate::ports::LogStore;
use crate::project::{Projector, Readiness, readiness};
use crate::read::{ReadError, Source, not_reached};
use crate::state;

/// How long a master key serves before a rotation is due, in days, when
/// the deployment names no period of its own.
pub const ROTATION_PERIOD_DAYS: u64 = 30;

/// What the description says about reaching its tools. A session whose host
/// loads tools on demand can hold some of them only; this is said where it
/// looks when one is missing.
pub const TOOLS_NOTE: &str = "Every tool listed here is served now. If your host loads tools on \
demand and one of them is not loaded in your session, look it up by its bare name with your tool \
search; that search reaches every tool listed here.";

/// The access paths, in the contract's order.
const ACCESS_PATHS: [AccessPathName; 18] = [
    AccessPathName::ByPath,
    AccessPathName::ByVersion,
    AccessPathName::History,
    AccessPathName::ByPrefix,
    AccessPathName::LiteralSearch,
    AccessPathName::KeywordSearch,
    AccessPathName::SemanticSearch,
    AccessPathName::Lineage,
    AccessPathName::MediaRange,
    AccessPathName::ByKey,
    AccessPathName::ByType,
    AccessPathName::Adjacency,
    AccessPathName::Types,
    AccessPathName::Changes,
    AccessPathName::RangeLocation,
    AccessPathName::Grants,
    AccessPathName::Domains,
    AccessPathName::Model,
];

/// What the running service assembled, as the face knows it.
#[derive(Clone, Copy)]
pub struct Wiring<'a> {
    pub service: &'a ServiceInfo,
    pub limits: &'a ServiceLimits,
    /// The composition the process was assembled from.
    pub plan: &'a Plan,
    /// The keyword index, when the plan has a provider for it.
    pub keyword: Option<&'a Projector>,
    /// The log, whose backend may keep a copy of the texts as files and say
    /// how far that copy has been folded.
    pub log: &'a dyn LogStore,
    /// Where the key hierarchy stands, as the face reads it from the
    /// deployment's master keys and key role.
    pub keys: &'a KeyStatus,
    /// The base URL `media_read` hands out, when a content endpoint is served.
    pub content_base: Option<&'a str>,
    /// Whether this process is the tenant's writer now.
    pub writer: bool,
}

// The log is a trait object with no Debug of its own.
impl std::fmt::Debug for Wiring<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wiring")
            .field("service", &self.service)
            .field("limits", &self.limits)
            .field("plan", &self.plan)
            .field("keyword", &self.keyword.is_some())
            .field("content_base", &self.content_base)
            .field("writer", &self.writer)
            .finish_non_exhaustive()
    }
}

fn backend(planned: &Planned) -> BackendInfo {
    BackendInfo {
        name: planned.name.clone(),
        kind: planned.kind().to_owned(),
    }
}

/// The plan as the description gives it.
fn composition(plan: &Plan) -> CompositionInfo {
    CompositionInfo {
        log: backend(&plan.log),
        state: backend(&plan.state),
        content: plan.content.as_ref().map(backend),
        sidebands: plan.sidebands.iter().map(backend).collect(),
        keys: backend(&plan.keys),
    }
}

/// Describe the store to `caller` from `source`.
///
pub async fn describe(
    source: &Source<'_>,
    caller: &CallerInfo,
    wiring: &Wiring<'_>,
    tools: &[ToolSummary],
    at_least: Option<&Position>,
) -> Result<DescribeResult, ReadError> {
    let position = source.view.watermark();
    if let Some(requested) = not_reached(&position, at_least) {
        return Ok(DescribeResult::NotCaughtUp {
            requested,
            watermark: position,
        });
    }
    let mut access_paths = Vec::with_capacity(ACCESS_PATHS.len());
    for name in ACCESS_PATHS {
        access_paths.push(access_path(name, wiring, &position, source.tenant).await);
    }
    let erasure = erasure(source, wiring, &position).await?;
    let earliest = Position::from(
        state::earliest(source.view)
            .await?
            .map_or(1, |through| through.0 + 1),
    );
    Ok(DescribeResult::Served {
        service: wiring.service.clone(),
        caller: caller.clone(),
        position,
        tools: tools.to_vec(),
        tools_note: TOOLS_NOTE.to_owned(),
        limits: wiring.limits.clone(),
        access_paths,
        composition: composition(wiring.plan),
        writer: wiring.writer,
        erasure,
        keys: wiring.keys.clone(),
        earliest,
    })
}

/// The position of the tenant's last committed erasure, as the state the
/// read is answered from says, or `None` when none was committed.
///
/// # Errors
/// [`ReadError`] with `maintenance` when the state cannot be read or the
/// position does not decode: a report never takes that for "no erasure".
pub async fn last_erasure(source: &Source<'_>) -> Result<Option<Position>, ReadError> {
    match source.view.get(&keys::last_erasure()).await? {
        Some(bytes) => Ok(Some(state::decode::<Position>("erasure", &bytes)?)),
        None => Ok(None),
    }
}

/// Where the last erasure stands on each copy. The last erasure is read from
/// current state, the one place it is written; each copy reports its own
/// watermark and whether it has reached that position. A copy that cannot
/// say is not counted as done.
async fn erasure(
    source: &Source<'_>,
    wiring: &Wiring<'_>,
    position: &Position,
) -> Result<ErasureInfo, ReadError> {
    let last = last_erasure(source).await?;
    let done = |reached: Option<&Position>| match &last {
        None => true,
        Some(erased) => reached.is_some_and(|at| at.0 >= erased.0),
    };
    let mut copies = vec![CopyStatus {
        role: CopyStatusRole::State,
        name: wiring.plan.state.name.clone(),
        watermark: Some(position.clone()),
        done: done(Some(position)),
    }];
    if let Some(projector) = wiring.keyword {
        let name = wiring.plan.provider(Capability::KeywordSearch).map_or_else(
            || projector.index().analysis(),
            |provider| provider.name.clone(),
        );
        // The copy is clean of the erasure when it has both indexed every
        // record up to it and cleared its own files through it.
        let (watermark, reached) = match projector.mark(source.tenant).await {
            Ok(Some(mark)) => {
                let reached = Position::from(mark.watermark.0.min(mark.purged.0));
                (Some(mark.watermark), Some(reached))
            }
            _ => (None, None),
        };
        copies.push(CopyStatus {
            role: CopyStatusRole::Sideband,
            name,
            watermark,
            done: done(reached.as_ref()),
        });
    }
    match wiring.log.copy_watermark(source.tenant).await {
        Ok(Some(at)) => copies.push(CopyStatus {
            role: CopyStatusRole::Mirror,
            name: wiring.plan.log.name.clone(),
            watermark: Some(at.clone()),
            done: done(Some(&at)),
        }),
        // The backend keeps no copy of the texts: there is nothing to catch
        // up, and nothing was left behind.
        Ok(None) => {}
        Err(_) => copies.push(CopyStatus {
            role: CopyStatusRole::Mirror,
            name: wiring.plan.log.name.clone(),
            watermark: None,
            done: done(None),
        }),
    }
    if let Some(content) = &wiring.plan.content {
        // What the content role answers is decided by current state: it
        // names no run for a digest once the state stops naming it.
        copies.push(CopyStatus {
            role: CopyStatusRole::Content,
            name: content.name.clone(),
            watermark: Some(position.clone()),
            done: done(Some(position)),
        });
    }
    Ok(ErasureInfo { last, copies })
}

/// One row of totalization table seven, with the backend that serves it.
async fn access_path(
    name: AccessPathName,
    wiring: &Wiring<'_>,
    head: &Position,
    tenant: &TenantId,
) -> AccessPath {
    let plan = wiring.plan;
    match name {
        // Read from current state.
        AccessPathName::ByPath
        | AccessPathName::History
        | AccessPathName::ByPrefix
        | AccessPathName::LiteralSearch
        | AccessPathName::Lineage
        | AccessPathName::ByKey
        | AccessPathName::ByType
        | AccessPathName::Adjacency
        | AccessPathName::Types
        | AccessPathName::RangeLocation
        | AccessPathName::Grants
        | AccessPathName::Domains
        | AccessPathName::Model => served_by(&plan.state, answered(name, AccessPathStatus::Ready)),
        // The value of a past version is in the log, and so is the order
        // things changed in.
        AccessPathName::ByVersion | AccessPathName::Changes => {
            served_by(&plan.log, answered(name, AccessPathStatus::Ready))
        }
        AccessPathName::MediaRange => match (&plan.content, wiring.content_base) {
            (Some(content), Some(_)) => served_by(content, answered(name, AccessPathStatus::Ready)),
            (None, _) => noted(
                name,
                AccessPathStatus::Unsupported,
                "this deployment has no content role",
            ),
            (Some(_), None) => noted(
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
        AccessPathName::KeywordSearch => {
            match (plan.provider(Capability::KeywordSearch), wiring.keyword) {
                (Some(provider), Some(projector)) => {
                    served_by(provider, keyword(projector, head, tenant).await)
                }
                _ => noted(
                    name,
                    AccessPathStatus::Unsupported,
                    "no keyword index provider is installed; literal search is available",
                ),
            }
        }
    }
}

/// `path`, served by `provider`.
fn served_by(provider: &Planned, path: AccessPath) -> AccessPath {
    AccessPath {
        provider: Some(provider.name.clone()),
        ..path
    }
}

/// The keyword row: the admission decision a keyword search would get now.
async fn keyword(projector: &Projector, head: &Position, tenant: &TenantId) -> AccessPath {
    let name = AccessPathName::KeywordSearch;
    let degraded = |detail: String| noted(name, AccessPathStatus::Degraded, &detail);
    match readiness(projector, head, tenant).await {
        Ok(Readiness::Ready) => answered(name, AccessPathStatus::Ready),
        Ok(Readiness::Stale) => match projector.mark(tenant).await {
            Ok(mark) => AccessPath {
                watermark: Some(mark.map_or_else(|| Position::from(0u64), |mark| mark.watermark)),
                head: Some(head.clone()),
                ..answered(name, AccessPathStatus::Stale)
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
        provider: None,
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
