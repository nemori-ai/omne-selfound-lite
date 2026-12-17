//! The storage composition: which backend takes which role, as data, and
//! the one pure function that says whether a composition may take effect.
//!
//! A deployment gives a [`Composition`]; each adapter publishes a
//! [`BackendDeclaration`]. [`validate`] turns the two into a [`Plan`] or
//! names the rule the composition breaks. The process assembles what the
//! plan says and nothing else, and the self-description reads the same
//! plan, so what is said to be served and what serves cannot differ. A
//! composition that is not valid never takes effect: the process does not
//! start on it.

use serde::{Deserialize, Serialize};

/// A storage role a backend can take.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The accepted batches and their receipts. Exactly one backend.
    Log,
    /// The current graph the log folds to. Exactly one backend.
    State,
    /// Media bytes by digest. At most one backend.
    Content,
    /// Products derived for retrieval. Any number, in order of preference.
    Sideband,
    /// Wrapped keys and the marks destroyed keys leave. Exactly one backend.
    Keys,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::State => "state",
            Self::Content => "content",
            Self::Sideband => "sideband",
            Self::Keys => "keys",
        }
    }

    /// The guarantees a backend must declare to take this role.
    pub fn required(self) -> &'static [Guarantee] {
        match self {
            Self::Log => &[
                Guarantee::AtomicAppend,
                Guarantee::TotalOrder,
                Guarantee::UniquePosition,
                Guarantee::EpochLease,
                Guarantee::RecordsVerbatim,
            ],
            Self::State => &[
                Guarantee::AtomicApply,
                Guarantee::ConsistentView,
                Guarantee::OrderedScan,
                Guarantee::Resettable,
            ],
            Self::Content => &[
                Guarantee::WriteOnceByDigest,
                Guarantee::VerifiedRead,
                Guarantee::MissingAndCorruptDistinct,
                Guarantee::RangeRead,
            ],
            Self::Sideband => &[],
            Self::Keys => &[
                Guarantee::KeysMadeOnce,
                Guarantee::KeysErasedWhenDestroyed,
                Guarantee::KeysThreeStates,
                Guarantee::KeysRewrappedIfUnder,
                Guarantee::KeysOrderedScan,
            ],
        }
    }
}

/// One thing a backend promises about a role it takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guarantee {
    /// Log: one append writes records, receipts and operation ids together.
    AtomicAppend,
    /// Log: the records of a tenant are totally ordered.
    TotalOrder,
    /// Log: a position is written once; the later of two writers fails.
    UniquePosition,
    /// Log: the writer holds a lease with an epoch, checked in the append.
    EpochLease,
    /// Log: a sealed record is stored and read back byte for byte.
    RecordsVerbatim,
    /// State: one apply writes its keys and the new watermark together.
    AtomicApply,
    /// State: a view is the state at one watermark.
    ConsistentView,
    /// State: keys are read one at a time or scanned in byte order, bounded.
    OrderedScan,
    /// State: it can be emptied to watermark zero and folded again.
    Resettable,
    /// Content: bytes are written once under their digest.
    WriteOnceByDigest,
    /// Content: stored bytes can be checked against their digest.
    VerifiedRead,
    /// Content: missing and corrupt are told apart.
    MissingAndCorruptDistinct,
    /// Content: bytes are read by range.
    RangeRead,
    /// Keys: a key is made only when there is none, and a group is made all
    /// or none, durable on return.
    KeysMadeOnce,
    /// Keys: a destroyed key's wrapped bytes leave the backend's files, and
    /// a permanent mark stays; it is never made again.
    KeysErasedWhenDestroyed,
    /// Keys: absent, live and destroyed are three answers.
    KeysThreeStates,
    /// Keys: a rewrap replaces a key only when it is under the master key
    /// named, in one step.
    KeysRewrappedIfUnder,
    /// Keys: subjects are scanned in the order of their names, bounded.
    KeysOrderedScan,
}

/// A way of reading a side-band backend makes possible.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    KeywordSearch,
}

/// What a capability costs where it is provided: a scan must not pass for
/// an index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cost {
    Index,
    Scan,
}

/// What one kind of backend says about itself. Published with its adapter;
/// data, no code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendDeclaration {
    /// The name a composition uses for this kind of backend.
    pub kind: &'static str,
    /// The roles it can take.
    pub roles: &'static [Role],
    /// The guarantees it keeps, over all its roles.
    pub guarantees: &'static [Guarantee],
    /// The side-band capabilities it provides, each with its cost.
    pub capabilities: &'static [(Capability, Cost)],
    /// Whether what it holds is visible to other processes on the host.
    pub shared_across_processes: bool,
    /// The roles whose conformance suite it passes.
    pub conformance: &'static [Role],
    /// The roles whose content it can purge: delete what it holds and clear
    /// any residue, or destroy the keys that seal it.
    pub purges: &'static [Role],
    /// Whether, as the log role, it declares a baseline it can keep and load.
    pub baseline: bool,
}

/// One backend a composition uses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendUse {
    /// The name the role assignments refer to it by.
    pub name: String,
    /// Which kind of backend it is: a declaration's `kind`.
    pub kind: String,
    /// Where it keeps its data, when not at the data root. A relative path
    /// is taken from the data root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Which backends take each role, by name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignments {
    #[serde(default)]
    pub log: Vec<String>,
    #[serde(default)]
    pub state: Vec<String>,
    #[serde(default)]
    pub content: Vec<String>,
    /// Side-band backends, the preferred one first.
    #[serde(default)]
    pub sideband: Vec<String>,
    #[serde(default)]
    pub keys: Vec<String>,
}

/// A storage composition as a deployment gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Composition {
    pub backends: Vec<BackendUse>,
    pub roles: Assignments,
}

impl Composition {
    /// The composition used when none is given: the file-directory backend
    /// alone takes the log, the state, the content and the keys, and there
    /// is no side-band.
    pub fn minimal() -> Self {
        let files = || vec!["files".to_owned()];
        Self {
            backends: vec![BackendUse {
                name: "files".to_owned(),
                kind: "file".to_owned(),
                path: None,
            }],
            roles: Assignments {
                log: files(),
                state: files(),
                content: files(),
                sideband: Vec::new(),
                keys: files(),
            },
        }
    }

    /// This composition with the keyword index added as a side-band, after
    /// the ones it has.
    #[must_use]
    pub fn with_keyword_index(mut self) -> Self {
        self.backends.push(BackendUse {
            name: "keywords".to_owned(),
            kind: "tantivy".to_owned(),
            path: None,
        });
        self.roles.sideband.push("keywords".to_owned());
        self
    }
}

/// The rule a composition breaks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidComposition {
    /// Two backends of the composition share a name.
    DuplicateBackend { name: String },
    /// A backend is of a kind no adapter of this program declares.
    UnknownKind { name: String, kind: String },
    /// A role is assigned to a name the composition does not list.
    UnknownBackend { role: Role, name: String },
    /// The log, the state or the keys have no backend.
    Unassigned { role: Role },
    /// The log, the state, the content or the keys have more than one
    /// backend.
    AssignedTwice { role: Role, names: Vec<String> },
    /// A backend is given a role its declaration does not include.
    RoleNotDeclared {
        role: Role,
        name: String,
        kind: String,
    },
    /// A backend is given a role without declaring a guarantee the role
    /// requires.
    GuaranteeMissing {
        role: Role,
        name: String,
        guarantee: Guarantee,
    },
    /// A backend is given a role whose conformance suite its declaration
    /// does not say it passes.
    ConformanceMissing { role: Role, name: String },
}

impl std::fmt::Display for InvalidComposition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateBackend { name } => {
                write!(f, "two backends are named `{name}`; a name is used once")
            }
            Self::UnknownKind { name, kind } => write!(
                f,
                "backend `{name}` is of kind `{kind}`, which this program has no adapter for"
            ),
            Self::UnknownBackend { role, name } => write!(
                f,
                "the {} role names backend `{name}`, which the composition does not list",
                role.name()
            ),
            Self::Unassigned { role } => write!(
                f,
                "the {} role has no backend; it needs exactly one",
                role.name()
            ),
            Self::AssignedTwice { role, names } => write!(
                f,
                "the {} role has {} backends ({}); it takes one",
                role.name(),
                names.len(),
                names.join(", ")
            ),
            Self::RoleNotDeclared { role, name, kind } => write!(
                f,
                "backend `{name}` is given the {} role, which a `{kind}` backend does not take",
                role.name()
            ),
            Self::GuaranteeMissing {
                role,
                name,
                guarantee,
            } => write!(
                f,
                "backend `{name}` is given the {} role without declaring {guarantee:?}, \
                 which the role requires",
                role.name()
            ),
            Self::ConformanceMissing { role, name } => write!(
                f,
                "backend `{name}` is given the {} role, and its declaration does not say it \
                 passes that role's conformance suite",
                role.name()
            ),
        }
    }
}

/// A backend of a plan: how the composition names it, and what its kind
/// declares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    pub name: String,
    pub path: Option<String>,
    pub declaration: BackendDeclaration,
}

impl Planned {
    pub fn kind(&self) -> &'static str {
        self.declaration.kind
    }
}

/// A composition that may take effect: one backend per role, and the
/// side-bands in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub log: Planned,
    pub state: Planned,
    /// `None`: media writes are refused by name; text is served as ever.
    pub content: Option<Planned>,
    pub sidebands: Vec<Planned>,
    pub keys: Planned,
}

impl Plan {
    /// The backends that hold content or derived copies and declare no way
    /// to purge it, by the name the composition gives them.
    pub fn without_purge(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let mut check = |planned: &Planned, role: Role| {
            if !planned.declaration.purges.contains(&role) && !names.contains(&planned.name) {
                names.push(planned.name.clone());
            }
        };
        check(&self.state, Role::State);
        if let Some(content) = &self.content {
            check(content, Role::Content);
        }
        for sideband in &self.sidebands {
            check(sideband, Role::Sideband);
        }
        names
    }

    /// What the deployment can keep of a policy's promises, less what only
    /// a tenant's log says.
    pub fn policy_facts(&self) -> engram_kernel::policy::Facts {
        engram_kernel::policy::Facts {
            without_purge: self.without_purge(),
            plaintext_at: None,
            baseline: self.log.declaration.baseline,
        }
    }

    /// The backend that provides a side-band capability: the first in the
    /// composition's order that declares it.
    pub fn provider(&self, capability: Capability) -> Option<&Planned> {
        self.sidebands.iter().find(|sideband| {
            sideband
                .declaration
                .capabilities
                .iter()
                .any(|(provided, _)| *provided == capability)
        })
    }

    /// Whether several processes may share this composition: both the log
    /// and the state are visible to other processes on the host.
    pub fn shared_across_processes(&self) -> bool {
        self.log.declaration.shared_across_processes
            && self.state.declaration.shared_across_processes
    }
}

/// Decide whether `composition` may take effect, given what the adapters of
/// this program declare. Pure: the same inputs give the same plan.
pub fn validate(
    composition: &Composition,
    declarations: &[BackendDeclaration],
) -> Result<Plan, InvalidComposition> {
    for (index, backend) in composition.backends.iter().enumerate() {
        if composition.backends[..index]
            .iter()
            .any(|earlier| earlier.name == backend.name)
        {
            return Err(InvalidComposition::DuplicateBackend {
                name: backend.name.clone(),
            });
        }
        if !declarations.iter().any(|known| known.kind == backend.kind) {
            return Err(InvalidComposition::UnknownKind {
                name: backend.name.clone(),
                kind: backend.kind.clone(),
            });
        }
    }
    let planned = |role: Role, name: &String| -> Result<Planned, InvalidComposition> {
        let unknown = || InvalidComposition::UnknownBackend {
            role,
            name: name.clone(),
        };
        let backend = composition
            .backends
            .iter()
            .find(|backend| &backend.name == name)
            .ok_or_else(unknown)?;
        let declaration = declarations
            .iter()
            .find(|known| known.kind == backend.kind)
            .ok_or_else(unknown)?;
        if !declaration.roles.contains(&role) {
            return Err(InvalidComposition::RoleNotDeclared {
                role,
                name: name.clone(),
                kind: backend.kind.clone(),
            });
        }
        if let Some(guarantee) = role
            .required()
            .iter()
            .find(|required| !declaration.guarantees.contains(required))
        {
            return Err(InvalidComposition::GuaranteeMissing {
                role,
                name: name.clone(),
                guarantee: *guarantee,
            });
        }
        if !declaration.conformance.contains(&role) {
            return Err(InvalidComposition::ConformanceMissing {
                role,
                name: name.clone(),
            });
        }
        Ok(Planned {
            name: name.clone(),
            path: backend.path.clone(),
            declaration: *declaration,
        })
    };
    // At most one backend for a role that takes one.
    let single = |role: Role, names: &[String]| -> Result<Option<Planned>, InvalidComposition> {
        match names {
            [] => Ok(None),
            [name] => planned(role, name).map(Some),
            _ => Err(InvalidComposition::AssignedTwice {
                role,
                names: names.to_vec(),
            }),
        }
    };
    let exactly_one = |role: Role, names: &[String]| {
        single(role, names)?.ok_or(InvalidComposition::Unassigned { role })
    };
    let roles = &composition.roles;
    Ok(Plan {
        log: exactly_one(Role::Log, &roles.log)?,
        state: exactly_one(Role::State, &roles.state)?,
        content: single(Role::Content, &roles.content)?,
        sidebands: roles
            .sideband
            .iter()
            .map(|name| planned(Role::Sideband, name))
            .collect::<Result<_, _>>()?,
        keys: exactly_one(Role::Keys, &roles.keys)?,
    })
}
