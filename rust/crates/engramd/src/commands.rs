//! The subcommands an operator runs by name, beside serving.
//!
//! Each works on the backends this deployment's composition names, reads
//! the same token table as the daemon for the tenants, and takes a tenant's
//! lease before it touches the tenant, so a process that is serving it
//! keeps the command out. Each prints one line per tenant.

use std::io::Write as _;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use engram_contract::Position;
use engram_data::cipher::ContentKey;
use engram_data::composition::Composition;
use engram_data::keyring::{self, Keyring, KeyringError};
use engram_data::ports::{AcquireError, KeyState, KeySubject, LogStore, MasterKeyId, WrappedKey};
use engram_data::seal::BlockingOpener;
use engram_data::{Projector, WriterLimits};
use engram_store_fs::{FileKeys, FileLog};

use crate::assemble;
use crate::home::{self, ProcessEnv, Startup};
use crate::import::lease_holder;
use crate::master::{self, AnyKeys, LocalMasterKeys, Making, MasterKeyStartError, hex, unhex};

/// Carry every tenant's log from the file backend at the data root into
/// the log this deployment's composition names, record for record. The
/// files are only read; what the composition's log already holds must be
/// the same records.
pub async fn import(startup: &Startup) -> Result<(), String> {
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let assembled = assemble::assemble(assemble::plan(&composition)?, &startup.data_root)?;
    if assembled.plan.log.kind() == "file" {
        return Err(format!(
            "the composition keeps its log on `{}`, a file backend: there is nothing to import \
             into; name the composition to import into with ENGRAM_COMPOSITION",
            assembled.plan.log.name
        ));
    }
    let from = FileLog::new(startup.data_root.clone());
    let keys_from = FileKeys::new(startup.data_root.clone());
    let mut seen = std::collections::BTreeSet::new();
    for tenant in tokens.tenants() {
        if !seen.insert(tenant.to_string()) {
            continue;
        }
        // The keys first: a record carried without its key could not be read.
        let keys = crate::import::copy_keys(&tenant, &keys_from, assembled.keys.as_ref()).await?;
        let copied = crate::import::copy_log(&tenant, &from, assembled.log.as_ref()).await?;
        println!(
            "{tenant:?} imported {} records into `{}`; {} were there already; {keys} keys \
             carried into `{}`",
            copied.copied, assembled.plan.log.name, copied.already, assembled.plan.keys.name
        );
    }
    Ok(())
}

/// `engramd reclaim`: replace each tenant's log prefix with a baseline that
/// keeps what the tenant's policies still promise. The service is stopped
/// first: the command takes each tenant's lease for `lease` and holds it
/// while it works. A reclaim that stopped part of the way is finished by
/// running the command again. The baseline is written in one atomic step,
/// so a tenant's whole kept log is held in memory while it is built.
pub async fn reclaim(startup: &Startup, lease: std::time::Duration) -> Result<(), String> {
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let assembled = assemble::assemble(assemble::plan(&composition)?, &startup.data_root)?;
    let keyring = operator_keyring(startup, &tokens, &assembled.plan).await?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let upload_grace = upload_grace_from_env()?;
    let mut seen = std::collections::BTreeSet::new();
    for tenant in tokens.tenants() {
        if !seen.insert(tenant.to_string()) {
            continue;
        }
        let held = match assembled
            .log
            .acquire(&tenant, &lease_holder("reclaim"), lease)
            .await
        {
            Ok(held) => held,
            Err(AcquireError::Held { .. }) => {
                return Err(format!(
                    "the service is running for {tenant:?}; stop it before reclaiming"
                ));
            }
            Err(error) => {
                return Err(format!("cannot take the lease for {tenant:?}: {error:?}"));
            }
        };
        let reclaim = engram_data::reclaim::Reclaim {
            tenant: &tenant,
            log: assembled.log.as_ref(),
            states: assembled.states.as_ref(),
            keyring: keyring.as_ref(),
            blobs: assembled.blobs.as_deref(),
            now,
            upload_grace,
        };
        let (outcome, held) =
            while_held(assembled.log.as_ref(), &tenant, held, lease, reclaim.run()).await;
        let _ = assembled.log.release(&tenant, &held).await;
        match outcome?.map_err(|error| format!("{tenant:?}: {error}"))? {
            engram_data::reclaim::Outcome::NothingToReclaim { head, swept } => println!(
                "{tenant:?} has nothing to reclaim; its log ends at position {}, {swept} \
                 unreferenced runs swept",
                head.0
            ),
            engram_data::reclaim::Outcome::Reclaimed {
                through,
                versions,
                records,
                swept,
            } => println!(
                "{tenant:?} reclaimed through position {}: {versions} versions removed, {records} \
                 records written again, {swept} unreferenced runs swept",
                through.0
            ),
            engram_data::reclaim::Outcome::Finished { through, swept } => println!(
                "{tenant:?} finished the reclaim through position {}: {swept} unreferenced runs \
                 swept",
                through.0
            ),
        }
    }
    Ok(())
}

/// How long an uncommitted upload stays untouched before reclaim sweeps it:
/// the same `ENGRAM_UPLOAD_SECONDS` the service uses for upload expiry.
fn upload_grace_from_env() -> Result<std::time::Duration, String> {
    let default = engram_data::ports::UploadLimits::default().kept_for;
    match std::env::var("ENGRAM_UPLOAD_SECONDS") {
        Ok(raw) => raw
            .trim()
            .parse::<u64>()
            .map(std::time::Duration::from_secs)
            .map_err(|error| format!("ENGRAM_UPLOAD_SECONDS is not a number of seconds: {error}")),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(format!("cannot read ENGRAM_UPLOAD_SECONDS: {error}")),
    }
}

/// Run `work` while keeping the tenant's lease: it is renewed at a third of
/// its length, so a long reclaim keeps every other writer out to its end.
/// A renewal that fails stops the work where it stands, as a crash would,
/// and says so; the lease as it last stood is given back either way.
pub(crate) async fn while_held<T>(
    log: &dyn LogStore,
    tenant: &engram_contract::TenantId,
    mut held: engram_data::ports::Lease,
    lease: std::time::Duration,
    work: impl std::future::Future<Output = T>,
) -> (Result<T, String>, engram_data::ports::Lease) {
    let every = (lease / 3).max(std::time::Duration::from_millis(10));
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            done = &mut work => return (Ok(done), held),
            () = tokio::time::sleep(every) => match log.renew(tenant, &held, lease).await {
                Ok(renewed) => held = renewed,
                Err(error) => {
                    return (
                        Err(format!(
                            "{tenant:?}: the lease was lost while the command ran, so it stopped: \
                             {error:?}; run it again"
                        )),
                        held,
                    );
                }
            },
        }
    }
}

/// The keyring an operator's command opens records with: the deployment's
/// key role and its master key file, which the command never makes.
pub(crate) async fn operator_keyring(
    startup: &Startup,
    tokens: &engram_boundary::Tokens,
    plan: &engram_data::composition::Plan,
) -> Result<Arc<Keyring>, String> {
    let keys = assemble::keys_only(plan, &startup.data_root)?;
    let tenants: Vec<_> = tokens.tenants().into_iter().collect();
    master::keyring(
        &ProcessEnv,
        &startup.data_root,
        &tenants,
        &keys,
        Making::Never,
    )
    .await
}

/// `engramd records [--tenant <tenant>] [--from <position>] [--to <position>]`:
/// every record of one tenant's log, opened, one JSON line each, shaped as
/// the log's own line: `format`, `position`, `operation_id` when there is
/// one, `checksum`, and `record` with its content in place. A part whose key
/// was destroyed reads `{"erased": <position>}` in each place it held. It
/// only reads, so it runs beside a serving process. Without `--tenant` the
/// one tenant there is is read; with several, one has to be named.
pub async fn records(startup: &Startup, args: &[String]) -> Result<(), String> {
    let asked = RecordsAsked::parse(args)?;
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let tenants: std::collections::BTreeSet<_> = tokens.tenants().into_iter().collect();
    let tenant = match asked.tenant {
        Some(named) => {
            let tenant = engram_contract::TenantId::try_from(named.as_str())
                .map_err(|error| format!("`{named}` is not a tenant id: {error}"))?;
            if !tenants.contains(&tenant) {
                return Err(format!("no identity serves tenant `{named}`"));
            }
            tenant
        }
        None if tenants.len() == 1 => tenants.into_iter().next().expect("one tenant"),
        None => {
            return Err(format!(
                "{} tenants are served here; name one with --tenant",
                tenants.len()
            ));
        }
    };
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let plan = assemble::plan(&composition)?;
    let log = assemble::log_only(&plan, &startup.data_root)?;
    let keyring = operator_keyring(startup, &tokens, &plan).await?;
    let head = log
        .head(&tenant)
        .await
        .map_err(|error| format!("cannot read the log head of {tenant:?}: {error:?}"))?
        .0;
    let last = asked.to.map_or(head, |to| to.min(head));
    let mut at = asked.from.max(1);
    let mut out = std::io::stdout().lock();
    while at <= last {
        let wanted = usize::try_from(last - at + 1)
            .unwrap_or(usize::MAX)
            .min(256);
        let page = log
            .read(&tenant, engram_contract::Position::from(at), wanted)
            .await
            .map_err(|error| format!("cannot read the log of {tenant:?} at {at}: {error:?}"))?;
        if page.is_empty() {
            break;
        }
        for sealed in &page {
            let line = sealed
                .opened_line(&tenant, &keyring)
                .await
                .map_err(|error| {
                    format!("record {} cannot be opened: {error}", sealed.position().0)
                })?;
            writeln!(out, "{line}").map_err(|error| error.to_string())?;
            at = sealed.position().0 + 1;
        }
    }
    Ok(())
}

/// What `engramd records` was asked for.
#[derive(Debug, Default)]
struct RecordsAsked {
    tenant: Option<String>,
    from: u64,
    to: Option<u64>,
}

impl RecordsAsked {
    const USAGE: &str =
        "usage: engramd records [--tenant <tenant>] [--from <position>] [--to <position>]";

    fn parse(args: &[String]) -> Result<Self, String> {
        let mut asked = Self::default();
        let mut rest = args.iter();
        while let Some(flag) = rest.next() {
            let value = rest.next().ok_or_else(|| Self::USAGE.to_owned())?;
            let position = || {
                value
                    .parse::<u64>()
                    .map_err(|_| format!("`{value}` is not a position; {}", Self::USAGE))
            };
            match flag.as_str() {
                "--tenant" => asked.tenant = Some(value.clone()),
                "--from" => asked.from = position()?,
                "--to" => asked.to = Some(position()?),
                _ => return Err(Self::USAGE.to_owned()),
            }
        }
        Ok(asked)
    }
}

/// What is asked of the copy of the texts kept as files.
#[derive(Clone, Copy, Debug)]
pub enum FilesWork {
    /// Remove it and fold it again from the log.
    Rebuild,
    /// Say how it differs from the log, and change nothing.
    Check,
}

/// Rebuild every tenant's copy of the texts as files, or check it against
/// the log. Either is asked for by name and runs with the tenant's lease,
/// so a process that is serving the tenant keeps it out.
pub async fn files(startup: &Startup, work: FilesWork) -> Result<(), String> {
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let plan = assemble::plan(&composition)?;
    let log = assemble::file_log(&plan, &startup.data_root)?;
    let keyring = operator_keyring(startup, &tokens, &plan).await?;
    log.open_records_with(Arc::new(BlockingOpener::new(keyring)));
    let mut seen = std::collections::BTreeSet::new();
    let mut differing = 0;
    for tenant in tokens.tenants() {
        let name = tenant.to_string();
        if !seen.insert(name.clone()) {
            continue;
        }
        let lease = log
            .acquire(
                &tenant,
                &lease_holder("files"),
                WriterLimits::default().lease,
            )
            .await
            .map_err(|error| match error {
                AcquireError::Held { .. } => {
                    format!("tenant {name} is being served; stop that process first")
                }
                // A log that cannot be opened is not a tenant in use.
                AcquireError::Log(error) => {
                    format!("cannot take the lease of tenant {name}: {error:?}")
                }
            })?;
        let done = files_of_one(&log, &tenant, &name, work).await;
        let released = log.release(&tenant, &lease).await;
        differing += done?;
        released.map_err(|error| format!("cannot release the lease for {name}: {error:?}"))?;
    }
    if differing > 0 {
        return Err(format!(
            "{differing} file(s) differ from the log; `engramd rebuild-files` puts the log's \
             text back"
        ));
    }
    Ok(())
}

/// Do `work` for one tenant and print what came of it. Gives how many
/// files differ from the log.
async fn files_of_one(
    log: &FileLog,
    tenant: &engram_contract::TenantId,
    name: &str,
    work: FilesWork,
) -> Result<usize, String> {
    let (differing, skipped) = match work {
        FilesWork::Rebuild => {
            let (through, skipped) = log
                .rebuild_files(tenant)
                .await
                .map_err(|error| format!("cannot rebuild the files of {name}: {error:?}"))?;
            println!("{name} files rebuilt through {}", through.0);
            (0, skipped)
        }
        FilesWork::Check => {
            let (drift, skipped) = log
                .check_files(tenant)
                .await
                .map_err(|error| format!("cannot check the files of {name}: {error:?}"))?;
            println!(
                "{name} files through {}: {} changed, {} missing, {} unexpected",
                drift.through,
                drift.changed.len(),
                drift.missing.len(),
                drift.unexpected.len()
            );
            for (what, paths) in [
                ("changed", &drift.changed),
                ("missing", &drift.missing),
                ("unexpected", &drift.unexpected),
            ] {
                for path in paths {
                    println!("  {what} {path}");
                }
            }
            let differing = drift.changed.len() + drift.missing.len() + drift.unexpected.len();
            (differing, skipped)
        }
    };
    for one in &skipped {
        println!("  skipped {}: {}", one.path, one.why);
    }
    Ok(differing)
}

/// Reset every tenant's keyword index and fold the log again. A running
/// daemon holds the index writer, so this fails by name rather than forcing
/// a second writer into the same directory.
pub async fn rebuild_index(startup: &Startup) -> Result<(), String> {
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    // The index this deployment's composition names, with the switch on:
    // rebuilding is asked for, whatever the switch says for serving.
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal().with_keyword_index(),
    )?;
    let assembled = assemble::assemble(assemble::plan(&composition)?, &startup.data_root)?;
    let Some(index) = assembled.keyword.clone() else {
        return Err("the composition has no keyword index to rebuild".to_owned());
    };
    let log = Arc::clone(&assembled.log);
    let keyring = operator_keyring(startup, &tokens, &assembled.plan).await?;
    let projector = Projector::new(index);
    let mut seen = std::collections::BTreeSet::new();
    for tenant in tokens.tenants() {
        if !seen.insert(tenant.to_string()) {
            continue;
        }
        // The tenant's lease keeps a running daemon's writer out while the
        // index is rebuilt.
        let lease = log
            .acquire(
                &tenant,
                &lease_holder("rebuild-index"),
                WriterLimits::default().lease,
            )
            .await
            .map_err(|error| format!("cannot take the writer lease for {tenant:?}: {error:?}"))?;
        projector
            .reset(&tenant)
            .await
            .map_err(|error| format!("cannot reset the index for {tenant:?}: {error:?}"))?;
        let head = log
            .head(&tenant)
            .await
            .map_err(|error| format!("cannot read the log head for {tenant:?}: {error:?}"))?;
        projector
            .project(&tenant, log.as_ref(), keyring.as_ref(), &head)
            .await
            .map_err(|error| format!("cannot rebuild the index for {tenant:?}: {error:?}"))?;
        let mark = projector
            .mark(&tenant)
            .await
            .map_err(|error| format!("cannot read the mark for {tenant:?}: {error:?}"))?;
        let watermark = mark.map_or(0, |mark| mark.watermark.0);
        println!("{tenant:?} indexed through {watermark} of {}", head.0);
        log.release(&tenant, &lease)
            .await
            .map_err(|error| format!("cannot release the lease for {tenant:?}: {error:?}"))?;
    }
    Ok(())
}

/// `engramd keys status`: where the master key file is, which master keys
/// it holds and which one is current, and for each tenant how many keys
/// each master key wraps and how many were destroyed. Only reads: no lease
/// is taken, no file is made, no key is shown. It runs while the daemon
/// serves.
pub async fn keys_status(startup: &Startup) -> Result<(), String> {
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let plan = assemble::plan(&composition)?;
    let keys = assemble::keys_only(&plan, &startup.data_root)?;
    let path =
        master::key_file(&ProcessEnv, &startup.data_root).map_err(|error| error.to_string())?;
    println!("key role: `{}` ({})", plan.keys.name, plan.keys.kind());
    match LocalMasterKeys::open(&path, AnyKeys::Some) {
        Ok(master) => {
            println!("master key file: {}", master.path().display());
            for held in master.listing() {
                let current = if held.id == master.current_id() {
                    "current"
                } else {
                    "earlier"
                };
                println!(
                    "master key {} {current}, made unix:{}",
                    held.id, held.created_unix
                );
            }
        }
        Err(MasterKeyStartError::Missing { path }) => {
            println!("master key file: {} is not there", path.display());
        }
        Err(other) => return Err(other.to_string()),
    }
    for tenant in served_tenants(startup)? {
        let census = keyring::census(keys.as_ref(), &tenant)
            .await
            .map_err(|error| error.to_string())?;
        let live: Vec<String> = census
            .under
            .iter()
            .map(|(master, count)| format!("{count} under {master}"))
            .collect();
        println!(
            "tenant {tenant:?}: live keys {}; destroyed {}",
            if live.is_empty() {
                "none".to_owned()
            } else {
                live.join(", ")
            },
            census.destroyed
        );
    }
    Ok(())
}

/// The tenants the token table names, without making a token file that is
/// not there.
fn served_tenants(
    startup: &Startup,
) -> Result<std::collections::BTreeSet<engram_contract::TenantId>, String> {
    if let home::TokenSource::File(path) = &startup.tokens
        && !path.exists()
    {
        return Ok(std::collections::BTreeSet::new());
    }
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    Ok(tokens.tenants())
}

/// What one key-role backup file holds. The rows are sealed under a key
/// made for the backup and wrapped by the current master key; the master
/// key itself is never in the file. Opening it takes that master.
const BACKUP_FORMAT: u32 = 1;
const BACKUP_BOUND: &[u8] = b"engram keys backup v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupFile {
    format: u32,
    master: String,
    under: String,
    key: String,
    nonce: String,
    sealed: String,
    digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupRow {
    tenant: String,
    subject: String,
    state: BackupState,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum BackupState {
    Live {
        key: String,
        under: String,
    },
    Destroyed {
        at: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        under: Option<String>,
    },
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "the signature `map_err` calls with an owned error"
)]
fn backup_unreadable(why: String) -> String {
    format!("BackupCorrupt: {why}")
}

/// `engramd keys rotate`: make a new master key current and rewrap every
/// live key not under it, one compared replace at a time. A run that stops
/// continues where it got to. The file key role takes one writer at a time,
/// so on that backend a running service is asked to stop first.
pub async fn keys_rotate(startup: &Startup) -> Result<(), String> {
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let plan = assemble::plan(&composition)?;
    let keys = assemble::keys_only(&plan, &startup.data_root)?;
    let path =
        master::key_file(&ProcessEnv, &startup.data_root).map_err(|error| error.to_string())?;
    let tenants: std::collections::BTreeSet<_> = tokens.tenants().into_iter().collect();
    if plan.keys.kind() == "file" {
        refuse_while_served(
            &plan,
            startup,
            &tenants,
            "keys-rotate",
            "rotating the master key on this backend",
        )
        .await?;
    }
    let master = LocalMasterKeys::open_or_absent(&path, AnyKeys::Some)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("there is no master key file at {}", path.display()))?;
    let mut pending = 0u64;
    for tenant in &tenants {
        let census = keyring::census(keys.as_ref(), tenant)
            .await
            .map_err(|error| error.to_string())?;
        pending += census
            .under
            .iter()
            .filter(|(under, _)| *under != master.current_id())
            .map(|(_, count)| count)
            .sum::<u64>();
    }
    if pending == 0 {
        let made = master.rotate().map_err(|error| error.to_string())?;
        println!(
            "master key {} is current, made unix:{}",
            made.id, made.created_unix
        );
    } else {
        let current = master.current_id();
        println!(
            "master key {current} is current; finishing a rotation an earlier run did not \
             complete ({pending} keys under an earlier master)"
        );
    }
    let keyring = Keyring::new(Arc::clone(&keys), Arc::new(master));
    for tenant in &tenants {
        let rewrapped = keyring
            .rewrap_all(tenant)
            .await
            .map_err(|error| format!("cannot rewrap the keys of {tenant:?}: {error:?}"))?;
        println!("{tenant:?}: {rewrapped} keys rewrapped");
    }
    Ok(())
}

/// Refuse by name when a service holds any of `tenants`' leases: what an
/// operator's command that must not run beside a writer checks first. The
/// lease is taken and given back at once.
async fn refuse_while_served(
    plan: &engram_data::composition::Plan,
    startup: &Startup,
    tenants: &std::collections::BTreeSet<engram_contract::TenantId>,
    holder: &str,
    doing: &str,
) -> Result<(), String> {
    let log = assemble::log_only(plan, &startup.data_root)?;
    for tenant in tenants {
        match log
            .acquire(tenant, &lease_holder(holder), WriterLimits::default().lease)
            .await
        {
            Ok(lease) => {
                let _ = log.release(tenant, &lease).await;
            }
            Err(AcquireError::Held { .. }) => {
                return Err(format!(
                    "the service is running for {tenant:?}; stop it before {doing}"
                ));
            }
            Err(error) => {
                return Err(format!("cannot take the lease for {tenant:?}: {error:?}"));
            }
        }
    }
    Ok(())
}

/// `engramd keys retire <master-key>`: take an earlier master key out of
/// the file. The current one cannot go, and one that still wraps live keys
/// cannot go: rotating first is what frees it. A running service may be
/// wrapping a key by it at this moment, so the service is stopped first.
pub async fn keys_retire(startup: &Startup, args: &[String]) -> Result<(), String> {
    let named = args
        .first()
        .ok_or_else(|| "usage: engramd keys retire <master-key>".to_owned())?;
    let id =
        MasterKeyId::new(named).ok_or_else(|| format!("`{named}` is not a master key name"))?;
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let plan = assemble::plan(&composition)?;
    let keys = assemble::keys_only(&plan, &startup.data_root)?;
    let path =
        master::key_file(&ProcessEnv, &startup.data_root).map_err(|error| error.to_string())?;
    let master = LocalMasterKeys::open_or_absent(&path, AnyKeys::Some)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("there is no master key file at {}", path.display()))?;
    if master.current_id() == id {
        return Err(format!(
            "KeyIsCurrent: {id} is the current master key; rotate to a new one first"
        ));
    }
    let tenants = served_tenants(startup)?;
    if tenants.is_empty() {
        return Err(
            "NoTenant: the token table is missing or names no tenant; refusing to inspect or \
             retire a master key"
                .to_owned(),
        );
    }
    refuse_while_served(
        &plan,
        startup,
        &tenants,
        "keys-retire",
        "destroying a master key",
    )
    .await?;
    let mut wrapped = 0u64;
    for tenant in tenants {
        let census = keyring::census(keys.as_ref(), &tenant)
            .await
            .map_err(|error| error.to_string())?;
        wrapped += census
            .under
            .iter()
            .filter(|(under, _)| under == &id)
            .map(|(_, count)| count)
            .sum::<u64>();
    }
    if wrapped > 0 {
        return Err(format!(
            "KeysStillWrapped: {wrapped} keys are still wrapped by {id}; rotate them first"
        ));
    }
    master.retire(&id).map_err(|error| match error {
        master::RetireError::Current => {
            format!("KeyIsCurrent: {id} is the current master key; rotate to a new one first")
        }
        master::RetireError::Unknown => format!("{id} is not in the master key file"),
        master::RetireError::Write(error) => error.to_string(),
    })?;
    println!("master key {id} is destroyed; erasures wrapped by it are now permanent");
    Ok(())
}

/// `engramd keys backup --out <file>`: every tenant's key role, sealed
/// under a key made for the backup and wrapped by the current master key.
/// Only reads the key role, so it runs beside a serving process.
pub async fn keys_backup(startup: &Startup, args: &[String]) -> Result<(), String> {
    let out = flag_value(args, "--out")
        .ok_or_else(|| "usage: engramd keys backup --out <file>".to_owned())?;
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let plan = assemble::plan(&composition)?;
    let keys = assemble::keys_only(&plan, &startup.data_root)?;
    let path =
        master::key_file(&ProcessEnv, &startup.data_root).map_err(|error| error.to_string())?;
    let master = LocalMasterKeys::open_or_absent(&path, AnyKeys::Some)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("there is no master key file at {}", path.display()))?;
    let current = master.current_id();
    let keyring = Keyring::new(Arc::clone(&keys), Arc::new(master));
    let tenants = served_tenants(startup)?;
    if tenants.is_empty() {
        return Err(
            "NoTenant: the token table is missing or names no tenant; nothing to back up"
                .to_owned(),
        );
    }
    let mut rows = Vec::new();
    for tenant in &tenants {
        keyring::each_key(keys.as_ref(), tenant, |subject, state| {
            let state = match state {
                KeyState::Live(key) => BackupState::Live {
                    key: hex(&key.bytes),
                    under: key.under.to_string(),
                },
                KeyState::Destroyed { at, under } => BackupState::Destroyed {
                    at: at.0,
                    under: under.as_ref().map(ToString::to_string),
                },
                KeyState::Absent => return,
            };
            rows.push(BackupRow {
                tenant: tenant.to_string(),
                subject: subject.name(),
                state,
            });
        })
        .await
        .map_err(|error| format!("cannot read the key role: {error:?}"))?;
    }
    let payload = serde_json::to_vec(&rows).map_err(|error| error.to_string())?;
    let digest = engram_data::record::sha256_hex(&payload);
    let fresh = ContentKey::generate();
    let wrapped = keyring
        .wrap_outside(&fresh)
        .await
        .map_err(|error| format!("cannot wrap the backup key: {error:?}"))?;
    let (nonce, sealed) = fresh.seal(&payload, BACKUP_BOUND);
    let file = BackupFile {
        format: BACKUP_FORMAT,
        master: current.to_string(),
        under: wrapped.under.to_string(),
        key: hex(&wrapped.bytes),
        nonce: hex(&nonce),
        sealed: hex(&sealed),
        digest,
    };
    let text = serde_json::to_vec_pretty(&file).map_err(|error| error.to_string())?;
    let out = std::path::PathBuf::from(out);
    if let Some(parent) = out.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot make {}: {error}", parent.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut handle = options
        .open(&out)
        .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
    handle
        .write_all(&text)
        .and_then(|()| handle.sync_all())
        .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
    println!(
        "{} keys of {} tenant(s) backed up to {} under master key {current}",
        rows.len(),
        tenants.len(),
        out.display(),
    );
    Ok(())
}

/// `engramd keys restore --from <file>`: put a backup into an empty key
/// role. The backup must be opened by the master key it was wrapped under;
/// a key file that no longer holds that master cannot open any of it.
pub async fn keys_restore(startup: &Startup, args: &[String]) -> Result<(), String> {
    let from = flag_value(args, "--from")
        .ok_or_else(|| "usage: engramd keys restore --from <file>".to_owned())?;
    let bytes = std::fs::read(&from).map_err(|error| format!("cannot read {from}: {error}"))?;
    let file: BackupFile = serde_json::from_slice(&bytes)
        .map_err(|error| backup_unreadable(format!("it does not parse: {error}")))?;
    if file.format != BACKUP_FORMAT {
        return Err(backup_unreadable(format!(
            "it is of format {}; this program reads format {BACKUP_FORMAT}",
            file.format
        )));
    }
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let plan = assemble::plan(&composition)?;
    let keys = assemble::keys_only(&plan, &startup.data_root)?;
    let path =
        master::key_file(&ProcessEnv, &startup.data_root).map_err(|error| error.to_string())?;
    let master = LocalMasterKeys::open_or_absent(&path, AnyKeys::Some)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("there is no master key file at {}", path.display()))?;
    let held_masters: std::collections::BTreeSet<String> = master
        .listing()
        .into_iter()
        .map(|held| held.id.to_string())
        .collect();
    let keyring = Keyring::new(Arc::clone(&keys), Arc::new(master));
    let rows = open_backup(&file, &keyring).await?;
    let mut tenants = std::collections::BTreeSet::new();
    for row in &rows {
        tenants.insert(
            engram_contract::TenantId::try_from(row.tenant.as_str())
                .map_err(|error| backup_unreadable(format!("a tenant name: {error}")))?,
        );
    }
    for tenant in &tenants {
        if keyring::holds_keys(keys.as_ref(), tenant)
            .await
            .map_err(|error| format!("cannot read the key role: {error:?}"))?
        {
            return Err(format!(
                "NotEmpty: the key role of {tenant:?} already holds keys; restore into an empty one"
            ));
        }
    }
    let mut planned: std::collections::BTreeMap<engram_contract::TenantId, Vec<PlannedRow>> =
        std::collections::BTreeMap::new();
    for row in plan_restore(&rows, &held_masters)? {
        planned.entry(row.tenant.clone()).or_default().push(row);
    }
    for tenant in &tenants {
        let Some(rows) = planned.remove(tenant) else {
            continue;
        };
        let live: Vec<(KeySubject, WrappedKey)> = rows
            .iter()
            .filter_map(|row| match &row.state {
                PlannedState::Live(wrapped) => Some((row.subject.clone(), wrapped.clone())),
                PlannedState::Destroyed { .. } => None,
            })
            .collect();
        if !live.is_empty() {
            keys.make(tenant, &live)
                .await
                .map_err(|error| format!("cannot put a key back: {error:?}"))?;
        }
        for row in &rows {
            if let PlannedState::Destroyed { at, under } = &row.state {
                keys.mark_destroyed(tenant, &row.subject, at.clone(), under.as_ref())
                    .await
                    .map_err(|error| format!("cannot put a mark back: {error:?}"))?;
            }
        }
    }
    println!("{} keys restored into the key role", rows.len());
    Ok(())
}

/// Open a backup under the key file's master key and read its rows.
async fn open_backup(file: &BackupFile, keyring: &Keyring) -> Result<Vec<BackupRow>, String> {
    let unavailable = |why: &str| {
        format!(
            "KeysUnavailable: the backup was wrapped under {}, which {why}; it cannot be opened \
             with this key file",
            file.under
        )
    };
    let under = MasterKeyId::new(&file.under)
        .ok_or_else(|| backup_unreadable("its master name is not one".to_owned()))?;
    let wrapped = WrappedKey {
        bytes: unhex(&file.key)
            .ok_or_else(|| backup_unreadable("its key is not hex".to_owned()))?,
        under,
    };
    let fresh = keyring
        .unwrap_outside(&wrapped)
        .await
        .map_err(|error| match error {
            KeyringError::MasterMissing(_) => unavailable("the key file no longer holds"),
            _ => unavailable("does not open the backup's key"),
        })?;
    let nonce: [u8; 12] = unhex(&file.nonce)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| backup_unreadable("its nonce is not twelve bytes".to_owned()))?;
    let sealed =
        unhex(&file.sealed).ok_or_else(|| backup_unreadable("its body is not hex".to_owned()))?;
    let payload = fresh
        .open(&nonce, &sealed, BACKUP_BOUND)
        .map_err(|_| backup_unreadable("its body does not open under its key".to_owned()))?;
    if engram_data::record::sha256_hex(&payload) != file.digest {
        return Err(backup_unreadable("its digest does not match".to_owned()));
    }
    serde_json::from_slice(&payload)
        .map_err(|error| backup_unreadable(format!("its rows do not parse: {error}")))
}

/// One row of a backup after validating every row before any is written.
#[derive(Debug)]
struct PlannedRow {
    tenant: engram_contract::TenantId,
    subject: KeySubject,
    state: PlannedState,
}

#[derive(Debug)]
enum PlannedState {
    Live(WrappedKey),
    Destroyed {
        at: Position,
        under: Option<MasterKeyId>,
    },
}

/// Check every row of a backup before any key is written: names, a wrapped
/// key of the right size under a master this key file holds, no subject
/// named twice.
fn plan_restore(
    rows: &[BackupRow],
    held_masters: &std::collections::BTreeSet<String>,
) -> Result<Vec<PlannedRow>, String> {
    let mut planned = Vec::with_capacity(rows.len());
    let mut named = std::collections::BTreeSet::new();
    for row in rows {
        let tenant = engram_contract::TenantId::try_from(row.tenant.as_str())
            .map_err(|error| backup_unreadable(format!("a tenant name: {error}")))?;
        let subject = KeySubject::from_name(&row.subject)
            .ok_or_else(|| backup_unreadable(format!("`{}` is not a key subject", row.subject)))?;
        if !named.insert((row.tenant.clone(), row.subject.clone())) {
            return Err(backup_unreadable(format!(
                "the backup names `{}` twice",
                row.subject
            )));
        }
        let state = match &row.state {
            BackupState::Live { key, under } => {
                let under = MasterKeyId::new(under)
                    .ok_or_else(|| backup_unreadable("a row names no master key".to_owned()))?;
                if !held_masters.contains(under.as_str()) {
                    return Err(backup_unreadable(format!(
                        "a row names the master key `{under}`, which this key file does not hold"
                    )));
                }
                let bytes = unhex(key)
                    .ok_or_else(|| backup_unreadable("a row's key is not hex".to_owned()))?;
                if bytes.len() != engram_data::cipher::WRAPPED_BYTES {
                    return Err(backup_unreadable(format!(
                        "a row's key is {} bytes, not {}",
                        bytes.len(),
                        engram_data::cipher::WRAPPED_BYTES
                    )));
                }
                PlannedState::Live(WrappedKey { bytes, under })
            }
            BackupState::Destroyed { at, under } => {
                let under = under
                    .as_deref()
                    .map(|name| {
                        MasterKeyId::new(name).ok_or_else(|| {
                            backup_unreadable("a row names no master key".to_owned())
                        })
                    })
                    .transpose()?;
                PlannedState::Destroyed {
                    at: Position::from(*at),
                    under,
                }
            }
        };
        planned.push(PlannedRow {
            tenant,
            subject,
            state,
        });
    }
    Ok(planned)
}

/// The value after `flag` in `args`, when the flag is there.
pub(crate) fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let at = args.iter().position(|arg| arg == flag)?;
    args.get(at + 1).cloned()
}

#[cfg(test)]
mod restore_tests {
    use super::{BackupRow, BackupState, plan_restore};
    use std::collections::BTreeSet;

    fn held() -> BTreeSet<String> {
        BTreeSet::from(["mk-a".to_owned()])
    }

    fn live(tenant: &str, subject: &str, key: &str, under: &str) -> BackupRow {
        BackupRow {
            tenant: tenant.to_owned(),
            subject: subject.to_owned(),
            state: BackupState::Live {
                key: key.to_owned(),
                under: under.to_owned(),
            },
        }
    }

    #[test]
    fn a_key_of_the_wrong_length_is_refused_before_any_write() {
        let rows = [live("t", "item:i1", &"ab".repeat(8), "mk-a")];
        let refused = plan_restore(&rows, &held()).unwrap_err();
        assert!(refused.contains("not 40"), "{refused}");
    }

    #[test]
    fn a_key_under_a_master_the_file_does_not_hold_is_refused() {
        let rows = [live("t", "item:i1", &"ab".repeat(40), "mk-gone")];
        let refused = plan_restore(&rows, &held()).unwrap_err();
        assert!(refused.contains("mk-gone"), "{refused}");
    }

    #[test]
    fn the_same_subject_twice_is_refused() {
        let ok = "ab".repeat(40);
        let rows = [
            live("t", "item:i1", &ok, "mk-a"),
            live("t", "item:i1", &ok, "mk-a"),
        ];
        let refused = plan_restore(&rows, &held()).unwrap_err();
        assert!(refused.contains("twice"), "{refused}");
    }

    #[test]
    fn a_live_row_and_a_destroyed_row_are_planned() {
        let rows = [
            live("t", "item:i1", &"ab".repeat(40), "mk-a"),
            BackupRow {
                tenant: "t".to_owned(),
                subject: "item:i2".to_owned(),
                state: BackupState::Destroyed {
                    at: 7,
                    under: Some("mk-old".to_owned()),
                },
            },
        ];
        let planned = plan_restore(&rows, &held()).unwrap();
        assert_eq!(planned.len(), 2);
    }
}

#[cfg(test)]
mod lease_tests {
    use std::time::Duration;

    use engram_contract::TenantId;
    use engram_data::ports::{AcquireError, LogStore};
    use engram_store_sqlite::{Database, SqliteLog};

    use super::while_held;

    const LEASE: Duration = Duration::from_millis(300);

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a runtime")
    }

    /// The SQLite log keeps a lease as a row with its time, so a second
    /// handle in the same process sees it run out as another process would.
    fn log(dir: &tempfile::TempDir) -> SqliteLog {
        SqliteLog::new(Database::open(dir.path().join("engram.db")).expect("a database"))
    }

    #[test]
    fn work_longer_than_the_lease_keeps_every_other_writer_out() {
        let dir = tempfile::tempdir().expect("a directory");
        let tenant = TenantId::try_from("tenant-a").expect("a tenant id");
        runtime().block_on(async {
            let mine = log(&dir);
            let other = log(&dir);
            let held = mine
                .acquire(&tenant, "reclaim", LEASE)
                .await
                .expect("the lease");
            let tries = async {
                let mut kept_out = 0;
                for _ in 0..12 {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    match other.acquire(&tenant, "service", LEASE).await {
                        Err(AcquireError::Held { .. }) => kept_out += 1,
                        taken => return Err(format!("another writer got in: {taken:?}")),
                    }
                }
                Ok(kept_out)
            };
            let (outcome, held) = while_held(&mine, &tenant, held, LEASE, tries).await;
            assert_eq!(outcome.expect("the lease was kept"), Ok(12));
            mine.release(&tenant, &held).await.expect("given back");
        });
    }

    #[test]
    fn a_lease_taken_over_stops_the_work_and_says_so() {
        let dir = tempfile::tempdir().expect("a directory");
        let tenant = TenantId::try_from("tenant-a").expect("a tenant id");
        runtime().block_on(async {
            let mine = log(&dir);
            let held = mine
                .acquire(&tenant, "reclaim", Duration::from_millis(30))
                .await
                .expect("the lease");
            tokio::time::sleep(Duration::from_millis(60)).await;
            log(&dir)
                .acquire(&tenant, "service", Duration::from_secs(60))
                .await
                .expect("the lapsed lease is taken over");
            let work = tokio::time::sleep(Duration::from_secs(5));
            let (outcome, _) = while_held(&mine, &tenant, held, LEASE, work).await;
            let said = outcome.expect_err("the work stops");
            assert!(said.contains("the lease was lost"), "{said}");
        });
    }
}
