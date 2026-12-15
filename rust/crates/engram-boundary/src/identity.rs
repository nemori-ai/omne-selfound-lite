//! The identity file: which credential is whom.
//!
//! A credential maps to an identity (tenant, principal, kind, groups and the
//! party it acts for) and to the grants the deployment gives it on first
//! contact. Two shapes are read:
//!
//! ```json
//! {"identities": [{"name": "lin-laptop", "secret": "...", "tenant": "acme",
//!   "principal": "lin", "kind": "human", "groups": ["team"],
//!   "on_behalf_of": {"principal": "zhao", "groups": []},
//!   "grants": [{"scope": "tenant", "verb": "read"},
//!              {"scope": {"domain": "default", "prefix": "notes/"}, "verb": "write"}]}]}
//! ```
//!
//! and the earlier `{"tokens": {"<secret>": {"tenant", "subject", "verbs"}}}`,
//! read as a human with no groups holding its verbs on the whole tenant; its
//! `write` also gives `define`, which declaring types needed before.
//!
//! An identity holds the grants of its own entry: two credentials of one
//! principal can differ, one of them read-only. The party it acts for has
//! no credential here, so it takes the grants of every entry of its tenant
//! and principal.

use std::collections::{BTreeMap, BTreeSet};

use engram_access::{Grant, Holder, Identity, Kind, Party, Scope, Verb};
use engram_contract::TenantId;
use serde::{Deserialize, Serialize};

/// One identity as the file names it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityEntry {
    pub name: String,
    pub secret: String,
    pub tenant: String,
    pub principal: String,
    pub kind: KindName,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<Represented>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<GrantEntry>,
}

// An entry holds a secret, so neither of its renderings shows it.
impl std::fmt::Debug for IdentityEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityEntry")
            .field("name", &self.name)
            .field("tenant", &self.tenant)
            .field("principal", &self.principal)
            .field("kind", &self.kind)
            .field("secret", &"<withheld>")
            .finish_non_exhaustive()
    }
}

// An entry holds a secret, so its rendering leaves it out.
impl std::fmt::Display for IdentityEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}\t{}\t{}\t{}",
            self.name,
            self.tenant,
            self.principal,
            self.kind.0.as_str()
        )?;
        if let Some(represented) = &self.on_behalf_of {
            write!(f, "\tfor {}", represented.principal)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Represented {
    pub principal: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantEntry {
    pub scope: ScopeEntry,
    pub verb: VerbName,
}

/// A scope as the file spells it: `"tenant"`, `{"domain"}`,
/// `{"domain", "prefix"}` or `{"domain", "type"}`. A misspelled member is
/// refused rather than read as a wider scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ScopeEntry {
    Tenant(TenantWord),
    Prefix(PrefixScope),
    Type(TypeScope),
    Domain(DomainScope),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TenantWord {
    Tenant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DomainScope {
    pub domain: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrefixScope {
    pub domain: String,
    pub prefix: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeScope {
    pub domain: String,
    pub r#type: String,
}

impl ScopeEntry {
    fn scope(&self) -> Scope {
        match self {
            Self::Tenant(TenantWord::Tenant) => Scope::Tenant,
            Self::Domain(DomainScope { domain }) => Scope::Domain(domain.clone()),
            Self::Prefix(PrefixScope { domain, prefix }) => Scope::Prefix {
                domain: domain.clone(),
                prefix: prefix.clone(),
            },
            Self::Type(TypeScope { domain, r#type }) => Scope::Type {
                domain: domain.clone(),
                name: r#type.clone(),
            },
        }
    }
}

/// A kind by the name the file uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KindName(pub Kind);

impl Serialize for KindName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for KindName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        kind_named(&name).map(Self).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown kind {name:?}; known: human, agent, service, operator"
            ))
        })
    }
}

/// The kind a name stands for.
pub fn kind_named(name: &str) -> Option<Kind> {
    [Kind::Human, Kind::Agent, Kind::Service, Kind::Operator]
        .into_iter()
        .find(|kind| kind.as_str() == name)
}

/// A verb by the name the file uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerbName(pub Verb);

impl Serialize for VerbName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for VerbName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        verb_named(&name).map(Self).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "unknown verb {name:?}; known: read, write, define, erase, share"
            ))
        })
    }
}

/// The verb a name stands for.
pub fn verb_named(name: &str) -> Option<Verb> {
    Verb::ALL.into_iter().find(|verb| verb.as_str() == name)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileShape {
    #[serde(default)]
    identities: Vec<IdentityEntry>,
    #[serde(default)]
    tokens: BTreeMap<String, LegacyEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyEntry {
    tenant: String,
    subject: String,
    verbs: Vec<LegacyVerb>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacyVerb {
    Read,
    Write,
}

/// What a credential authenticates as: the identity, and the grants the
/// deployment gives it and the party it acts for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authenticated {
    pub identity: Identity,
    pub initial: Vec<Grant>,
}

/// The identities of a file, by secret.
#[derive(Clone, Default)]
pub struct IdentityTable {
    entries: Vec<IdentityEntry>,
}

// The entries hold bearer secrets, so the rendering counts them.
impl std::fmt::Debug for IdentityTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityTable")
            .field("identities", &self.entries.len())
            .finish()
    }
}

impl IdentityTable {
    /// Parse a file of either shape. Every entry is checked: a bad one
    /// refuses the whole file, naming the entry.
    ///
    /// # Errors
    /// The text does not parse; an entry has an empty secret or name, a bad
    /// tenant, or a secret or name another entry has; the file has no entry.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let parsed: FileShape =
            serde_json::from_str(text).map_err(|error| format!("identities: {error}"))?;
        let mut entries = parsed.identities;
        for (index, (secret, legacy)) in parsed.tokens.into_iter().enumerate() {
            entries.push(legacy_entry(index + 1, secret, legacy));
        }
        let mut secrets = BTreeSet::new();
        let mut names = BTreeSet::new();
        for entry in &entries {
            well_formed(entry)?;
            if !secrets.insert(entry.secret.as_str()) {
                return Err(format!(
                    "identities: {:?} reuses another identity's secret",
                    entry.name
                ));
            }
            if !names.insert(entry.name.as_str()) {
                return Err(format!(
                    "identities: the name {:?} is used twice",
                    entry.name
                ));
            }
        }
        if entries.is_empty() {
            return Err("identities: at least one identity is required".to_owned());
        }
        Ok(Self { entries })
    }

    pub fn entries(&self) -> &[IdentityEntry] {
        &self.entries
    }

    /// The file text of this table, in the current shape.
    pub fn to_json(&self) -> String {
        let text = serde_json::json!({ "identities": self.entries });
        format!("{text:#}\n")
    }

    /// Every tenant some identity belongs to.
    pub fn tenants(&self) -> BTreeSet<TenantId> {
        self.entries
            .iter()
            .filter_map(|entry| TenantId::try_from(entry.tenant.as_str()).ok())
            .collect()
    }

    /// The identity a secret stands for.
    pub fn authenticate(&self, secret: &str) -> Option<Authenticated> {
        let entry = self.entries.iter().find(|entry| entry.secret == secret)?;
        let tenant = TenantId::try_from(entry.tenant.as_str()).ok()?;
        // The actor holds what this credential's entry gives: two credentials
        // of one principal can differ, one of them read-only.
        let mut initial: Vec<Grant> = entry
            .grants
            .iter()
            .map(|grant| Grant {
                holder: Holder::Principal(entry.principal.clone()),
                scope: grant.scope.scope(),
                verb: grant.verb.0,
            })
            .collect();
        let on_behalf_of = entry.on_behalf_of.as_ref().map(|represented| {
            initial.extend(self.initial_of(&entry.tenant, &represented.principal));
            Party {
                name: represented.principal.clone(),
                groups: represented.groups.iter().cloned().collect(),
            }
        });
        initial.sort();
        initial.dedup();
        Some(Authenticated {
            identity: Identity {
                tenant,
                actor: Party {
                    name: entry.principal.clone(),
                    groups: entry.groups.iter().cloned().collect(),
                },
                kind: entry.kind.0,
                on_behalf_of,
            },
            initial,
        })
    }

    /// The grants the deployment gives a represented `principal` of `tenant`,
    /// from every entry that names it.
    fn initial_of(&self, tenant: &str, principal: &str) -> Vec<Grant> {
        self.entries
            .iter()
            .filter(|entry| entry.tenant == tenant && entry.principal == principal)
            .flat_map(|entry| &entry.grants)
            .map(|grant| Grant {
                holder: Holder::Principal(principal.to_owned()),
                scope: grant.scope.scope(),
                verb: grant.verb.0,
            })
            .collect()
    }

    /// Whether some identity of `tenant` is given `grant` by this file: a
    /// grant the deployment gives, which is not taken back in the store.
    pub fn gives(&self, tenant: &str, grant: &Grant) -> bool {
        let Holder::Principal(principal) = &grant.holder else {
            return false;
        };
        self.initial_of(tenant, principal).contains(grant)
    }

    /// The table with `entry` added.
    ///
    /// # Errors
    /// Another identity has the name.
    pub fn with(&self, entry: IdentityEntry) -> Result<Self, String> {
        well_formed(&entry)?;
        if self
            .entries
            .iter()
            .any(|existing| existing.name == entry.name)
        {
            return Err(format!(
                "an identity named {:?} already exists; revoke it first",
                entry.name
            ));
        }
        let mut entries = self.entries.clone();
        entries.push(entry);
        Ok(Self { entries })
    }

    /// The table without the identity named `name`.
    ///
    /// # Errors
    /// No identity has the name, or it is the last one.
    pub fn without(&self, name: &str) -> Result<Self, String> {
        let entries: Vec<IdentityEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.name != name)
            .cloned()
            .collect();
        if entries.len() == self.entries.len() {
            return Err(format!("no identity is named {name:?}"));
        }
        if entries.is_empty() {
            return Err(format!(
                "{name:?} is the last identity; a file needs at least one"
            ));
        }
        Ok(Self { entries })
    }
}

/// Refuse an entry that is no credential or names nothing: an empty secret
/// is no credential, a bad tenant belongs nowhere, an empty name is no
/// party, and an empty domain, prefix or type is no scope. The file loader
/// and adding one entry share this check.
fn well_formed(entry: &IdentityEntry) -> Result<(), String> {
    if entry.secret.is_empty() {
        return Err(format!(
            "identities: {:?} has an empty secret, which is not a credential",
            entry.name
        ));
    }
    if entry.name.is_empty() {
        return Err("identities: an identity has an empty name".to_owned());
    }
    TenantId::try_from(entry.tenant.as_str())
        .map_err(|error| format!("identities: {:?} has a bad tenant: {error}", entry.name))?;
    let empty = |what: &str| Err(format!("identities: {:?} has an empty {what}", entry.name));
    if entry.principal.is_empty() {
        return empty("principal");
    }
    if entry.groups.iter().any(String::is_empty) {
        return empty("group name");
    }
    if let Some(represented) = &entry.on_behalf_of
        && (represented.principal.is_empty() || represented.groups.iter().any(String::is_empty))
    {
        return empty("name in on_behalf_of");
    }
    for grant in &entry.grants {
        let parts: &[&str] = match &grant.scope {
            ScopeEntry::Tenant(_) => &[],
            ScopeEntry::Domain(scope) => &[&scope.domain],
            ScopeEntry::Prefix(scope) => &[&scope.domain, &scope.prefix],
            ScopeEntry::Type(scope) => &[&scope.domain, &scope.r#type],
        };
        if parts.iter().any(|part| part.is_empty()) {
            return empty("domain, prefix or type in a grant");
        }
    }
    Ok(())
}

/// An earlier entry as a current one: a human with no groups, its verbs on
/// the whole tenant, and `define` with `write`.
fn legacy_entry(number: usize, secret: String, legacy: LegacyEntry) -> IdentityEntry {
    let mut verbs = BTreeSet::new();
    for verb in legacy.verbs {
        match verb {
            LegacyVerb::Read => {
                verbs.insert(Verb::Read);
            }
            LegacyVerb::Write => {
                verbs.insert(Verb::Write);
                verbs.insert(Verb::Define);
            }
        }
    }
    IdentityEntry {
        name: format!("token-{number}"),
        secret,
        tenant: legacy.tenant,
        principal: legacy.subject,
        kind: KindName(Kind::Human),
        groups: Vec::new(),
        on_behalf_of: None,
        grants: verbs
            .into_iter()
            .map(|verb| GrantEntry {
                scope: ScopeEntry::Tenant(TenantWord::Tenant),
                verb: VerbName(verb),
            })
            .collect(),
    }
}
