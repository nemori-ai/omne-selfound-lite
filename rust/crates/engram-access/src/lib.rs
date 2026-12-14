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

impl Scope {
    /// Whether `inner` lies at or below this scope, boundaries aside: the
    /// tenant covers everything, a domain what is in it, a prefix the longer
    /// prefixes of its domain, and a type itself.
    pub fn covers(&self, inner: &Self) -> bool {
        match (self, inner) {
            (Self::Tenant, _) => true,
            (
                Self::Domain(domain),
                Self::Domain(other)
                | Self::Prefix { domain: other, .. }
                | Self::Type { domain: other, .. },
            ) => domain == other,
            (
                Self::Prefix { domain, prefix },
                Self::Prefix {
                    domain: other,
                    prefix: wanted,
                },
            ) => domain == other && wanted.starts_with(prefix.as_str()),
            (Self::Type { .. }, Self::Type { .. }) => self == inner,
            _ => false,
        }
    }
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

    /// The same grants with no boundary: how a boundary itself is judged,
    /// from above it, by whoever sets, removes or is shown it.
    #[must_use]
    pub fn without_boundaries(&self) -> Self {
        Self {
            grants: self.grants.clone(),
            boundaries: BTreeSet::new(),
        }
    }

    /// Whether any inheritance boundary is in force, in any domain.
    pub fn has_boundaries(&self) -> bool {
        !self.boundaries.is_empty()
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

/// Whether a grant on `outer` covers a request about the whole of `inner`:
/// `outer` covers it, and no boundary under `outer` stops it.
fn contains(grants: &GrantSet, outer: &Scope, inner: &Scope) -> bool {
    outer.covers(inner)
        && match inner {
            Scope::Prefix { domain, prefix } => !grants.stopped(outer, domain, prefix),
            Scope::Tenant | Scope::Domain(_) | Scope::Type { .. } => true,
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
    fn of(grants: &GrantSet, party: &Party, verb: Verb, domain: &str, path_types: &[&str]) -> Self {
        let mut prefixes = BTreeSet::new();
        for scope in grants.held(party, verb) {
            match scope {
                Scope::Tenant => return Self::All,
                Scope::Domain(other) if other == domain => return Self::All,
                // A type reaches paths only when its items have them.
                Scope::Type {
                    domain: other,
                    name,
                } if other == domain && path_types.contains(&name.as_str()) => {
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

/// A part of one domain's paths: those that start with `prefix` and with
/// none of `except`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Area {
    pub prefix: String,
    pub except: Vec<String>,
}

impl Area {
    fn holds(&self, path: &str) -> bool {
        path.starts_with(self.prefix.as_str())
            && !self.except.iter().any(|cut| path.starts_with(cut.as_str()))
    }
}

/// The areas one party's grants of `verb` reach among the paths of
/// `domain` that hold items of type `type_name`: each grant's reach, less
/// the boundaries that stop it.
fn party_areas(
    grants: &GrantSet,
    party: &Party,
    verb: Verb,
    domain: &str,
    type_name: &str,
) -> Vec<Area> {
    let boundaries: Vec<&str> = grants
        .boundaries
        .iter()
        .filter(|boundary| boundary.domain == domain)
        .map(|boundary| boundary.prefix.as_str())
        .collect();
    grants
        .held(party, verb)
        .filter_map(|scope| match scope {
            Scope::Tenant => Some(String::new()),
            Scope::Domain(other) if other == domain => Some(String::new()),
            Scope::Type {
                domain: other,
                name,
            } if other == domain && name == type_name => Some(String::new()),
            Scope::Prefix {
                domain: other,
                prefix,
            } if other == domain => Some(prefix.clone()),
            Scope::Domain(_) | Scope::Type { .. } | Scope::Prefix { .. } => None,
        })
        .map(|prefix| Area {
            // A boundary stops a grant made above it: one that lies under
            // the grant's prefix without the prefix lying under it.
            except: boundaries
                .iter()
                .filter(|cut| cut.starts_with(prefix.as_str()) && !prefix.starts_with(**cut))
                .map(|cut| (*cut).to_owned())
                .collect(),
            prefix,
        })
        .collect()
}

/// Where `identity` may have `verb` on the items of type `type_name` that
/// have paths in `domain`: for each party that must be allowed (the actor,
/// and the party it acts for), the areas its grants reach. A path is
/// reached when every party reaches it through one of its areas; that is
/// what [`decide`] answers for the item at that path.
pub fn areas(
    identity: &Identity,
    verb: Verb,
    domain: &str,
    type_name: &str,
    grants: &GrantSet,
) -> Vec<Vec<Area>> {
    std::iter::once(&identity.actor)
        .chain(identity.on_behalf_of.as_ref())
        .map(|party| party_areas(grants, party, verb, domain, type_name))
        .collect()
}

/// Whether `path` lies in what [`areas`] gave: in an area of every party.
pub fn within_areas(areas: &[Vec<Area>], path: &str) -> bool {
    areas
        .iter()
        .all(|party| party.iter().any(|area| area.holds(path)))
}

/// Whether `identity` reads anything in `domain`: every party it acts as
/// holds a grant of `read` whose scope reaches into that domain, whatever
/// part of it. A caller of whom this is not so is told no more about the
/// domain than about one that does not exist.
pub fn reads_in(identity: &Identity, domain: &str, grants: &GrantSet) -> bool {
    let party_reads = |party: &Party| {
        grants.held(party, Verb::Read).any(|scope| match scope {
            Scope::Tenant => true,
            Scope::Domain(other)
            | Scope::Prefix { domain: other, .. }
            | Scope::Type { domain: other, .. } => other == domain,
        })
    };
    party_reads(&identity.actor) && identity.on_behalf_of.as_ref().is_none_or(party_reads)
}

/// Whether `identity` may do `verb` to some item of `type_name`, in any
/// domain: every party it acts as holds a grant of `verb` whose scope
/// reaches such items somewhere. A type that has paths is reached by a
/// prefix too.
pub fn holds_anywhere(identity: &Identity, verb: Verb, type_name: &str, grants: &GrantSet) -> bool {
    let party_holds = |party: &Party| {
        grants.held(party, verb).any(|scope| match scope {
            Scope::Tenant | Scope::Domain(_) | Scope::Prefix { .. } => true,
            Scope::Type { name, .. } => name == type_name,
        })
    };
    party_holds(&identity.actor) && identity.on_behalf_of.as_ref().is_none_or(party_holds)
}

/// Where `identity` can reach with `verb` among the paths of `domain`,
/// for the actor and the represented party together. `path_types` are the
/// types whose items have paths: a grant of another type reaches no path.
pub fn reach(
    identity: &Identity,
    verb: Verb,
    domain: &str,
    path_types: &[&str],
    grants: &GrantSet,
) -> Reach {
    let actor = Reach::of(grants, &identity.actor, verb, domain, path_types);
    match &identity.on_behalf_of {
        Some(represented) => actor.and(&Reach::of(grants, represented, verb, domain, path_types)),
        None => actor,
    }
}
