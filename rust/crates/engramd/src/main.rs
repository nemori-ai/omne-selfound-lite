//! The engram daemon.
//!
//! One process, bound to loopback, serving the MCP face from configuration:
//! a data root, a token table and body limits. Tenants come from the token
//! table, never from a request. With no configuration at all it keeps both
//! under a home directory (see [`engramd::home`]); `engramd token` prints the
//! generated token, and nothing else ever does.
//!
//! Which backends it runs on is the deployment's composition (see
//! [`engramd::assemble`]). On a composition whose log and state other
//! processes can see, a second process serves the same tenants read-only
//! and takes a tenant over when its writer is gone; on any other, a tenant
//! one process is serving is not served by a second.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use engram_boundary::{Tokens, content::ContentState, content_router};
use engram_data::composition::Composition;
use engram_data::ports::{ContentStore, LogStore, UploadLimits};
use engram_data::{Projector, Stores, UuidIds, Writer, WriterLimits, catch_up};
use engram_kernel::{ActiveModel, History, Limits, Policy};
use engram_mcp::{ContentFace, EngramMcp, Runtime, TenantRuntime};
use engram_store_fs::FileLog;
use engramd::assemble::{self, Assembled};
use engramd::home::{self, ProcessEnv, Startup};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;

const DEFAULT_BIND: &str = "127.0.0.1:8787";
const DEFAULT_TEXT_BODY_BYTES: u64 = 1_048_576;
const DEFAULT_SOURCES_PER_ITEM: u64 = 1024;
/// The largest media object: 16 GiB.
const DEFAULT_MEDIA_BYTES: u64 = 17_179_869_184;
/// The largest media object one whole `PUT` carries: 64 MiB.
const DEFAULT_MEDIA_PUT_BYTES: u64 = 67_108_864;
const DEFAULT_RANGE_BYTES: u64 = 16_777_216;

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("engramd: {message}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let startup = home::resolve(&ProcessEnv).map_err(|error| error.to_string())?;
    match std::env::args().nth(1).as_deref() {
        Some("token") => return print_token(&startup),
        Some("rebuild-index") => return rebuild_index(&startup).await,
        Some("import") => return import(&startup).await,
        Some("rebuild-files") => return files(&startup, FilesWork::Rebuild).await,
        Some("check-files") => return files(&startup, FilesWork::Check).await,
        Some(other) => {
            return Err(format!(
                "unknown subcommand {other:?}; known: token, rebuild-index, import, \
                 rebuild-files, check-files"
            ));
        }
        None => {}
    }
    home::prepare(&startup).map_err(|error| error.to_string())?;
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let settings = Settings::from_env()?;
    serve(&startup, &tokens, &settings).await
}

/// Write the generated owner token to standard output: the one place a
/// secret is printed, so it can be piped into a host's settings.
fn print_token(startup: &Startup) -> Result<(), String> {
    let secret = home::owner_token(&startup.tokens).map_err(|error| error.to_string())?;
    println!("{secret}");
    Ok(())
}

/// What the environment sets beyond where data and tokens live.
struct Settings {
    bind: String,
    model: ActiveModel,
    /// The largest body of one whole `PUT` to the content endpoint.
    media_put_bytes: u64,
    range_bytes: u64,
    keyword_index: bool,
    writer: WriterLimits,
    uploads: UploadLimits,
}

impl Settings {
    fn from_env() -> Result<Self, String> {
        let media_bytes = env_u64("ENGRAM_MEDIA_BYTES", DEFAULT_MEDIA_BYTES)?;
        let defaults = UploadLimits::default();
        let part_bytes = env_u64("ENGRAM_PART_BYTES", defaults.part_bytes)?;
        if part_bytes == 0 {
            return Err("ENGRAM_PART_BYTES is 0; a part holds at least one byte".to_owned());
        }
        let upload_seconds = env_u64("ENGRAM_UPLOAD_SECONDS", defaults.kept_for.as_secs())?;
        Ok(Self {
            bind: std::env::var("ENGRAM_BIND").unwrap_or_else(|_| DEFAULT_BIND.to_owned()),
            model: ActiveModel {
                domain: "default".to_owned(),
                limits: Limits {
                    text_body_bytes: env_u64("ENGRAM_TEXT_BODY_BYTES", DEFAULT_TEXT_BODY_BYTES)?,
                    media_bytes,
                    sources_per_item: env_u64("ENGRAM_SOURCES_PER_ITEM", DEFAULT_SOURCES_PER_ITEM)?,
                },
                policy: Policy {
                    text_history: History::Versioned,
                    media_bytes_immutable: true,
                },
            },
            // One PUT never carries more than an object may hold.
            media_put_bytes: env_u64("ENGRAM_MEDIA_PUT_BYTES", DEFAULT_MEDIA_PUT_BYTES)?
                .min(media_bytes),
            range_bytes: env_u64("ENGRAM_RANGE_BYTES", DEFAULT_RANGE_BYTES)?,
            keyword_index: env_switch("ENGRAM_KEYWORD_INDEX")?.unwrap_or(true),
            writer: writer_limits()?,
            uploads: UploadLimits {
                part_bytes,
                total_bytes: media_bytes,
                kept_for: Duration::from_secs(upload_seconds),
            },
        })
    }
}

/// The writer's bounds, with the lease as long as the deployment says. The
/// renewal interval keeps its proportion to the lease, so a tenant whose
/// writer is gone is taken over within a lease and a third of one.
fn writer_limits() -> Result<WriterLimits, String> {
    let defaults = WriterLimits::default();
    let Ok(raw) = std::env::var("ENGRAM_LEASE_SECONDS") else {
        return Ok(defaults);
    };
    let seconds = raw
        .parse::<u32>()
        .ok()
        .filter(|seconds| *seconds > 0)
        .ok_or_else(|| {
            format!(
                "ENGRAM_LEASE_SECONDS is {raw:?}; it must be a whole number of seconds, 1 or more"
            )
        })?;
    let lease = Duration::from_secs(u64::from(seconds));
    Ok(WriterLimits {
        lease,
        renew: lease * 3 / 10,
        ..defaults
    })
}

async fn serve(startup: &Startup, tokens: &Tokens, settings: &Settings) -> Result<(), String> {
    let bind = &settings.bind;
    // Bind first: `media_read` hands out absolute content URLs, so the
    // runtime must know the address it is actually reachable at.
    let listener = TcpListener::bind(&bind)
        .await
        .map_err(|error| format!("cannot bind {bind}: {error}"))?;
    let address = listener
        .local_addr()
        .map_err(|error| format!("cannot read the bound address: {error}"))?;
    let content_base = format!("http://{address}");

    // The keyword switch is an input of the minimal composition only: a
    // composition that is given says for itself which side-bands it has.
    let minimal = if settings.keyword_index {
        Composition::minimal().with_keyword_index()
    } else {
        Composition::minimal()
    };
    let composition = assemble::load(&assemble::source(&ProcessEnv, startup), minimal)?;
    let assembled = assemble::assemble(
        assemble::plan(&composition)?,
        &startup.data_root,
        settings.uploads,
    )?;
    let limits = settings.writer;
    let tenants = tenants(&assembled, tokens, settings, limits).await?;
    let running: Vec<Arc<TenantRuntime>> = tenants.values().cloned().collect();
    let mut runtime = Runtime::new(tenants, assembled.plan.clone());
    runtime.range_limit = settings.range_bytes;
    runtime.group_limit = limits.group;
    // The content endpoint exists only when a backend holds the bytes.
    let content_routes = assembled.content.as_ref().map(|content| {
        runtime.content = Some(ContentFace {
            base: content_base.clone(),
            put_limit: settings.media_put_bytes,
            uploads: settings.uploads,
        });
        tokio::spawn(sweep_uploads(
            Arc::clone(content),
            tokens.clone(),
            settings.uploads.kept_for,
        ));
        content_router(ContentState {
            tokens: tokens.clone(),
            content: Arc::clone(content),
            max_bytes: settings.media_put_bytes,
        })
    });
    let runtime = Arc::new(runtime);
    let tokens = tokens.clone();

    let service: StreamableHttpService<EngramMcp, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(EngramMcp::new(Arc::clone(&runtime), tokens.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let mut router = axum::Router::new().nest_service("/mcp", service);
    if let Some(content_routes) = content_routes {
        router = router.merge(content_routes);
    }
    let largest_body = settings.media_put_bytes.max(settings.uploads.part_bytes);
    let router = router.layer(axum::extract::DefaultBodyLimit::max(
        usize::try_from(largest_body).unwrap_or(usize::MAX),
    ));
    // Two lines, never a secret: where it listens, and where its
    // configuration came from.
    println!("LISTENING {address}");
    println!("{}", startup.origin());
    tokio::select! {
        served = axum::serve(listener, router) => {
            served.map_err(|error| format!("the server stopped: {error}"))
        }
        () = asked_to_stop() => {
            // Give every tenant up before going, so the next process can
            // take over at once instead of waiting for a lease to run out.
            for tenant in &running {
                tenant.writer.shutdown().await;
            }
            Ok(())
        }
    }
}

/// Drop the uploads in parts that nobody has touched for longer than they
/// are kept: once now, for those a process before this one left, then a
/// few times within every such period, for as long as the process runs.
async fn sweep_uploads(content: Arc<dyn ContentStore>, tokens: Tokens, kept_for: Duration) {
    let pause = (kept_for / 4).clamp(Duration::from_secs(1), Duration::from_secs(3600));
    loop {
        let mut seen = std::collections::BTreeSet::new();
        for grant in tokens.grants() {
            if seen.insert(grant.tenant.to_string()) {
                // An upload that could not be dropped now is met again at
                // the next pass.
                let _ = content
                    .expire_uploads(&grant.tenant, std::time::SystemTime::now())
                    .await;
            }
        }
        tokio::time::sleep(pause).await;
    }
}

/// Resolves when the process is asked to stop: an interrupt or a terminate
/// signal.
async fn asked_to_stop() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).ok();
    let terminated = async {
        match terminate.as_mut() {
            Some(terminate) => {
                terminate.recv().await;
            }
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminated => {}
    }
}

/// One runtime per tenant the token table names, its state caught up with
/// its log and, when the plan has a keyword index, the index too, before
/// serving.
async fn tenants(
    assembled: &Assembled,
    tokens: &Tokens,
    settings: &Settings,
    limits: WriterLimits,
) -> Result<BTreeMap<String, Arc<TenantRuntime>>, String> {
    let projector = assembled
        .keyword
        .as_ref()
        .map(|index| Arc::new(Projector::new(Arc::clone(index))));
    let mut tenants = BTreeMap::new();
    for grant in tokens.grants() {
        let tenant = grant.tenant.clone();
        let tenant_id = tenant.to_string();
        if tenants.contains_key(&tenant_id) {
            continue;
        }
        // The writer first: taking the tenant's lease mends a log that was
        // left mid-append.
        let writer = Writer::start(
            tenant.clone(),
            Stores {
                log: Arc::clone(&assembled.log),
                states: Arc::clone(&assembled.states),
                content: assembled.content.clone(),
                projector: projector.clone(),
            },
            settings.model.clone(),
            Arc::new(UuidIds),
            limits,
        )
        .await
        .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?;
        // A tenant another process is writing can be served here only off
        // a log and a state that process's writes show up in.
        if !writer.holds_lease() && !assembled.plan.shared_across_processes() {
            return Err(format!(
                "tenant {tenant_id} is being served by another process, and this composition \
                 keeps its log on `{}` ({}) and its state on `{}` ({}), which one process \
                 serves at a time",
                assembled.plan.log.name,
                assembled.plan.log.kind(),
                assembled.plan.state.name,
                assembled.plan.state.kind(),
            ));
        }
        // Redo: bring the state up to the log before anything is served.
        let head = catch_up(&tenant, assembled.log.as_ref(), assembled.states.as_ref())
            .await
            .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?;
        assembled.settled(&tenant).await?;
        // Startup catch-up: serve only after the side-band has folded the
        // whole log. A failure leaves it stale rather than blocking. The
        // side-band is the writer's to advance; a process that is not the
        // writer reads what the writer built.
        if let Some(projector) = projector.as_ref().filter(|_| writer.holds_lease()) {
            let _ = projector
                .project(&tenant, assembled.log.as_ref(), &head)
                .await;
        }
        tenants.insert(
            tenant_id,
            Arc::new(TenantRuntime {
                writer,
                states: Arc::clone(&assembled.states),
                log: Arc::clone(&assembled.log),
                projector: projector.clone(),
            }),
        );
    }
    Ok(tenants)
}

/// An `on` or `off` variable; `None` when it is not set.
fn env_switch(name: &str) -> Result<Option<bool>, String> {
    match std::env::var(name) {
        Ok(raw) => match raw.as_str() {
            "on" => Ok(Some(true)),
            "off" => Ok(Some(false)),
            other => Err(format!("{name} is {other:?}; it must be on or off")),
        },
        Err(_) => Ok(None),
    }
}

fn env_u64(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(raw) => raw
            .parse::<u64>()
            .map_err(|error| format!("{name} is not a byte count: {error}")),
        Err(_) => Ok(default),
    }
}

/// Carry every tenant's log from the file backend at the data root into
/// the log this deployment's composition names, record for record. The
/// files are only read; what the composition's log already holds must be
/// the same records.
async fn import(startup: &Startup) -> Result<(), String> {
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
    for grant in tokens.grants() {
        let tenant = grant.tenant.clone();
        if !seen.insert(tenant.to_string()) {
            continue;
        }
        let copied = engramd::import::copy_log(&tenant, &from, assembled.log.as_ref()).await?;
        println!(
            "{tenant:?} imported {} records into `{}`; {} were there already",
            copied.copied, assembled.plan.log.name, copied.already
        );
    }
    Ok(())
}

/// What is asked of the copy of the texts kept as files.
#[derive(Clone, Copy)]
enum FilesWork {
    /// Remove it and fold it again from the log.
    Rebuild,
    /// Say how it differs from the log, and change nothing.
    Check,
}

/// Rebuild every tenant's copy of the texts as files, or check it against
/// the log. Either is asked for by name and runs with the tenant's lease,
/// so a process that is serving the tenant keeps it out.
async fn files(startup: &Startup, work: FilesWork) -> Result<(), String> {
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let composition = assemble::load(
        &assemble::source(&ProcessEnv, startup),
        Composition::minimal(),
    )?;
    let log = assemble::file_log(&assemble::plan(&composition)?, &startup.data_root)?;
    let mut seen = std::collections::BTreeSet::new();
    let mut differing = 0;
    for grant in tokens.grants() {
        let tenant = grant.tenant.clone();
        let name = tenant.to_string();
        if !seen.insert(name.clone()) {
            continue;
        }
        let lease = log
            .acquire(&tenant, "files", WriterLimits::default().lease)
            .await
            .map_err(|error| {
                format!("tenant {name} is being served; stop that process first ({error:?})")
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
async fn rebuild_index(startup: &Startup) -> Result<(), String> {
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
    for grant in tokens.grants() {
        let tenant = grant.tenant.clone();
        if !seen.insert(tenant.to_string()) {
            continue;
        }
        // The tenant's lease keeps a running daemon's writer out while the
        // index is rebuilt.
        let lease = log
            .acquire(&tenant, "rebuild-index", WriterLimits::default().lease)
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
