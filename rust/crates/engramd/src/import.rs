//! Moving a tenant's log from one backend into another, record for record.
//!
//! An import carries the records as they are: the same bytes at the same
//! positions. It never rewrites a history. What the target already holds
//! must be the records the source holds at those positions, so an import
//! that is run again, or that was stopped half way, goes on from what is
//! there; a target that holds anything else is refused and left as it was.
//! The source is only read.
//!
//! Records of format 5 are sealed under keys the source's key role keeps,
//! so the keys go with them, first: wrapped as they are, and destroyed
//! keys as their marks. Neither takes a master key; a target that holds
//! another key under the same name is refused by name.

use std::time::Duration;

use engram_contract::{Position, TenantId};
use engram_data::ports::{AcquireError, KeyState, KeyStore, KeySubject};
use engram_data::{LogStore, SealedRecord};

/// How many records are read and written at a time.
const PAGE: usize = 256;

/// How long the import's lease on the target lasts; it is renewed with
/// every page.
const LEASE: Duration = Duration::from_secs(30);

/// The name one run of an operator command takes a tenant's lease under.
/// It is this run's alone: a lease is handed back to whoever asks under
/// its holder's name, so two runs under one name would both hold it.
pub fn lease_holder(command: &str) -> String {
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!("{command}-{}-{started}", std::process::id())
}

/// What an import did for one tenant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copied {
    /// Records the target already held, the same as the source's.
    pub already: u64,
    /// Records this import carried over.
    pub copied: u64,
}

/// Bring `to` up to `from` for one tenant.
///
/// Takes the tenant's lease on the target for as long as it runs, so a
/// process that is serving the tenant keeps the import out, and the import
/// keeps a writer out.
pub async fn copy_log(
    tenant: &TenantId,
    from: &dyn LogStore,
    to: &dyn LogStore,
) -> Result<Copied, String> {
    let lease = to
        .acquire(tenant, &lease_holder("import"), LEASE)
        .await
        .map_err(|error| match error {
            AcquireError::Held { .. } => format!(
                "tenant {tenant:?} is being written by another process; stop it before importing"
            ),
            AcquireError::Log(error) => {
                format!("cannot take the target's lease for {tenant:?}: {error:?}")
            }
        })?;
    let copied = carry(tenant, from, to, &lease).await;
    let released = to.release(tenant, &lease).await;
    let copied = copied?;
    released.map_err(|error| format!("cannot give the target's lease up: {error:?}"))?;
    Ok(copied)
}

async fn carry(
    tenant: &TenantId,
    from: &dyn LogStore,
    to: &dyn LogStore,
    lease: &engram_data::ports::Lease,
) -> Result<Copied, String> {
    let read = |what: &'static str| move |error| format!("cannot read the {what} log: {error:?}");
    let source_head = from.head(tenant).await.map_err(read("source"))?.0;
    let already = to.head(tenant).await.map_err(read("target"))?.0;
    if already > source_head {
        return Err(format!(
            "the target log of {tenant:?} is ahead of the source ({already} records against \
             {source_head}): it has been written to since, and is left as it is"
        ));
    }
    let mut lease = lease.clone();
    let mut at = 0;
    while at < source_head {
        let page = from
            .read(tenant, Position::from(at + 1), PAGE)
            .await
            .map_err(read("source"))?;
        if page.is_empty() {
            return Err(format!(
                "the source log of {tenant:?} ends at position {at}, before its head {source_head}"
            ));
        }
        checked(tenant, &page, at)?;
        let last = at + u64::try_from(page.len()).unwrap_or(u64::MAX);
        // The part of the page the target already holds must be the same.
        let held = usize::try_from(already.saturating_sub(at))
            .unwrap_or(usize::MAX)
            .min(page.len());
        if held > 0 {
            let there = to
                .read(tenant, Position::from(at + 1), held)
                .await
                .map_err(read("target"))?;
            same(tenant, &page[..held], &there, at)?;
        }
        if held < page.len() {
            let after = at + u64::try_from(held).unwrap_or(u64::MAX);
            to.append(tenant, &lease, Position::from(after), &page[held..])
                .await
                .map_err(|error| {
                    format!("cannot write {tenant:?} after position {after}: {error:?}")
                })?;
        }
        lease = to
            .renew(tenant, &lease, LEASE)
            .await
            .map_err(|error| format!("lost the target's lease for {tenant:?}: {error:?}"))?;
        at = last;
    }
    Ok(Copied {
        already,
        copied: source_head - already,
    })
}

/// Carry every key of the tenant from `from` into `to`, as it is. Gives how
/// many keys and marks the target did not hold before.
///
/// # Errors
/// A key role that cannot be read or written, or a target that holds
/// another key, or a live key where the source has a mark, under the same
/// name.
pub async fn copy_keys(
    tenant: &TenantId,
    from: &dyn KeyStore,
    to: &dyn KeyStore,
) -> Result<u64, String> {
    let mut after: Option<KeySubject> = None;
    let mut carried = 0;
    loop {
        let page = from
            .scan(tenant, after.as_ref(), PAGE)
            .await
            .map_err(|error| format!("cannot read the source keys of {tenant:?}: {error}"))?;
        let Some((last, _)) = page.last() else {
            return Ok(carried);
        };
        after = Some(last.clone());
        for (subject, state) in page {
            let there = to
                .get(tenant, &subject)
                .await
                .map_err(|error| format!("cannot read the target keys of {tenant:?}: {error}"))?;
            let name = subject.name();
            let differs = || {
                format!(
                    "the target holds another key of {tenant:?} under `{name}`; nothing more was                      imported"
                )
            };
            match (state, there) {
                (KeyState::Live(key), KeyState::Absent) => {
                    to.make(tenant, &[(subject, key)])
                        .await
                        .map_err(|error| format!("cannot write the key `{name}`: {error}"))?;
                    carried += 1;
                }
                (KeyState::Destroyed { at, under }, KeyState::Absent | KeyState::Live(_)) => {
                    to.mark_destroyed(tenant, &subject, at, under.as_ref())
                        .await
                        .map_err(|error| format!("cannot write the mark `{name}`: {error}"))?;
                    carried += 1;
                }
                (KeyState::Live(key), KeyState::Live(held)) if key == held => {}
                (KeyState::Destroyed { at, .. }, KeyState::Destroyed { at: held, .. })
                    if at.0 == held.0 => {}
                (KeyState::Absent, _) => {}
                _ => return Err(differs()),
            }
        }
    }
}

/// Every record of a page passes the checks a key is not needed for and
/// sits at the position that follows the one before it. Bytes nobody
/// vouches for are not carried.
fn checked(tenant: &TenantId, page: &[SealedRecord], after: u64) -> Result<(), String> {
    for (record, position) in page.iter().zip(after + 1..) {
        if record.position().0 != position {
            return Err(format!(
                "the source log of {tenant:?} has the record of position {} at position \
                 {position}; nothing from there on was imported",
                record.position().0
            ));
        }
        record.check().map_err(|error| {
            format!(
                "the source record of {tenant:?} at position {position} is damaged ({error}); \
                 nothing from there on was imported"
            )
        })?;
    }
    Ok(())
}

/// What the target holds is what the source holds, record for record. A
/// record the target should hold and does not give back counts as another.
fn same(
    tenant: &TenantId,
    source: &[SealedRecord],
    target: &[SealedRecord],
    after: u64,
) -> Result<(), String> {
    let theirs = target
        .iter()
        .map(|record| Some(record.bytes()))
        .chain(std::iter::repeat(None));
    for ((ours, theirs), position) in source.iter().zip(theirs).zip(after + 1..) {
        if theirs != Some(ours.bytes()) {
            return Err(format!(
                "the target log of {tenant:?} holds another record at position {position}: it \
                 is another history, and is left as it is"
            ));
        }
    }
    Ok(())
}
