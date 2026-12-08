//! The engram daemon.
//!
//! One process, bound to loopback, serving the MCP face from configuration:
//! a data root, a token table and body limits. Tenants come from the token
//! table, never from a request.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::{Arc, RwLock};

use engram_boundary::{Tokens, content::ContentState, content_router};
use engram_data::{Committer, KeywordIndex, LogStore, Projector, UuidIds, load};
use engram_index_tantivy::TantivyIndex;
use engram_kernel::{ActiveModel, History, Limits, Policy};
use engram_mcp::{EngramMcp, Runtime, TenantRuntime};
use engram_store_fs::{FileContent, FileLog, FileState};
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
    if std::env::args().nth(1).as_deref() == Some("rebuild-index") {
        return rebuild_index();
    }
    let data_root = std::env::var("ENGRAM_DATA_ROOT")
        .map_err(|_| "ENGRAM_DATA_ROOT must name the data directory".to_owned())?;
    let bind = std::env::var("ENGRAM_BIND").unwrap_or_else(|_| DEFAULT_BIND.to_owned());
    let tokens_json = std::env::var("ENGRAM_TOKENS")
        .map_err(|_| "ENGRAM_TOKENS must carry the token table".to_owned())?;
    let tokens = Tokens::from_json(&tokens_json)?;
    let media_bytes = env_u64("ENGRAM_MEDIA_BYTES", DEFAULT_MEDIA_BYTES)?;
    let range_bytes = env_u64("ENGRAM_RANGE_BYTES", DEFAULT_RANGE_BYTES)?;
    let model = ActiveModel {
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
    };

    // Bind first: `media_read` hands out absolute content URLs, so the
    // runtime must know the address it is actually reachable at.
    let listener = TcpListener::bind(&bind)
        .await
        .map_err(|error| format!("cannot bind {bind}: {error}"))?;
    let address = listener
        .local_addr()
        .map_err(|error| format!("cannot read the bound address: {error}"))?;
    let content_base = format!("http://{address}");

    let log = Arc::new(FileLog::new(&data_root));
    let states = Arc::new(FileState::new(&data_root));
    let content = Arc::new(FileContent::new(&data_root));
    let keyword_on = env_switch("ENGRAM_KEYWORD_INDEX")?.unwrap_or(true);
    let projector = keyword_on.then(|| {
        let index: Arc<dyn KeywordIndex> = Arc::new(TantivyIndex::new(&data_root));
        Arc::new(Projector::new(index))
    });
    let mut tenants = BTreeMap::new();
    for grant in tokens.grants() {
        let tenant = grant.tenant.clone();
        let tenant_id = tenant.to_string();
        if tenants.contains_key(&tenant_id) {
            continue;
        }
        let current = load(&tenant, log.as_ref(), states.as_ref())
            .map_err(|error| format!("cannot load tenant {tenant_id}: {error:?}"))?;
        let state = Arc::new(RwLock::new(current));
        let mut committer = Committer::new(
            Arc::<FileLog>::clone(&log),
            Arc::<FileState>::clone(&states),
            Arc::<FileContent>::clone(&content),
            model.clone(),
            Arc::clone(&state),
            Arc::new(UuidIds),
        );
        if let Some(projector) = &projector {
            committer.set_projector(Arc::clone(projector));
            // Startup catch-up: serve only after the side-band has folded the
            // whole log. A failure leaves it stale rather than blocking.
            let _ = projector.project(&tenant, log.as_ref(), &current_head(&state));
        }
        tenants.insert(
            tenant_id,
            Arc::new(TenantRuntime {
                committer,
                state,
                log: Arc::<FileLog>::clone(&log),
                projector: projector.clone(),
            }),
        );
    }
    let runtime = Arc::new(Runtime::new(tenants, content_base, range_bytes));
    let content_state = ContentState {
        tokens: tokens.clone(),
        content: Arc::<FileContent>::clone(&content),
        max_bytes: media_bytes,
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
            usize::try_from(media_bytes).unwrap_or(usize::MAX),
        ));
    println!("LISTENING {address}");
    axum::serve(listener, router)
        .await
        .map_err(|error| format!("the server stopped: {error}"))
}

fn current_head(state: &Arc<RwLock<engram_data::CurrentState>>) -> engram_contract::Position {
    match state.read() {
        Ok(state) => state.watermark.clone(),
        Err(_) => engram_contract::Position::from(0u64),
    }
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
fn rebuild_index() -> Result<(), String> {
    let data_root = std::env::var("ENGRAM_DATA_ROOT")
        .map_err(|_| "ENGRAM_DATA_ROOT must name the data directory".to_owned())?;
    let tokens_json = std::env::var("ENGRAM_TOKENS")
        .map_err(|_| "ENGRAM_TOKENS must carry the token table".to_owned())?;
    let tokens = Tokens::from_json(&tokens_json)?;
    let log = FileLog::new(&data_root);
    let index: Arc<dyn KeywordIndex> = Arc::new(TantivyIndex::new(&data_root));
    let projector = Projector::new(index);
    let mut seen = std::collections::BTreeSet::new();
    for grant in tokens.grants() {
        let tenant = grant.tenant.clone();
        if !seen.insert(tenant.to_string()) {
            continue;
        }
        let lock = log
            .write_lock(&tenant)
            .map_err(|error| format!("cannot take the writer lock for {tenant:?}: {error:?}"))?;
        projector
            .reset(&tenant)
            .map_err(|error| format!("cannot reset the index for {tenant:?}: {error:?}"))?;
        let head = log
            .head(&tenant)
            .map_err(|error| format!("cannot read the log head for {tenant:?}: {error:?}"))?;
        projector
            .project(&tenant, &log, &head)
            .map_err(|error| format!("cannot rebuild the index for {tenant:?}: {error:?}"))?;
        let mark = projector
            .mark(&tenant)
            .map_err(|error| format!("cannot read the mark for {tenant:?}: {error:?}"))?;
        let watermark = mark.map_or(0, |mark| mark.watermark.0);
        println!("{tenant:?} indexed through {watermark} of {}", head.0);
        drop(lock);
    }
    Ok(())
}
