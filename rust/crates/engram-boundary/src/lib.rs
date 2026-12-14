//! The credential check at the boundary.
//!
//! A credential maps to an identity and the grants the deployment gives it
//! (see [`identity`]). The tenant and the party an identity acts for never
//! come from a request; the principal the rest of the system sees is derived
//! from the credential alone. The file is read again when it changes, at
//! most once a second, so issuing and revoking an identity needs no restart;
//! a file that no longer parses leaves the last good one in force.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

pub use engram_access::Verb;
use engram_access::{Decision, GrantSet, Identity, Scope, Target, Wanted, decide};
use engram_contract::{Error, ErrorCode, TenantId};
use http::HeaderMap;

pub mod identity;
use identity::{Authenticated, IdentityTable};

/// Who a request comes from, as the rest of the system sees it.
#[derive(Clone, Debug)]
pub struct Principal {
    pub tenant: TenantId,
    pub subject: String,
    pub identity: Identity,
    /// The grants the deployment gives the actor and the party it acts for.
    pub initial: Vec<engram_access::Grant>,
}

impl Principal {
    fn from(authenticated: Authenticated) -> Self {
        Self {
            tenant: authenticated.identity.tenant.clone(),
            subject: authenticated.identity.actor.name.clone(),
            identity: authenticated.identity,
            initial: authenticated.initial,
        }
    }

    /// The verbs this principal holds on its whole tenant.
    pub fn tenant_verbs(&self) -> Vec<Verb> {
        Verb::ALL
            .into_iter()
            .filter(|verb| authorize(self, *verb).is_ok())
            .collect()
    }
}

#[derive(Debug)]
pub enum BoundaryError {
    /// No credential, an unknown credential, or a credential without the
    /// verb: the caller learns nothing about which of those it was.
    NoGrant,
    InvalidRequest(String),
    /// A refusal from a service that already named its own code.
    Named(ErrorCode, String),
}

impl BoundaryError {
    pub fn to_error(&self) -> Error {
        let (code, message) = match self {
            BoundaryError::NoGrant => (
                ErrorCode::NoGrant,
                "the request carries no usable grant".to_owned(),
            ),
            BoundaryError::InvalidRequest(detail) => (ErrorCode::InvalidRequest, detail.clone()),
            BoundaryError::Named(code, message) => (*code, message.clone()),
        };
        Error {
            code,
            message,
            details: std::collections::HashMap::new(),
        }
    }
}

/// How often a changed file is looked at again.
const RECHECK: Duration = Duration::from_secs(1);

/// Where the table came from, so it can be read again.
struct FileSource {
    path: PathBuf,
    modified: Option<SystemTime>,
    checked: Instant,
}

/// The identities a deployment knows, read again from their file when it
/// changes.
#[derive(Clone)]
pub struct Tokens {
    table: Arc<RwLock<Arc<IdentityTable>>>,
    file: Option<Arc<Mutex<FileSource>>>,
}

// The table holds bearer secrets, so the rendering counts them.
impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens")
            .field("identities", &self.current().entries().len())
            .finish()
    }
}

impl Tokens {
    /// A table that is not read again: the one the environment gave.
    ///
    /// # Errors
    /// The text does not parse.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let table = IdentityTable::from_json(text)?;
        Ok(Self {
            table: Arc::new(RwLock::new(Arc::new(table))),
            file: None,
        })
    }

    /// A table read from `path` now and again whenever the file changes.
    ///
    /// # Errors
    /// The file's text does not parse.
    pub fn from_file(path: PathBuf, text: &str) -> Result<Self, String> {
        let mut tokens = Self::from_json(text)?;
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok();
        tokens.file = Some(Arc::new(Mutex::new(FileSource {
            path,
            modified,
            checked: Instant::now(),
        })));
        Ok(tokens)
    }

    fn current(&self) -> Arc<IdentityTable> {
        Arc::clone(&self.table.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Read the file again if it changed since it was last read, at most
    /// once per [`RECHECK`]. A file that does not parse is reported on
    /// standard error, by path and reason, and the table in force stays.
    fn refresh(&self) {
        let Some(file) = &self.file else { return };
        let mut source = file.lock().unwrap_or_else(PoisonError::into_inner);
        if source.checked.elapsed() < RECHECK {
            return;
        }
        source.checked = Instant::now();
        let modified = std::fs::metadata(&source.path)
            .and_then(|meta| meta.modified())
            .ok();
        if modified == source.modified {
            return;
        }
        source.modified = modified;
        let read = std::fs::read_to_string(&source.path)
            .map_err(|error| error.to_string())
            .and_then(|text| IdentityTable::from_json(&text));
        match read {
            Ok(table) => {
                *self.table.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(table);
            }
            Err(reason) => eprintln!(
                "engramd: {} was not read again, the identities in force stay: {reason}",
                source.path.display()
            ),
        }
    }

    /// Every tenant some identity belongs to.
    pub fn tenants(&self) -> std::collections::BTreeSet<TenantId> {
        self.current().tenants()
    }

    /// The table as it stands.
    pub fn table(&self) -> Arc<IdentityTable> {
        self.refresh();
        self.current()
    }

    /// The secret of a table that holds exactly one identity, the only way a
    /// secret leaves the table. `engramd token` prints it for the owner.
    pub fn sole_secret(&self) -> Option<String> {
        match self.current().entries() {
            [only] => Some(only.secret.clone()),
            _ => None,
        }
    }

    /// Authenticate a request from its headers. Only `Authorization: Bearer`
    /// is accepted.
    pub fn authenticate(&self, headers: &HeaderMap) -> Result<Principal, BoundaryError> {
        let header = headers
            .get(http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .ok_or(BoundaryError::NoGrant)?;
        let token = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
            .ok_or(BoundaryError::NoGrant)?;
        self.refresh();
        self.current()
            .authenticate(token)
            .map(Principal::from)
            .ok_or(BoundaryError::NoGrant)
    }
}

/// Check that the principal holds a verb on its whole tenant, from the
/// grants the deployment gives it.
pub fn authorize(principal: &Principal, verb: Verb) -> Result<(), BoundaryError> {
    let grants = GrantSet::new(principal.initial.iter().cloned(), []);
    let wanted = Wanted::Act {
        verb,
        at: Target::Scope(Scope::Tenant),
    };
    match decide(&principal.identity, &wanted, &grants) {
        Decision::Allowed => Ok(()),
        Decision::Refused(_) => Err(BoundaryError::NoGrant),
    }
}

pub mod content;
mod uploads;
pub use content::content_router;
