//! Who may do what in a tenant: the one decision.
//!
//! A grant is (principal or group, scope, verb). A party's rights are the
//! union of its own grants and its groups' grants. A scope reaches down: a
//! tenant grant reaches every domain, a domain grant every address in the
//! domain, a prefix grant every path under it, a type grant every item of
//! the type. There is no deny: an inheritance boundary on a prefix stops
//! every grant from above it, so only grants at or below the boundary reach
//! the paths under it. A party acting for another is allowed only what both
//! are allowed. Service and operator identities alone pass the operator gate.
//!
//! The decision is a pure function of the identity, what is wanted and the
//! grants in force. The caller gathers the grants: this crate does not know
//! where they live.

use std::collections::BTreeSet;

use engram_contract::TenantId;

/// What kind of party acts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Human,
    Agent,
    Service,
    Operator,
}

impl Kind {
    /// The name the wire and the log use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Agent => "agent",
            Self::Service => "service",
            Self::Operator => "operator",
        }
    }
}

/// A principal and the groups authentication says it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Party {
    pub name: String,
    pub groups: BTreeSet<String>,
}

impl Party {
    /// The holders whose grants this party has: itself and its groups.
    fn holders(&self) -> impl Iterator<Item = Holder> + '_ {
        std::iter::once(Holder::Principal(self.name.clone()))
            .chain(self.groups.iter().cloned().map(Holder::Group))
    }
}

/// What authentication yields. The tenant and the represented party come
/// from the credential only; a request cannot name them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub tenant: TenantId,
    pub actor: Party,
    pub kind: Kind,
    pub on_behalf_of: Option<Party>,
}

/// Who a grant is given to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Holder {
    Principal(String),
    Group(String),
}

/// What a grant allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Verb {
    Read,
    Write,
    Define,
    Erase,
    Share,
}

impl Verb {
    pub const ALL: [Verb; 5] = [
        Self::Read,
        Self::Write,
        Self::Define,
        Self::Erase,
        Self::Share,
    ];

    /// The name the wire and the log use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Define => "define",
            Self::Erase => "erase",
            Self::Share => "share",
        }
    }
}

/// Where a grant reaches. A prefix is matched as a string prefix of the
/// path, the way listing by prefix matches.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Scope {
    Tenant,
    Domain(String),
    Prefix { domain: String, prefix: String },
    Type { domain: String, name: String },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Grant {
    pub holder: Holder,
    pub scope: Scope,
    pub verb: Verb,
}

/// A prefix that grants from above it do not reach under.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Boundary {
    pub domain: String,
    pub prefix: String,
}

/// The grants and boundaries in force for one decision.
#[derive(Clone, Debug, Default)]
pub struct GrantSet {
    grants: BTreeSet<Grant>,
    boundaries: BTreeSet<Boundary>,
}

impl GrantSet {
    pub fn new(
        grants: impl IntoIterator<Item = Grant>,
        boundaries: impl IntoIterator<Item = Boundary>,
    ) -> Self {
        Self {
            grants: grants.into_iter().collect(),
            boundaries: boundaries.into_iter().collect(),
        }
    }

    /// The grants a party holds for `verb`, its own and its groups'.
    fn held<'a>(&'a self, party: &'a Party, verb: Verb) -> impl Iterator<Item = &'a Scope> + 'a {
        let holders: Vec<Holder> = party.holders().collect();
        self.grants
            .iter()
            .filter(move |grant| grant.verb == verb && holders.contains(&grant.holder))
            .map(|grant| &grant.scope)
    }

    /// Whether a boundary lies between `scope` and a path under `domain`:
    /// the path is under the boundary and the scope is not at or below it.
    fn stopped(&self, scope: &Scope, domain: &str, path: &str) -> bool {
        self.boundaries
            .iter()
            .filter(|boundary| boundary.domain == domain && path.starts_with(&boundary.prefix))
            .any(|boundary| match scope {
                Scope::Prefix { prefix, .. } => !prefix.starts_with(&boundary.prefix),
                Scope::Tenant | Scope::Domain(_) | Scope::Type { .. } => true,
            })
    }
}

/// One thing in a domain: its type, and its path when it has one. Nodes and
/// edges have none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub domain: String,
    pub type_name: String,
    pub path: Option<String>,
}

/// What a request needs a verb on: a scope (granting, defining, creating a
/// domain) or one addressed thing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Scope(Scope),
    Address(Address),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wanted {
    /// A verb on a target.
    Act { verb: Verb, at: Target },
    /// An action behind the operator gate.
    Operate,
}

/// Whose rights fell short.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whose {
    Actor,
    Represented,
}

/// Why a request is not allowed, so the refusal can say what is missing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Missing {
    /// `whose` has no grant of `verb` that reaches `at`.
    Grant {
        whose: Whose,
        verb: Verb,
        at: Target,
    },
    /// The action is for service and operator identities only.
    OperatorKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allowed,
    Refused(Missing),
}

/// Whether `scope` reaches `target`, with the boundaries of `grants`.
fn reaches(grants: &GrantSet, scope: &Scope, target: &Target) -> bool {
    match target {
        Target::Scope(wanted) => contains(grants, scope, wanted),
        Target::Address(address) => {
            let inside = match scope {
                Scope::Tenant => true,
                Scope::Domain(domain) => *domain == address.domain,
                Scope::Prefix { domain, prefix } => {
                    *domain == address.domain
                        && address
                            .path
                            .as_ref()
                            .is_some_and(|path| path.starts_with(prefix.as_str()))
                }
                Scope::Type { domain, name } => {
                    *domain == address.domain && *name == address.type_name
                }
            };
            inside
                && !address
                    .path
                    .as_ref()
                    .is_some_and(|path| grants.stopped(scope, &address.domain, path))
        }
    }
}

/// Whether a grant on `outer` covers a request about the whole of `inner`.
fn contains(grants: &GrantSet, outer: &Scope, inner: &Scope) -> bool {
    match (outer, inner) {
        (Scope::Tenant, Scope::Tenant | Scope::Domain(_) | Scope::Type { .. }) => true,
        (Scope::Domain(domain), Scope::Domain(other) | Scope::Type { domain: other, .. }) => {
            domain == other
        }
        (
            Scope::Type { domain, name },
            Scope::Type {
                domain: other,
                name: wanted,
            },
        ) => domain == other && name == wanted,
        (
            Scope::Tenant | Scope::Domain(_) | Scope::Prefix { .. },
            Scope::Prefix {
                domain: other,
                prefix: wanted,
            },
        ) => {
            let inside = match outer {
                Scope::Tenant => true,
                Scope::Domain(domain) => domain == other,
                Scope::Prefix { domain, prefix } => {
                    domain == other && wanted.starts_with(prefix.as_str())
                }
                Scope::Type { .. } => false,
            };
            inside && !grants.stopped(outer, other, wanted)
        }
        _ => false,
    }
}

fn allows(grants: &GrantSet, party: &Party, verb: Verb, at: &Target) -> bool {
    grants
        .held(party, verb)
        .any(|scope| reaches(grants, scope, at))
}

/// Decide whether `identity` may have what it wants.
pub fn decide(identity: &Identity, wanted: &Wanted, grants: &GrantSet) -> Decision {
    match wanted {
        Wanted::Operate => match identity.kind {
            Kind::Service | Kind::Operator => Decision::Allowed,
            Kind::Human | Kind::Agent => Decision::Refused(Missing::OperatorKind),
        },
        Wanted::Act { verb, at } => {
            if !allows(grants, &identity.actor, *verb, at) {
                return Decision::Refused(Missing::Grant {
                    whose: Whose::Actor,
                    verb: *verb,
                    at: at.clone(),
                });
            }
            match &identity.on_behalf_of {
                Some(represented) if !allows(grants, represented, *verb, at) => {
                    Decision::Refused(Missing::Grant {
                        whose: Whose::Represented,
                        verb: *verb,
                        at: at.clone(),
                    })
                }
                Some(_) | None => Decision::Allowed,
            }
        }
    }
}

/// Where a verb can reach among the paths of one domain: everywhere, or
/// under some prefixes. A read narrows the keys it scans to this; it still
/// asks [`decide`] about each item, because boundaries cut holes the reach
/// does not show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    All,
    /// Sorted, none a prefix of another. Empty means nowhere.
    Prefixes(Vec<String>),
}

impl Reach {
    fn of(grants: &GrantSet, party: &Party, verb: Verb, domain: &str) -> Self {
        let mut prefixes = BTreeSet::new();
        for scope in grants.held(party, verb) {
            match scope {
                Scope::Tenant => return Self::All,
                Scope::Domain(other) | Scope::Type { domain: other, .. } if other == domain => {
                    return Self::All;
                }
                Scope::Prefix {
                    domain: other,
                    prefix,
                } if other == domain => {
                    prefixes.insert(prefix.clone());
                }
                Scope::Domain(_) | Scope::Type { .. } | Scope::Prefix { .. } => {}
            }
        }
        Self::Prefixes(outermost(prefixes))
    }

    /// The paths both reaches reach.
    #[must_use]
    pub fn and(&self, other: &Self) -> Self {
        match (self, other) {
            (Self::All, reach) | (reach, Self::All) => reach.clone(),
            (Self::Prefixes(left), Self::Prefixes(right)) => {
                let mut both = BTreeSet::new();
                for a in left {
                    for b in right {
                        if a.starts_with(b.as_str()) {
                            both.insert(a.clone());
                        } else if b.starts_with(a.as_str()) {
                            both.insert(b.clone());
                        }
                    }
                }
                Self::Prefixes(outermost(both))
            }
        }
    }

    /// The prefixes to scan for a listing under `requested`, in path order.
    pub fn within(&self, requested: &str) -> Vec<String> {
        match self.and(&Self::Prefixes(vec![requested.to_owned()])) {
            Self::All => vec![requested.to_owned()],
            Self::Prefixes(prefixes) => prefixes,
        }
    }
}

/// Drop every prefix that another one in the set already covers.
fn outermost(prefixes: BTreeSet<String>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for prefix in prefixes {
        if !kept.iter().any(|outer| prefix.starts_with(outer.as_str())) {
            kept.push(prefix);
        }
    }
    kept
}

/// Where `identity` can reach with `verb` among the paths of `domain`,
/// for the actor and the represented party together.
pub fn reach(identity: &Identity, verb: Verb, domain: &str, grants: &GrantSet) -> Reach {
    let actor = Reach::of(grants, &identity.actor, verb, domain);
    match &identity.on_behalf_of {
        Some(represented) => actor.and(&Reach::of(grants, represented, verb, domain)),
        None => actor,
    }
}
