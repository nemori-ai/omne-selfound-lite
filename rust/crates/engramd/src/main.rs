//! The engram daemon.
//!
//! One process, bound to loopback, serving the MCP face from configuration:
//! a data root, a token table and body limits. Tenants come from the token
//! table, never from a request. With no configuration at all it keeps both
//! under a home directory (see [`engramd::home`]); `engramd token` prints the
//! generated token, and nothing else ever does.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use engram_boundary::{Tokens, content::ContentState, content_router};
use engram_data::{
    KeywordIndex, LogStore, Projector, Stores, UuidIds, Writer, WriterLimits, catch_up,
};
use engram_index_tantivy::TantivyIndex;
use engram_kernel::{ActiveModel, History, Limits, Policy};
use engram_mcp::{EngramMcp, Runtime, TenantRuntime};
use engram_store_fs::{FileContent, FileLog, FileState};
use engramd::home::{self, ProcessEnv, Startup};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;

const DEFAULT_BIND: &str = "127.0.0.1:8787";
const DEFAULT_TEXT_BODY_BYTES: u64 = 1_048_576;
const DEFAULT_SOURCES_PER_ITEM: u64 = 1024;
const DEFAULT_MEDIA_BYTES: u64 = 67_108_864;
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
        Some(other) => {
            return Err(format!(
                "unknown subcommand {other:?}; known: token, rebuild-index"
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
    media_bytes: u64,
    range_bytes: u64,
    keyword_index: bool,
}

impl Settings {
    fn from_env() -> Result<Self, String> {
        let media_bytes = env_u64("ENGRAM_MEDIA_BYTES", DEFAULT_MEDIA_BYTES)?;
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
            media_bytes,
            range_bytes: env_u64("ENGRAM_RANGE_BYTES", DEFAULT_RANGE_BYTES)?,
            keyword_index: env_switch("ENGRAM_KEYWORD_INDEX")?.unwrap_or(true),
        })
    }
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

    let data_root = &startup.data_root;
    let content = Arc::new(FileContent::new(data_root));
    let tenants = tenants(data_root, tokens, settings, &content).await?;
    let runtime = Arc::new(Runtime::new(tenants, content_base, settings.range_bytes));
    let content_state = ContentState {
        tokens: tokens.clone(),
        content: Arc::<FileContent>::clone(&content),
        max_bytes: settings.media_bytes,
    };
    let tokens = tokens.clone();

    let service: StreamableHttpService<EngramMcp, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(EngramMcp::new(Arc::clone(&runtime), tokens.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let router = axum::Router::new()
        .nest_service("/mcp", service)
        .merge(content_router(content_state))
        .layer(axum::extract::DefaultBodyLimit::max(
            usize::try_from(settings.media_bytes).unwrap_or(usize::MAX),
        ));
    // Two lines, never a secret: where it listens, and where its
    // configuration came from.
    println!("LISTENING {address}");
    println!("{}", startup.origin());
    axum::serve(listener, router)
        .await
        .map_err(|error| format!("the server stopped: {error}"))
}

/// One runtime per tenant the token table names, its state caught up with
/// its log and, with the keyword index on, the index too, before serving.
async fn tenants(
    data_root: &Path,
    tokens: &Tokens,
    settings: &Settings,
    content: &Arc<FileContent>,
) -> Result<BTreeMap<String, Arc<TenantRuntime>>, String> {
    let log = Arc::new(FileLog::new(data_root));
    let states = Arc::new(FileState::new(data_root));
    let projector = settings.keyword_index.then(|| {
        let index: Arc<dyn KeywordIndex> = Arc::new(TantivyIndex::new(data_root));
        Arc::new(Projector::new(index))
    });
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
                log: Arc::<FileLog>::clone(&log),
                states: Arc::<FileState>::clone(&states),
                content: Arc::<FileContent>::clone(content),
                projector: projector.clone(),
            },
            settings.model.clone(),
            Arc::new(UuidIds),
            WriterLimits::default(),
        )
        .await
        .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?;
        // Redo: bring the state up to the log, then leave a checkpoint the
        // next start can begin from, before anything is served.
        let head = catch_up(&tenant, log.as_ref(), states.as_ref())
            .await
            .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?;
        states
            .checkpoint(&tenant)
            .await
            .map_err(|error| format!("cannot checkpoint tenant {tenant_id}: {error:?}"))?;
        if let Some(projector) = &projector {
            // Startup catch-up: serve only after the side-band has folded the
            // whole log. A failure leaves it stale rather than blocking.
            let _ = projector.project(&tenant, log.as_ref(), &head).await;
        }
        tenants.insert(
            tenant_id,
            Arc::new(TenantRuntime {
                writer,
                states: Arc::<FileState>::clone(&states),
                log: Arc::<FileLog>::clone(&log),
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

/// Reset every tenant's keyword index and fold the log again. A running
/// daemon holds the index writer, so this fails by name rather than forcing
/// a second writer into the same directory.
async fn rebuild_index(startup: &Startup) -> Result<(), String> {
    let tokens = home::load_tokens(&startup.tokens).map_err(|error| error.to_string())?;
    let data_root = &startup.data_root;
    let log = FileLog::new(data_root);
    let index: Arc<dyn KeywordIndex> = Arc::new(TantivyIndex::new(data_root));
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
            .project(&tenant, &log, &head)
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
