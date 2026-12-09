//! The credential and grant check at the boundary.
//!
//! A token maps to a tenant, a subject and a set of verbs. The tenant never
//! comes from a request body; the principal the rest of the system sees is
//! derived from the credential alone.

use std::collections::{BTreeMap, BTreeSet};

use engram_contract::{Error, ErrorCode, TenantId};
use http::HeaderMap;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    Read,
    Write,
}

#[derive(Clone, Debug)]
pub struct Grant {
    pub tenant: TenantId,
    pub subject: String,
    pub verbs: BTreeSet<Verb>,
}

#[derive(Clone, Debug)]
pub struct Principal {
    pub tenant: TenantId,
    pub subject: String,
    pub verbs: BTreeSet<Verb>,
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

#[derive(Clone, Default)]
pub struct Tokens {
    grants: BTreeMap<String, Grant>,
}

// The keys are bearer tokens, so the rendering says how many there are and
// nothing else.
impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tokens")
            .field("grants", &self.grants.len())
            .finish()
    }
}

#[derive(Deserialize)]
struct TokensFile {
    tokens: BTreeMap<String, GrantEntry>,
}

#[derive(Deserialize)]
struct GrantEntry {
    tenant: String,
    subject: String,
    verbs: Vec<Verb>,
}

impl Tokens {
    pub fn new(grants: impl IntoIterator<Item = (String, Grant)>) -> Self {
        Self {
            grants: grants.into_iter().collect(),
        }
    }

    /// Parse the daemon's token table. The file shape is
    /// `{"tokens": {"<secret>": {"tenant": ..., "subject": ..., "verbs": [...]}}}`.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let parsed: TokensFile =
            serde_json::from_str(text).map_err(|error| format!("tokens: {error}"))?;
        let mut grants = BTreeMap::new();
        for (secret, entry) in parsed.tokens {
            if secret.is_empty() {
                return Err("tokens: an empty token is not a credential".to_owned());
            }
            let tenant = TenantId::try_from(entry.tenant)
                .map_err(|error| format!("tokens: bad tenant: {error}"))?;
            grants.insert(
                secret,
                Grant {
                    tenant,
                    subject: entry.subject,
                    verbs: entry.verbs.into_iter().collect(),
                },
            );
        }
        if grants.is_empty() {
            return Err("tokens: at least one grant is required".to_owned());
        }
        Ok(Self { grants })
    }

    pub fn grants(&self) -> impl Iterator<Item = &Grant> {
        self.grants.values()
    }

    /// The secret of a table that holds exactly one token, the only way a
    /// secret leaves the table. `engramd token` prints it for the owner.
    pub fn sole_secret(&self) -> Option<&str> {
        let mut secrets = self.grants.keys();
        match (secrets.next(), secrets.next()) {
            (Some(secret), None) => Some(secret),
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
        let grant = self.grants.get(token).ok_or(BoundaryError::NoGrant)?;
        Ok(Principal {
            tenant: grant.tenant.clone(),
            subject: grant.subject.clone(),
            verbs: grant.verbs.clone(),
        })
    }
}

/// Check that the principal holds a verb.
pub fn authorize(principal: &Principal, verb: Verb) -> Result<(), BoundaryError> {
    if principal.verbs.contains(&verb) {
        Ok(())
    } else {
        Err(BoundaryError::NoGrant)
    }
}

pub mod content;
mod uploads;
pub use content::content_router;
