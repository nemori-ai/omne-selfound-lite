//! The subcommands an operator runs by name, beside serving.
//!
//! Each works on the backends this deployment's composition names, reads
//! the same token table as the daemon for the tenants, and takes a tenant's
//! lease before it touches the tenant, so a process that is serving it
//! keeps the command out. Each prints one line per tenant.

use std::sync::Arc;

use engram_data::composition::Composition;
use engram_data::keyring;
use engram_data::ports::{AcquireError, LogStore, MasterKeys as _, UploadLimits};
use engram_data::{Projector, WriterLimits};
use engram_store_fs::FileLog;

use crate::assemble;
use crate::home::{self, ProcessEnv, Startup};
use crate::import::lease_holder;
use crate::master::{self, AnyKeys, LocalMasterKeys, MasterKeyStartError};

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
    let assembled = assemble::assemble(
        assemble::plan(&composition)?,
        &startup.data_root,
        UploadLimits::default(),
    )?;
    if assembled.plan.log.kind() == "file" {
        return Err(format!(
            "the composition keeps its log on `{}`, a file backend: there is nothing to import \
             into; name the composition to import into with ENGRAM_COMPOSITION",
            assembled.plan.log.name
        ));
    }
    let from = FileLog::new(startup.data_root.clone());
    let mut seen = std::collections::BTreeSet::new();
    for tenant in tokens.tenants() {
        if !seen.insert(tenant.to_string()) {
            continue;
        }
        let copied = crate::import::copy_log(&tenant, &from, assembled.log.as_ref()).await?;
        println!(
            "{tenant:?} imported {} records into `{}`; {} were there already",
            copied.copied, assembled.plan.log.name, copied.already
        );
    }
    Ok(())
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
    let log = assemble::file_log(&assemble::plan(&composition)?, &startup.data_root)?;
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
    let assembled = assemble::assemble(
        assemble::plan(&composition)?,
        &startup.data_root,
        UploadLimits::default(),
    )?;
    let Some(index) = assembled.keyword.clone() else {
        return Err("the composition has no keyword index to rebuild".to_owned());
    };
    let log = Arc::clone(&assembled.log);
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
            .project(&tenant, log.as_ref(), &head)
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
            for held in master.held() {
                let current = if held.id == master.current() {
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
