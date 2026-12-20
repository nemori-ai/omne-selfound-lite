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

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use engram_boundary::identity::{
    DomainScope, GrantEntry, PrefixScope, ScopeEntry, TenantWord, TypeScope, VerbName, verb_named,
};
use engram_boundary::{Tokens, content::ContentState, content_router};
use engram_data::composition::Composition;
use engram_data::keyring::Keyring;
use engram_data::media::Media;
use engram_data::ports::{ContentStore, UploadLimits};
use engram_data::{Projector, Stores, UuidIds, Writer, WriterLimits, catch_up};
use engram_kernel::{ActiveModel, Limits};
use engram_mcp::{ContentFace, EngramMcp, Runtime, TenantRuntime};
use engramd::assemble::{self, Assembled};
use engramd::backup;
use engramd::commands::{self, FilesWork};
use engramd::export;
use engramd::home::{self, ProcessEnv, Startup};
use engramd::master::{self, Making};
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
        Some("rebuild-index") => return commands::rebuild_index(&startup).await,
        Some("import") => return commands::import(&startup).await,
        Some("rebuild-files") => return commands::files(&startup, FilesWork::Rebuild).await,
        Some("check-files") => return commands::files(&startup, FilesWork::Check).await,
        Some("records") => {
            return commands::records(&startup, &std::env::args().skip(2).collect::<Vec<_>>())
                .await;
        }
        Some("keys") => {
            return keys_command(&startup, &std::env::args().skip(2).collect::<Vec<_>>()).await;
        }
        Some("reclaim") => return commands::reclaim(&startup, writer_limits()?.lease).await,
        Some("backup") => {
            return backup::backup(&startup, &std::env::args().skip(2).collect::<Vec<_>>()).await;
        }
        Some("restore") => {
            let args = std::env::args().skip(2).collect::<Vec<_>>();
            return backup::restore(&startup, &args, writer_limits()?.lease).await;
        }
        Some("verify") => return backup::verify(&startup).await,
        Some("export") => {
            return export::export(&startup, &std::env::args().skip(2).collect::<Vec<_>>()).await;
        }
        Some("identity") => {
            return identity_command(&startup, &std::env::args().skip(2).collect::<Vec<_>>());
        }
        Some(other) => {
            return Err(format!(
                "unknown subcommand {other:?}; known: token, identity, rebuild-index, import, \
                 rebuild-files, check-files, records, keys, reclaim, backup, restore, verify, \
                 export"
            ));
        }
        None => {}
    }
    home::prepare(&startup).map_err(|error| error.to_string())?;
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let settings = Settings::from_env()?;
    serve(&startup, &tokens, &settings).await
}

/// Let an MCP request through only with a credential the identities know:
/// opening a session and listing the tools need one as much as a call does.
/// The refusal is a bare 401 that names the scheme and nothing else.
async fn authenticated(State(tokens): State<Tokens>, request: Request, next: Next) -> Response {
    match tokens.authenticate(request.headers()) {
        Ok(_) => next.run(request).await,
        Err(_) => (
            axum::http::StatusCode::UNAUTHORIZED,
            [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response(),
    }
}

/// `engramd identity issue|revoke|list`: change or show the identity file.
/// `issue` prints the new secret once on standard output.
fn identity_command(startup: &Startup, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("issue") => {
            let issue = parse_issue(&args[1..])?;
            let secret =
                home::issue_identity(&startup.tokens, issue).map_err(|error| error.to_string())?;
            println!("{secret}");
            Ok(())
        }
        Some("revoke") => match args.get(1) {
            Some(name) if args.len() == 2 => {
                home::revoke_identity(&startup.tokens, name).map_err(|error| error.to_string())
            }
            _ => Err("usage: engramd identity revoke <name>".to_owned()),
        },
        Some("list") => {
            for line in home::list_identities(&startup.tokens).map_err(|error| error.to_string())? {
                println!("{line}");
            }
            Ok(())
        }
        _ => Err(ISSUE_USAGE.to_owned()),
    }
}

const ISSUE_USAGE: &str = "usage: engramd identity issue --name <name> --tenant <tenant> \
     --principal <principal> --kind human|agent|service|operator [--group <group>]... \
     [--on-behalf-of <principal> [--on-behalf-of-group <group>]...] \
     [--grant <verb>@tenant | <verb>@<domain> | <verb>@<domain>:<prefix> | <verb>@<domain>#<type>]...; \
     engramd identity revoke <name>; engramd identity list";

fn parse_issue(args: &[String]) -> Result<home::Issue, String> {
    let mut issue = home::Issue::default();
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let value = rest
            .next()
            .ok_or_else(|| format!("{flag} needs a value; {ISSUE_USAGE}"))?
            .clone();
        match flag.as_str() {
            "--name" => issue.name = value,
            "--tenant" => issue.tenant = value,
            "--principal" => issue.principal = value,
            "--kind" => issue.kind = value,
            "--group" => issue.groups.push(value),
            "--on-behalf-of" => issue.on_behalf_of = Some(value),
            "--on-behalf-of-group" => issue.on_behalf_of_groups.push(value),
            "--grant" => issue.grants.push(parse_grant(&value)?),
            other => return Err(format!("unknown option {other:?}; {ISSUE_USAGE}")),
        }
    }
    if issue.name.is_empty()
        || issue.tenant.is_empty()
        || issue.principal.is_empty()
        || issue.kind.is_empty()
    {
        return Err(ISSUE_USAGE.to_owned());
    }
    Ok(issue)
}

/// `read@tenant`, `write@default`, `read@default:notes/`, `read@default#task`.
fn parse_grant(text: &str) -> Result<GrantEntry, String> {
    let (verb, scope) = text
        .split_once('@')
        .ok_or_else(|| format!("bad grant {text:?}; {ISSUE_USAGE}"))?;
    let verb = verb_named(verb).ok_or_else(|| {
        format!("unknown verb in {text:?}; known: read, write, define, erase, share")
    })?;
    let scope = if scope == "tenant" {
        ScopeEntry::Tenant(TenantWord::Tenant)
    } else if let Some((domain, prefix)) = scope.split_once(':') {
        ScopeEntry::Prefix(PrefixScope {
            domain: domain.to_owned(),
            prefix: prefix.to_owned(),
        })
    } else if let Some((domain, name)) = scope.split_once('#') {
        ScopeEntry::Type(TypeScope {
            domain: domain.to_owned(),
            r#type: name.to_owned(),
        })
    } else {
        ScopeEntry::Domain(DomainScope {
            domain: scope.to_owned(),
        })
    };
    Ok(GrantEntry {
        scope,
        verb: VerbName(verb),
    })
}

/// `engramd keys <action>`.
async fn keys_command(startup: &Startup, args: &[String]) -> Result<(), String> {
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(String::as_str) {
        Some("status") => commands::keys_status(startup).await,
        Some("rotate") => commands::keys_rotate(startup).await,
        Some("retire") => commands::keys_retire(startup, rest).await,
        Some("backup") => commands::keys_backup(startup, rest).await,
        Some("restore") => commands::keys_restore(startup, rest).await,
        _ => Err(
            "usage: engramd keys status | rotate | retire <master-key> | backup --out <file> | \
             restore --from <file>"
                .to_owned(),
        ),
    }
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
    /// How long a master key is used before a rotation is due.
    rotation_days: u64,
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
                policy: engram_kernel::policy::Policy::default(),
                covenant: engram_kernel::constraint::Covenant::default(),
            },
            // One PUT never carries more than an object may hold.
            media_put_bytes: env_u64("ENGRAM_MEDIA_PUT_BYTES", DEFAULT_MEDIA_PUT_BYTES)?
                .min(media_bytes),
            range_bytes: env_u64("ENGRAM_RANGE_BYTES", DEFAULT_RANGE_BYTES)?,
            rotation_days: rotation_days()?,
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
    let assembled = assemble::assemble(assemble::plan(&composition)?, &startup.data_root)?;
    let served: Vec<_> = tokens.tenants().into_iter().collect();
    let keyring = master::keyring(
        &ProcessEnv,
        &startup.data_root,
        &served,
        &assembled.keys,
        Making::MayMake,
    )
    .await?;
    let limits = settings.writer;
    // The content endpoint exists only when a backend holds the bytes.
    let content: Option<Arc<dyn ContentStore>> = assembled.blobs.as_ref().map(|blobs| {
        let media: Arc<dyn ContentStore> = Arc::new(Media::new(
            Arc::clone(blobs),
            Arc::clone(&keyring),
            Arc::clone(&assembled.states),
            settings.uploads,
        ));
        media
    });
    let tenants = tenants(
        &assembled,
        content.clone(),
        tokens,
        settings,
        limits,
        keyring,
    )
    .await?;
    let running: Vec<Arc<TenantRuntime>> = tenants.values().cloned().collect();
    let mut runtime = Runtime::new(tenants, assembled.plan.clone());
    runtime.range_limit = settings.range_bytes;
    runtime.group_limit = limits.group;
    runtime.rotation_days = settings.rotation_days;
    let content_routes = content.as_ref().map(|content| {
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
            states: Arc::clone(&assembled.states),
            log: Arc::clone(&assembled.log),
            max_bytes: settings.media_put_bytes,
        })
    });
    let runtime = Arc::new(runtime);
    let guard = tokens.clone();
    let tokens = tokens.clone();

    let service: StreamableHttpService<EngramMcp, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(EngramMcp::new(Arc::clone(&runtime), tokens.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let mut router = axum::Router::new()
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn_with_state(guard, authenticated));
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
        for tenant in tokens.tenants() {
            // An upload that could not be dropped now is met again at the
            // next pass.
            let _ = content
                .expire_uploads(&tenant, std::time::SystemTime::now())
                .await;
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
    content: Option<Arc<dyn ContentStore>>,
    tokens: &Tokens,
    settings: &Settings,
    limits: WriterLimits,
    keyring: Arc<Keyring>,
) -> Result<BTreeMap<String, Arc<TenantRuntime>>, String> {
    let projector = assembled
        .keyword
        .as_ref()
        .map(|index| Arc::new(Projector::new(Arc::clone(index))));
    let mut tenants = BTreeMap::new();
    for tenant in tokens.tenants() {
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
                content: content.clone(),
                projector: projector.clone(),
                keyring: Arc::clone(&keyring),
            },
            settings.model.clone(),
            Arc::new(UuidIds),
            limits,
        )
        .await
        .map_err(|error| format!("cannot load tenant {tenant_id}: {error}"))?;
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
        // A reclaim that never committed leaves its mark behind; one that
        // committed keeps the tenant under maintenance until it is run again.
        if writer.holds_lease() {
            engram_data::reclaim::settle_after_start(assembled.log.as_ref(), &tenant)
                .await
                .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?;
        }
        let marked = assembled
            .log
            .maintenance(&tenant)
            .await
            .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?
            .is_some();
        // Redo: bring the state up to the log before anything is served. A
        // tenant under maintenance is not served, and a reclaim that is to
        // finish brings its state up itself.
        let head = if marked {
            assembled
                .log
                .head(&tenant)
                .await
                .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?
        } else {
            let head = catch_up(
                &tenant,
                assembled.log.as_ref(),
                assembled.states.as_ref(),
                keyring.as_ref(),
            )
            .await
            .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?;
            assembled.settled(&tenant).await?;
            head
        };
        // Startup catch-up: serve only after the side-band has folded the
        // whole log. A failure leaves it stale rather than blocking. The
        // side-band is the writer's to advance; a process that is not the
        // writer reads what the writer built.
        if let Some(projector) = projector
            .as_ref()
            .filter(|_| writer.holds_lease() && !marked)
        {
            let _ = projector
                .project(&tenant, assembled.log.as_ref(), keyring.as_ref(), &head)
                .await;
        }
        tenants.insert(
            tenant_id,
            Arc::new(TenantRuntime {
                writer,
                states: Arc::clone(&assembled.states),
                log: Arc::clone(&assembled.log),
                keyring: Arc::clone(&keyring),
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

/// How many days a master key serves before a rotation is due: 30 unless
/// `ENGRAM_ROTATION_DAYS` says otherwise.
fn rotation_days() -> Result<u64, String> {
    let days = env_u64(
        "ENGRAM_ROTATION_DAYS",
        engram_data::describe::ROTATION_PERIOD_DAYS,
    )?;
    if days == 0 {
        return Err("ENGRAM_ROTATION_DAYS is 0; a rotation period is at least one day".to_owned());
    }
    Ok(days)
}

fn env_u64(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(raw) => raw
            .parse::<u64>()
            .map_err(|error| format!("{name} is not a byte count: {error}")),
        Err(_) => Ok(default),
    }
}
