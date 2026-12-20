//! Where the daemon keeps its data and its token table when nothing says.
//!
//! [`resolve`] reads variables through [`Env`] and returns a value; it touches
//! no file. [`prepare`], [`load_tokens`] and [`owner_token`] carry the side
//! effects. An explicit deployment (both `ENGRAM_DATA_ROOT` and
//! `ENGRAM_TOKENS`) never reads or creates a home directory, and a generated
//! secret leaves its file only through [`owner_token`].

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use engram_boundary::Tokens;
use engram_boundary::identity::{
    GrantEntry, IdentityEntry, IdentityTable, KindName, Represented, ScopeEntry, TenantWord,
    VerbName, kind_named,
};
use engram_data::{IdSource, UuidIds};

const TOKENS_FILE: &str = "tokens.json";
const DATA_DIR: &str = "data";
const OWNER_TENANT: &str = "default";
const OWNER_SUBJECT: &str = "owner";
const PRIVATE_DIR: u32 = 0o700;
const PRIVATE_FILE: u32 = 0o600;

/// How long an uncommitted upload stays untouched before expiry or a
/// reclaim sweep drops it: reads `ENGRAM_UPLOAD_SECONDS` through one parser
/// shared by the daemon and `engramd reclaim`.
///
/// # Errors
/// `ENGRAM_UPLOAD_SECONDS` is present and is not a non-negative integer.
pub fn upload_grace(env: &dyn Env) -> Result<std::time::Duration, String> {
    let default = engram_data::ports::UploadLimits::default().kept_for;
    let Some(raw) = env.var("ENGRAM_UPLOAD_SECONDS") else {
        return Ok(default);
    };
    let text = raw
        .to_str()
        .ok_or_else(|| "ENGRAM_UPLOAD_SECONDS is not valid UTF-8".to_owned())?;
    text.trim()
        .parse::<u64>()
        .map(std::time::Duration::from_secs)
        .map_err(|error| format!("ENGRAM_UPLOAD_SECONDS is not a number of seconds: {error}"))
}

/// Read-only access to configuration variables, as the raw values a process
/// environment holds: a path need not be UTF-8.
pub trait Env {
    fn var(&self, name: &str) -> Option<OsString>;
}

/// The process environment.
#[derive(Debug, Default)]
pub struct ProcessEnv;

impl Env for ProcessEnv {
    fn var(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }
}

impl Env for BTreeMap<String, String> {
    fn var(&self, name: &str) -> Option<OsString> {
        self.get(name).map(OsString::from)
    }
}

/// Where the token table comes from.
#[derive(Clone, PartialEq, Eq)]
pub enum TokenSource {
    /// `ENGRAM_TOKENS`, the table itself. No file is read or written.
    Inline(String),
    /// `<home>/tokens.json`: used when present, generated when absent.
    File(PathBuf),
}

// The inline table holds bearer tokens, so the rendering gives its size only.
impl fmt::Debug for TokenSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inline(table) => write!(f, "Inline({} bytes)", table.len()),
            Self::File(path) => f.debug_tuple("File").field(path).finish(),
        }
    }
}

/// The resolved startup configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Startup {
    pub data_root: PathBuf,
    pub tokens: TokenSource,
    /// `None` when the environment configures everything.
    pub home: Option<PathBuf>,
}

impl Startup {
    /// One line saying where the configuration came from; never a secret.
    pub fn origin(&self) -> String {
        match &self.home {
            Some(home) => format!("HOME {}", home.display()),
            None => "CONFIGURED BY ENVIRONMENT".to_owned(),
        }
    }
}

#[derive(Debug)]
pub enum StartupError {
    NoHome,
    BadTokens { from: String, reason: String },
    Io { path: PathBuf, error: io::Error },
    TokensFromEnvironment,
    NotOneToken { count: usize },
    Identity(String),
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHome => f.write_str(
                "no home directory: set ENGRAM_HOME (or XDG_DATA_HOME, or HOME), \
                 or give both ENGRAM_DATA_ROOT and ENGRAM_TOKENS",
            ),
            Self::BadTokens { from, reason } => write!(
                f,
                "the token table in {from} cannot be used ({reason}); nothing was overwritten"
            ),
            Self::Io { path, error } => write!(f, "cannot use {}: {error}", path.display()),
            Self::TokensFromEnvironment => f.write_str(
                "the token table comes from ENGRAM_TOKENS, so there is no generated token to print",
            ),
            Self::NotOneToken { count } => write!(
                f,
                "the token file holds {count} tokens; `engramd token` prints a table of exactly one"
            ),
            Self::Identity(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { error, .. } => Some(error),
            Self::NoHome
            | Self::BadTokens { .. }
            | Self::TokensFromEnvironment
            | Self::NotOneToken { .. }
            | Self::Identity(_) => None,
        }
    }
}

/// Resolve the data directory and the token source. Reads nothing but `env`.
///
/// # Errors
/// [`StartupError::NoHome`] when a home is needed and none of `ENGRAM_HOME`,
/// `XDG_DATA_HOME` and `HOME` is set; [`StartupError::BadTokens`] when
/// `ENGRAM_TOKENS` is not UTF-8.
pub fn resolve(env: &dyn Env) -> Result<Startup, StartupError> {
    let data_root = env.var("ENGRAM_DATA_ROOT").map(PathBuf::from);
    let inline = env
        .var("ENGRAM_TOKENS")
        .map(|table| {
            table.into_string().map_err(|_| StartupError::BadTokens {
                from: "ENGRAM_TOKENS".to_owned(),
                reason: "it is not UTF-8".to_owned(),
            })
        })
        .transpose()?;
    if let (Some(data_root), Some(table)) = (&data_root, &inline) {
        return Ok(Startup {
            data_root: data_root.clone(),
            tokens: TokenSource::Inline(table.clone()),
            home: None,
        });
    }
    let home = home_dir(env).ok_or(StartupError::NoHome)?;
    Ok(Startup {
        data_root: data_root.unwrap_or_else(|| home.join(DATA_DIR)),
        tokens: inline.map_or_else(
            || TokenSource::File(home.join(TOKENS_FILE)),
            TokenSource::Inline,
        ),
        home: Some(home),
    })
}

/// `ENGRAM_HOME`, then `$XDG_DATA_HOME/engram`, then
/// `$HOME/.local/share/engram`. An empty variable counts as unset.
fn home_dir(env: &dyn Env) -> Option<PathBuf> {
    let set = |name: &str| env.var(name).filter(|value| !value.is_empty());
    if let Some(home) = set("ENGRAM_HOME") {
        return Some(PathBuf::from(home));
    }
    if let Some(data_home) = set("XDG_DATA_HOME") {
        return Some(PathBuf::from(data_home).join("engram"));
    }
    set("HOME").map(|home| {
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("engram")
    })
}

/// Create the home and the data directory, owner-only. An explicit
/// deployment (no home) is left exactly as it is.
///
/// # Errors
/// [`StartupError::Io`] when a directory cannot be created.
pub fn prepare(startup: &Startup) -> Result<(), StartupError> {
    if let Some(home) = &startup.home {
        private_dir(home)?;
        private_dir(&startup.data_root)?;
    }
    Ok(())
}

/// The token table, generating `tokens.json` with one owner token when the
/// source is a file that does not exist yet.
///
/// # Errors
/// [`StartupError::BadTokens`] when the table does not parse; a file is never
/// overwritten. [`StartupError::Io`] when the file cannot be read or placed.
pub fn load_tokens(source: &TokenSource) -> Result<Tokens, StartupError> {
    match source {
        TokenSource::Inline(table) => {
            Tokens::from_json(table).map_err(|reason| StartupError::BadTokens {
                from: "ENGRAM_TOKENS".to_owned(),
                reason,
            })
        }
        TokenSource::File(path) => {
            let text = read_or_create(path)?;
            Tokens::from_file(path.clone(), &text).map_err(|reason| StartupError::BadTokens {
                from: path.display().to_string(),
                reason,
            })
        }
    }
}

/// The secret `engramd token` prints: the only token of the token file.
///
/// # Errors
/// [`StartupError::TokensFromEnvironment`] for an inline table,
/// [`StartupError::NotOneToken`] for a file of several tokens, and whatever
/// [`load_tokens`] refuses.
pub fn owner_token(source: &TokenSource) -> Result<String, StartupError> {
    if let TokenSource::Inline(_) = source {
        return Err(StartupError::TokensFromEnvironment);
    }
    let tokens = load_tokens(source)?;
    tokens
        .sole_secret()
        .ok_or_else(|| StartupError::NotOneToken {
            count: tokens.table().entries().len(),
        })
}

fn read_or_create(path: &Path) -> Result<String, StartupError> {
    match fs::read_to_string(path) {
        Ok(text) => return Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(path, error)),
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    private_dir(parent)?;
    place_new(path, parent, &generated_table())?;
    fs::read_to_string(path).map_err(|error| io_error(path, error))
}

/// Write `text` to a private temporary file, then hard-link it to `path`.
/// `link` fails when `path` exists, so the first writer wins whole and a
/// later one reads the winner's file instead.
fn place_new(path: &Path, parent: &Path, text: &str) -> Result<(), StartupError> {
    let temporary = parent.join(format!(".{TOKENS_FILE}.{}.tmp", UuidIds.item_id()));
    let written = write_private(&temporary, text);
    let linked = written.and_then(|()| fs::hard_link(&temporary, path));
    let removed = fs::remove_file(&temporary);
    match linked {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(io_error(path, error)),
    }
    removed.map_err(|error| io_error(&temporary, error))
}

fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_FILE)
        .open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn private_dir(path: &Path) -> Result<(), StartupError> {
    DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR)
        .create(path)
        .map_err(|error| io_error(path, error))
}

/// One identity for the owner: a human in tenant `default` holding every
/// verb on the whole tenant, with a v4 uuid secret.
fn generated_table() -> String {
    let owner = IdentityEntry {
        name: OWNER_SUBJECT.to_owned(),
        secret: UuidIds.item_id(),
        tenant: OWNER_TENANT.to_owned(),
        principal: OWNER_SUBJECT.to_owned(),
        kind: KindName(engram_access::Kind::Human),
        groups: Vec::new(),
        on_behalf_of: None,
        grants: engram_access::Verb::ALL
            .into_iter()
            .map(|verb| GrantEntry {
                scope: ScopeEntry::Tenant(TenantWord::Tenant),
                verb: VerbName(verb),
            })
            .collect(),
    };
    let mut table = IdentityTable::default();
    table = table.with(owner).unwrap_or(table);
    table.to_json()
}

/// What `engramd identity issue` is asked to create.
#[derive(Clone, Debug, Default)]
pub struct Issue {
    pub name: String,
    pub tenant: String,
    pub principal: String,
    pub kind: String,
    pub groups: Vec<String>,
    pub on_behalf_of: Option<String>,
    pub on_behalf_of_groups: Vec<String>,
    pub grants: Vec<GrantEntry>,
}

fn identity_file(source: &TokenSource) -> Result<&Path, StartupError> {
    match source {
        TokenSource::File(path) => Ok(path),
        TokenSource::Inline(_) => Err(StartupError::TokensFromEnvironment),
    }
}

fn read_table(path: &Path) -> Result<IdentityTable, StartupError> {
    let text = fs::read_to_string(path).map_err(|error| io_error(path, error))?;
    IdentityTable::from_json(&text).map_err(|reason| StartupError::BadTokens {
        from: path.display().to_string(),
        reason,
    })
}

/// Replace the identity file with `table`: written to a private temporary
/// file, then renamed over the old one, so a reader sees one or the other.
fn write_table(path: &Path, table: &IdentityTable) -> Result<(), StartupError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(".{TOKENS_FILE}.{}.tmp", UuidIds.item_id()));
    write_private(&temporary, &table.to_json()).map_err(|error| io_error(&temporary, error))?;
    fs::rename(&temporary, path).map_err(|error| io_error(path, error))
}

/// Add an identity to the identity file and return its secret, the one time
/// it is shown. A running daemon picks the change up within a second.
///
/// # Errors
/// The table comes from the environment; the file cannot be read or does
/// not parse; the kind is unknown; the name is taken.
pub fn issue_identity(source: &TokenSource, issue: Issue) -> Result<String, StartupError> {
    let path = identity_file(source)?;
    let table = read_table(path)?;
    let kind = kind_named(&issue.kind).ok_or_else(|| {
        StartupError::Identity(format!(
            "unknown kind {:?}; known: human, agent, service, operator",
            issue.kind
        ))
    })?;
    let secret = UuidIds.item_id();
    let entry = IdentityEntry {
        name: issue.name,
        secret: secret.clone(),
        tenant: issue.tenant,
        principal: issue.principal,
        kind: KindName(kind),
        groups: issue.groups,
        on_behalf_of: issue.on_behalf_of.map(|principal| Represented {
            principal,
            groups: issue.on_behalf_of_groups,
        }),
        grants: issue.grants,
    };
    let table = table.with(entry).map_err(StartupError::Identity)?;
    let check = IdentityTable::from_json(&table.to_json()).map_err(StartupError::Identity)?;
    write_table(path, &check)?;
    Ok(secret)
}

/// Remove the identity named `name` from the identity file. A running daemon
/// refuses its secret from the next request after it reads the file again.
///
/// # Errors
/// The table comes from the environment; the file cannot be read or does
/// not parse; no identity has the name, or it is the last one.
pub fn revoke_identity(source: &TokenSource, name: &str) -> Result<(), StartupError> {
    let path = identity_file(source)?;
    let table = read_table(path)?
        .without(name)
        .map_err(StartupError::Identity)?;
    write_table(path, &table)
}

/// One line per identity: name, tenant, principal, kind and the party it
/// acts for. Never a secret.
///
/// # Errors
/// The file cannot be read or does not parse.
pub fn list_identities(source: &TokenSource) -> Result<Vec<String>, StartupError> {
    let table = match source {
        TokenSource::File(path) => read_table(path)?,
        TokenSource::Inline(text) => {
            IdentityTable::from_json(text).map_err(|reason| StartupError::BadTokens {
                from: "ENGRAM_TOKENS".to_owned(),
                reason,
            })?
        }
    };
    Ok(table.entries().iter().map(ToString::to_string).collect())
}

fn io_error(path: &Path, error: io::Error) -> StartupError {
    StartupError::Io {
        path: path.to_owned(),
        error,
    }
}
