//! From a composition to the backends a process runs on.
//!
//! [`source`] says where the composition comes from and [`load`] reads it;
//! [`plan`] validates it against what the adapters of this program declare;
//! [`assemble`] opens exactly the backends the plan names. A composition
//! that is not valid, a file that is named and is not there, and a file
//! that does not parse each stop the process before it serves anything,
//! with the reason.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use engram_contract::TenantId;
use engram_data::composition::{
    BackendDeclaration, Capability, Composition, Plan, Planned, validate,
};
use engram_data::ports::{
    ContentStore, KeyStore, KeywordIndex, LogStore, StateStore, UploadLimits,
};
use engram_index_tantivy::TantivyIndex;
use engram_store_fs::{FileContent, FileKeys, FileLog, FileState};
use engram_store_sqlite::{Database, SqliteKeys, SqliteLog, SqliteState};

use crate::home::{Env, Startup};

/// The file a home directory may hold a composition in.
pub const COMPOSITION_FILE: &str = "composition.json";

/// The database file a SQLite backend uses when its entry names none.
const DATABASE_FILE: &str = "engram.db";

/// What the adapters built into this program declare.
pub fn adapters() -> [BackendDeclaration; 3] {
    [
        engram_store_fs::DECLARATION,
        engram_store_sqlite::DECLARATION,
        engram_index_tantivy::DECLARATION,
    ]
}

/// Where the composition comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// `ENGRAM_COMPOSITION` names the file. It must be there.
    Named(PathBuf),
    /// `<home>/composition.json`: used when present.
    Home(PathBuf),
    /// Nothing names one: the minimal composition.
    Minimal,
}

/// Where this deployment's composition comes from. Reads nothing but `env`.
pub fn source(env: &dyn Env, startup: &Startup) -> Source {
    if let Some(named) = env
        .var("ENGRAM_COMPOSITION")
        .filter(|value| !value.is_empty())
    {
        return Source::Named(PathBuf::from(named));
    }
    startup.home.as_ref().map_or(Source::Minimal, |home| {
        Source::Home(home.join(COMPOSITION_FILE))
    })
}

/// The composition `source` gives, or `otherwise` when it names none: the
/// minimal composition as this deployment's switches make it.
pub fn load(source: &Source, otherwise: Composition) -> Result<Composition, String> {
    let (path, required) = match source {
        Source::Named(path) => (path, true),
        Source::Home(path) => (path, false),
        Source::Minimal => return Ok(otherwise),
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {
            return Ok(otherwise);
        }
        Err(error) => {
            return Err(format!(
                "cannot read the composition {}: {error}",
                path.display()
            ));
        }
    };
    serde_json::from_str(&text)
        .map_err(|error| format!("the composition {} does not parse: {error}", path.display()))
}

/// The plan `composition` gives on this program's adapters, or the rule it
/// breaks.
pub fn plan(composition: &Composition) -> Result<Plan, String> {
    validate(composition, &adapters())
        .map_err(|invalid| format!("the composition is not valid: {invalid}"))
}

/// The backends a plan names, opened.
pub struct Assembled {
    pub plan: Plan,
    pub log: Arc<dyn LogStore>,
    pub states: Arc<dyn StateStore>,
    pub content: Option<Arc<dyn ContentStore>>,
    pub keyword: Option<Arc<dyn KeywordIndex>>,
    pub keys: Arc<dyn KeyStore>,
    /// The file backend's state, when it takes the state role.
    file_state: Option<Arc<FileState>>,
}

// The backends are trait objects with no Debug of their own.
impl std::fmt::Debug for Assembled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Assembled")
            .field("plan", &self.plan)
            .finish_non_exhaustive()
    }
}

/// Where a backend keeps its data: its entry's path, taken from the data
/// root when it is relative, or `default` under the data root.
fn place(planned: &Planned, data_root: &Path, default: &str) -> PathBuf {
    match &planned.path {
        Some(path) => data_root.join(path),
        None => data_root.join(default),
    }
}

/// Opens each SQLite backend of a plan once, however many roles it takes.
#[derive(Default)]
struct Databases {
    open: BTreeMap<String, Arc<Database>>,
}

impl Databases {
    fn of(&mut self, planned: &Planned, data_root: &Path) -> Result<Arc<Database>, String> {
        if let Some(database) = self.open.get(&planned.name) {
            return Ok(Arc::clone(database));
        }
        let file = place(planned, data_root, DATABASE_FILE);
        let database = Database::open(&file).map_err(|error| {
            format!("backend `{}` at {}: {error}", planned.name, file.display())
        })?;
        self.open
            .insert(planned.name.clone(), Arc::clone(&database));
        Ok(database)
    }
}

fn no_adapter(planned: &Planned, role: &str) -> String {
    format!(
        "backend `{}` of kind `{}` cannot be opened for the {role} role by this program",
        planned.name,
        planned.kind()
    )
}

/// The file backend's log of a plan, as itself: for the work only that
/// backend has, the copy of the texts it keeps as files. A plan whose log
/// is on another backend has no such copy, which is said by name.
pub fn file_log(plan: &Plan, data_root: &Path) -> Result<FileLog, String> {
    if plan.log.kind() != "file" {
        return Err(format!(
            "the composition keeps its log on `{}` ({}); the texts are kept as files only \
             where the file backend holds the log",
            plan.log.name,
            plan.log.kind()
        ));
    }
    Ok(FileLog::new(place(&plan.log, data_root, "")))
}

/// Open the backends `plan` names under `data_root`. `uploads` are the
/// bounds the content backend keeps on uploads in parts.
pub fn assemble(plan: Plan, data_root: &Path, uploads: UploadLimits) -> Result<Assembled, String> {
    let mut databases = Databases::default();
    let log: Arc<dyn LogStore> = match plan.log.kind() {
        "file" => Arc::new(FileLog::new(place(&plan.log, data_root, ""))),
        "sqlite" => Arc::new(SqliteLog::new(databases.of(&plan.log, data_root)?)),
        _ => return Err(no_adapter(&plan.log, "log")),
    };
    let mut file_state = None;
    let states: Arc<dyn StateStore> = match plan.state.kind() {
        "file" => {
            let state = Arc::new(FileState::new(place(&plan.state, data_root, "")));
            file_state = Some(Arc::clone(&state));
            state
        }
        "sqlite" => Arc::new(SqliteState::new(databases.of(&plan.state, data_root)?)),
        _ => return Err(no_adapter(&plan.state, "state")),
    };
    let content: Option<Arc<dyn ContentStore>> = match &plan.content {
        None => None,
        Some(planned) if planned.kind() == "file" => Some(Arc::new(FileContent::with_limits(
            place(planned, data_root, ""),
            uploads,
        ))),
        Some(planned) => return Err(no_adapter(planned, "content")),
    };
    let keys = key_store(&plan, data_root, &mut databases)?;
    let keyword: Option<Arc<dyn KeywordIndex>> = match plan.provider(Capability::KeywordSearch) {
        None => None,
        Some(planned) if planned.kind() == "tantivy" => {
            Some(Arc::new(TantivyIndex::new(place(planned, data_root, ""))))
        }
        Some(planned) => return Err(no_adapter(planned, "sideband")),
    };
    Ok(Assembled {
        plan,
        log,
        states,
        content,
        keyword,
        keys,
        file_state,
    })
}

/// The key role a plan names, opened alone: what a command that only looks
/// at keys needs.
/// The log role of a plan on its own, for a command that only reads it.
pub fn log_only(plan: &Plan, data_root: &Path) -> Result<Arc<dyn LogStore>, String> {
    match plan.log.kind() {
        "file" => Ok(Arc::new(FileLog::new(place(&plan.log, data_root, "")))),
        "sqlite" => Ok(Arc::new(SqliteLog::new(
            Databases::default().of(&plan.log, data_root)?,
        ))),
        _ => Err(no_adapter(&plan.log, "log")),
    }
}

pub fn keys_only(plan: &Plan, data_root: &Path) -> Result<Arc<dyn KeyStore>, String> {
    key_store(plan, data_root, &mut Databases::default())
}

fn key_store(
    plan: &Plan,
    data_root: &Path,
    databases: &mut Databases,
) -> Result<Arc<dyn KeyStore>, String> {
    match plan.keys.kind() {
        "file" => Ok(Arc::new(FileKeys::new(place(&plan.keys, data_root, "")))),
        "sqlite" => Ok(Arc::new(SqliteKeys::new(
            databases.of(&plan.keys, data_root)?,
        ))),
        _ => Err(no_adapter(&plan.keys, "keys")),
    }
}

impl Assembled {
    /// What a backend wants done once a tenant's state has caught up with
    /// its log and before it is served: the file backend leaves a
    /// checkpoint the next start can begin from.
    pub async fn settled(&self, tenant: &TenantId) -> Result<(), String> {
        if let Some(state) = &self.file_state {
            state
                .checkpoint(tenant)
                .await
                .map_err(|error| format!("cannot checkpoint tenant {tenant:?}: {error:?}"))?;
        }
        Ok(())
    }
}
