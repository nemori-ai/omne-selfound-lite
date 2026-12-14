//! The credential check at the boundary.
//!
//! A credential maps to an identity and the grants the deployment gives it
//! (see [`identity`]). The tenant and the party an identity acts for never
//! come from a request; the principal the rest of the system sees is derived
//! from the credential alone. The file is read again at most once a second
//! and taken when its text changed, so issuing and revoking an identity
//! needs no restart; a file that no longer parses leaves the last good one in
//! force, and is taken as soon as it parses again.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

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

/// How often the file is looked at again.
const RECHECK: Duration = Duration::from_secs(1);

/// Where the table came from, so it can be read again: the file and the
/// text last read from it. Its text is compared rather than its time, which
/// a coarse clock or two writes in one tick would leave unchanged.
struct FileSource {
    path: PathBuf,
    text: String,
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
        tokens.file = Some(Arc::new(Mutex::new(FileSource {
            path,
            text: text.to_owned(),
            checked: Instant::now(),
        })));
        Ok(tokens)
    }

    fn current(&self) -> Arc<IdentityTable> {
        Arc::clone(&self.table.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Read the file again, at most once per [`RECHECK`], and take it when
    /// its text changed. A text that does not parse is reported on standard
    /// error once, by path and reason, and the table in force stays; the
    /// file is taken as soon as its text parses again.
    fn refresh(&self) {
        let Some(file) = &self.file else { return };
        let mut source = file.lock().unwrap_or_else(PoisonError::into_inner);
        if source.checked.elapsed() < RECHECK {
            return;
        }
        source.checked = Instant::now();
        let text = match std::fs::read_to_string(&source.path) {
            Ok(text) => text,
            Err(error) => {
                eprintln!(
                    "engramd: {} could not be read, the identities in force stay: {error}",
                    source.path.display()
                );
                return;
            }
        };
        if text == source.text {
            return;
        }
        match IdentityTable::from_json(&text) {
            Ok(table) => {
                *self.table.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(table);
            }
            Err(reason) => eprintln!(
                "engramd: {} was not read again, the identities in force stay: {reason}",
                source.path.display()
            ),
        }
        source.text = text;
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
