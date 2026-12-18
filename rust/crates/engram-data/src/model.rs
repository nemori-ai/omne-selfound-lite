//! A domain's definition and the changesets that change it.
//!
//! Every domain other than the system's keeps two kinds of system node:
//! its covenant, one node keyed [`COVENANT_KEY`] whose versions are the
//! covenant's versions, and its changesets, each a draft of the definition
//! keyed by its identifier. A changeset is open until it is activated,
//! which commits it, or abandoned; both are final. Activating one is one
//! record that declares each type of its draft, puts the covenant to its
//! constraints and policy, and puts the changeset to committed. The writer
//! judges that record against the definition the changeset was based on,
//! so the schema and the covenant read in any view are those one
//! activation left.

use std::collections::{BTreeSet, HashMap};

use engram_access::{Decision, Scope, Target as AccessTarget, Verb, Wanted, decide};
use engram_contract::{ErrorCode, ItemId, Position, TenantId, Version, Violation};
use engram_kernel::Evolving;
use engram_kernel::constraint;
use engram_kernel::evolution;
use engram_kernel::policy::{Facts, Policy};
use engram_kernel::{
    AtomicOp, Attribution, Batch, CHANGESET_TYPE, COVENANT_TYPE, Envelope, FieldValue, ItemValue,
    Schema, Target, TypeDecl, Violation as KernelViolation,
};
use serde_json::{Map, Value, json};

use crate::authorize::{Caller, in_force, no_grant};
use crate::commit::Answer;
use crate::keyring::Keyring;
use crate::keys;
use crate::ports::{LogStore, StateError, StateStore, StateView};
use crate::record::{RecordedFieldValue, RecordedSettled};
use crate::seal::read_opened;
use crate::state;
use crate::structure::{self, StructEntry};
use crate::writer::Writer;

/// The key of a domain's one covenant node.
pub const COVENANT_KEY: &str = "current";

/// How long a changeset stays open untouched when the request does not say,
/// in seconds: seven days.
pub const LIFETIME_SECONDS: u64 = 7 * 24 * 60 * 60;

/// The definition a change of it was worked out against: the domain's
/// schema version and its covenant's version, 0 before there is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Based {
    pub schema: u64,
    pub covenant: u64,
}

/// Where a changeset stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Open,
    Committed,
    Abandoned,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Committed => "committed",
            Self::Abandoned => "abandoned",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "open" => Some(Self::Open),
            "committed" => Some(Self::Committed),
            "abandoned" => Some(Self::Abandoned),
            _ => None,
        }
    }
}

/// A definition as a changeset drafts it: the types it declares, each in
/// the shape `type_define` takes, and the domain's constraints and policy
/// whole. A type the draft does not name keeps what it has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    pub types: Vec<Value>,
    pub constraints: Vec<Value>,
    pub policy: Map<String, Value>,
}

/// A domain's covenant as it stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Covenant {
    pub version: u64,
    pub constraints: Vec<Value>,
    pub policy: Map<String, Value>,
    /// The changeset whose activation made it current.
    pub changeset: Option<String>,
}

/// One changeset as it stands, or as a write will leave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changeset {
    pub id: String,
    /// The node that keeps it.
    pub item_id: ItemId,
    /// The node's latest version; the one a write of it is based on.
    pub version: Option<Version>,
    pub status: Status,
    pub base: Based,
    pub draft: Draft,
    /// When an open changeset is abandoned at its next touch, in seconds
    /// since the Unix epoch.
    pub expires_at: u64,
    /// The covenant version its activation made, once committed.
    pub covenant_version: Option<u64>,
}

impl Changeset {
    /// Whether it is open past its lifetime at `now`, in seconds since the
    /// Unix epoch: its next touch abandons it.
    pub fn expired(&self, now: u64) -> bool {
        self.status == Status::Open && now >= self.expires_at
    }
}

/// The fixed type of this name that every domain has.
fn domain_type(name: &str) -> TypeDecl {
    Schema::domain_types()
        .into_iter()
        .find(|decl| decl.name == name)
        .expect("every domain has its covenant and changeset types")
}

/// The text fields of a stored node of `decl`, by field name.
fn texts<'a>(decl: &'a TypeDecl, entry: &StructEntry) -> HashMap<&'a str, String> {
    entry
        .fields
        .iter()
        .filter_map(|field| match field {
            RecordedFieldValue::Text { field, value } => decl
                .fields
                .iter()
                .find(|declared| declared.number == *field)
                .map(|declared| (declared.name.as_str(), value.clone())),
            _ => None,
        })
        .collect()
}

fn damaged(what: &str) -> StateError {
    StateError::Corrupt(format!("a kept {what} does not read"))
}

fn json_of<T: serde::de::DeserializeOwned>(
    fields: &HashMap<&str, String>,
    name: &str,
    what: &str,
) -> Result<T, StateError> {
    let text = fields.get(name).ok_or_else(|| damaged(what))?;
    serde_json::from_str(text).map_err(|_| damaged(what))
}

fn number_of(fields: &HashMap<&str, String>, name: &str, what: &str) -> Result<u64, StateError> {
    fields
        .get(name)
        .ok_or_else(|| damaged(what))?
        .parse()
        .map_err(|_| damaged(what))
}

/// The current node of a domain type under `key`, when there is one.
async fn current(
    view: &dyn StateView,
    domain: &str,
    decl: &TypeDecl,
    key: &str,
) -> Result<Option<(ItemId, StructEntry)>, StateError> {
    let Some(item_id) = structure::node_in(view, domain, decl.number, key).await? else {
        return Ok(None);
    };
    Ok(structure::entry(view, &item_id)
        .await?
        .filter(|entry| !entry.deleted)
        .map(|entry| (item_id, entry)))
}

/// The covenant of `domain` as it stands; `None` before a changeset was
/// first activated there.
///
/// # Errors
/// The view cannot be read, or the covenant it keeps does not read.
pub async fn covenant(view: &dyn StateView, domain: &str) -> Result<Option<Covenant>, StateError> {
    let decl = domain_type(COVENANT_TYPE);
    let Some((_, entry)) = current(view, domain, &decl, COVENANT_KEY).await? else {
        return Ok(None);
    };
    let fields = texts(&decl, &entry);
    Ok(Some(Covenant {
        version: entry.version.get(),
        constraints: json_of(&fields, "constraints", "covenant")?,
        policy: json_of(&fields, "policy", "covenant")?,
        changeset: fields.get("changeset").cloned(),
    }))
}

/// The definition `domain` stands at now.
///
/// # Errors
/// The view cannot be read.
pub async fn based(view: &dyn StateView, domain: &str) -> Result<Based, StateError> {
    Ok(Based {
        schema: state::schema_version(view, domain).await?,
        covenant: covenant(view, domain)
            .await?
            .map_or(0, |covenant| covenant.version),
    })
}

/// The changeset `id` of `domain`, when there is one.
///
/// # Errors
/// The view cannot be read, or the changeset it keeps does not read.
pub async fn changeset(
    view: &dyn StateView,
    domain: &str,
    id: &str,
) -> Result<Option<Changeset>, StateError> {
    let decl = domain_type(CHANGESET_TYPE);
    let Some((item_id, entry)) = current(view, domain, &decl, id).await? else {
        return Ok(None);
    };
    let fields = texts(&decl, &entry);
    let what = "changeset";
    let status = fields
        .get("status")
        .and_then(|status| Status::parse(status))
        .ok_or_else(|| damaged(what))?;
    let covenant_version = match fields.get("covenant_version") {
        Some(version) => Some(version.parse().map_err(|_| damaged(what))?),
        None => None,
    };
    Ok(Some(Changeset {
        id: id.to_owned(),
        item_id,
        version: Some(entry.version),
        status,
        base: Based {
            schema: number_of(&fields, "base_schema", what)?,
            covenant: number_of(&fields, "base_covenant", what)?,
        },
        draft: Draft {
            types: json_of(&fields, "types", what)?,
            constraints: json_of(&fields, "constraints", what)?,
            policy: json_of(&fields, "policy", what)?,
        },
        expires_at: number_of(&fields, "expires_at", what)?,
        covenant_version,
    }))
}

/// The payload of a `node_put` with these text fields; a field without a
/// value is left out.
fn node_payload(fields: &[(&str, Option<String>)]) -> Value {
    let fields: Vec<Value> = fields
        .iter()
        .filter_map(|(name, value)| {
            value
                .as_ref()
                .map(|value| json!({"type": "text", "name": name, "value": value}))
        })
        .collect();
    json!({"form": "node", "fields": fields})
}

fn text(value: &impl serde::Serialize) -> String {
    serde_json::to_string(value).expect("a JSON value serialises")
}

/// The envelope that leaves `changeset` as it says, based on the version
/// it says it stands at; a changeset without one is new.
pub fn changeset_put(changeset: &Changeset, attribution: Attribution) -> Envelope {
    let Changeset {
        id,
        item_id,
        version,
        status,
        base,
        draft,
        expires_at,
        covenant_version,
    } = changeset;
    Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: CHANGESET_TYPE.to_owned(),
            key: id.clone(),
            item_id: item_id.clone(),
        },
        payload: node_payload(&[
            ("status", Some(status.as_str().to_owned())),
            ("base_schema", Some(base.schema.to_string())),
            ("base_covenant", Some(base.covenant.to_string())),
            ("types", Some(text(&draft.types))),
            ("constraints", Some(text(&draft.constraints))),
            ("policy", Some(text(&draft.policy))),
            ("expires_at", Some(expires_at.to_string())),
            (
                "covenant_version",
                covenant_version.map(|version| version.to_string()),
            ),
        ]),
        based_on: version.clone(),
        attribution,
    }
}

/// The declaration of one type a draft names, as `type_define` makes it.
fn declaration(draft: &Value, attribution: Attribution) -> Option<Envelope> {
    let draft = draft.as_object()?;
    let name = draft.get("name")?.as_str()?.to_owned();
    let part = |key: &str| draft.get(key).cloned().unwrap_or_else(|| json!([]));
    Some(Envelope {
        kind: "type_declare".to_owned(),
        target: Target::Type { name },
        payload: json!({
            "form": "type",
            "kind": draft.get("kind").cloned().unwrap_or(Value::Null),
            "fields": part("fields"),
            "from": part("from"),
            "to": part("to"),
        }),
        based_on: None,
        attribution,
    })
}

/// The one batch that activates `changeset`: a declaration of each type of
/// its draft, the covenant put to its constraints and policy and naming
/// it, and the changeset put to committed at the covenant version that
/// makes. `covenant` is the node the covenant is kept in when there is
/// none yet. `None` when a type of the draft has no name.
pub fn activation(
    changeset: &Changeset,
    covenant: ItemId,
    attribution: &Attribution,
) -> Option<Batch> {
    let mut envelopes = changeset
        .draft
        .types
        .iter()
        .map(|draft| declaration(draft, attribution.clone()))
        .collect::<Option<Vec<_>>>()?;
    envelopes.push(Envelope {
        kind: "node_put".to_owned(),
        target: Target::Key {
            node_type: COVENANT_TYPE.to_owned(),
            key: COVENANT_KEY.to_owned(),
            item_id: covenant,
        },
        payload: node_payload(&[
            ("constraints", Some(text(&changeset.draft.constraints))),
            ("policy", Some(text(&changeset.draft.policy))),
            ("changeset", Some(changeset.id.clone())),
        ]),
        based_on: None,
        attribution: attribution.clone(),
    });
    let committed = Changeset {
        status: Status::Committed,
        covenant_version: Some(changeset.base.covenant + 1),
        ..changeset.clone()
    };
    envelopes.push(changeset_put(&committed, attribution.clone()));
    Some(Batch { envelopes })
}

/// What a request asks of a changeset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asked {
    Propose,
    DryRun,
    Activate,
    Abandon,
}

/// What a request does to a changeset in a state: the changeset table of
/// the model governance page, less expiry, which a touch settles first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Write what was asked.
    Write,
    /// Answer the change that closed it again: activating a committed
    /// changeset, abandoning an abandoned one.
    Again,
    /// Refuse: it is closed.
    Closed,
}

const fn step(status: Status, asked: Asked) -> Step {
    match (status, asked) {
        (Status::Open, _) => Step::Write,
        (Status::Committed, Asked::Activate) | (Status::Abandoned, Asked::Abandon) => Step::Again,
        (Status::Committed | Status::Abandoned, _) => Step::Closed,
    }
}

/// When a proposed draft takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Apply {
    /// When its changeset is activated.
    OnActivation,
    /// At once, when the kernel accepts it as it is; otherwise the
    /// changeset stays open.
    IfRelaxing,
}

/// How a change of a domain's definition came out.
#[derive(Clone, Debug)]
pub enum Changed {
    /// The changeset is open with the draft, from `position` on; activating
    /// it would change the definition as `classification` says, which is
    /// absent when the draft's types cannot be declared.
    Proposed {
        changeset: String,
        position: Position,
        classification: Option<evolution::Classification>,
    },
    /// The changeset's draft is the definition from `position` on, at these
    /// versions. Activating it again answers the same.
    Activated {
        changeset: String,
        position: Position,
        schema_version: u64,
        covenant_version: u64,
    },
    /// The changeset was closed at `position`.
    Abandoned {
        changeset: String,
        position: Position,
    },
    /// The draft was not activated: the violations say why. The changeset
    /// stays open as it stands from `position` on.
    Rejected {
        changeset: String,
        position: Position,
        violations: Vec<Violation>,
    },
}

/// What activating an open changeset would do, worked out without writing
/// anything: how it changes the definition, and what of what stands the
/// new definition refuses. Nothing is judged for a change that only
/// relaxes.
#[derive(Debug)]
pub struct DryRun {
    pub changeset: String,
    pub classification: evolution::Classification,
    pub found: Found,
    /// The types whose standing values the new definition judges.
    pub judged: Vec<String>,
    /// The projections that would have to be rebuilt. None does in this
    /// deployment: the keyword index holds texts, which a definition does
    /// not change.
    pub rebuild: Vec<String>,
}

/// Why a change of a domain's definition was refused: `stale`,
/// `changeset_closed`, `not_found`, `no_grant`, or what the writer said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub code: ErrorCode,
    pub message: String,
}

impl Refused {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn unreadable(error: &impl std::fmt::Debug) -> Self {
        Self::new(
            ErrorCode::Maintenance,
            format!("the domain's definition cannot be read: {error:?}"),
        )
    }
}

/// What changing a domain's definition works with: the tenant's writer,
/// state and log, and who asks when.
pub struct Governing<'a> {
    pub tenant: &'a TenantId,
    pub writer: &'a Writer,
    pub states: &'a dyn StateStore,
    pub log: &'a dyn LogStore,
    /// The keys the log's records are opened with.
    pub keyring: &'a Keyring,
    pub domain: &'a str,
    pub caller: &'a Caller,
    /// Who asked and why, as each envelope records it.
    pub attribution: Attribution,
    /// The time the request is judged at, in seconds since the Unix epoch.
    pub now: u64,
    /// What the deployment can keep of a promise a policy makes.
    pub facts: Facts,
}

// The stores are trait objects with no Debug of their own.
impl std::fmt::Debug for Governing<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Governing")
            .field("domain", &self.domain)
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

/// A draft assessed against the definition that stands.
struct Assessed {
    classification: evolution::Classification,
    /// The schema that stands, and the one the draft would leave.
    standing: Schema,
    schema: Schema,
    covenant: constraint::Covenant,
}

/// Whether a change takes nothing away: what stands needs no checking.
fn relaxes(classification: &evolution::Classification) -> bool {
    matches!(
        classification.class,
        evolution::Class::Relaxing | evolution::Class::Equivalent
    )
}

/// Why a draft asked to apply if it relaxes is left open: what it changes
/// beyond relaxing.
fn not_relaxing(classification: &evolution::Classification) -> Violation {
    let causes: Vec<String> = classification
        .causes
        .iter()
        .filter(|cause| cause.class != evolution::Class::Relaxing)
        .map(|cause| {
            format!(
                "{} ({}: {})",
                cause.element,
                cause.class.as_str(),
                cause.change
            )
        })
        .collect();
    Violation {
        code: ErrorCode::EvolutionNotRelaxing,
        message: format!(
            "the draft is {}, not relaxing: {}; activate its changeset to have what stands \
             checked",
            classification.class.as_str(),
            causes.join(", ")
        ),
        path: None,
        element: None,
        details: std::collections::HashMap::new(),
        layer: None,
        rule: None,
        severity: None,
        aggregation_key: None,
    }
}

/// The schema version a batch's receipt says it left, when it declared a
/// type.
fn schema_after(settled: &[RecordedSettled]) -> Option<u64> {
    settled
        .iter()
        .filter_map(|settled| match settled {
            RecordedSettled::Type { schema_version, .. } => Some(*schema_version),
            RecordedSettled::Item { .. } => None,
        })
        .max()
}

impl Governing<'_> {
    async fn view(&self) -> Result<Box<dyn StateView>, Refused> {
        self.states
            .view(self.tenant)
            .await
            .map_err(|error| Refused::unreadable(&error))
    }

    /// Where the state stands now.
    ///
    /// # Errors
    /// The state cannot be read.
    pub async fn position(&self) -> Result<Position, Refused> {
        Ok(self.view().await?.watermark())
    }

    fn minted(&self) -> Result<ItemId, Refused> {
        ItemId::try_from(self.writer.mint_item_id())
            .map_err(|_| Refused::new(ErrorCode::Internal, "a minted identifier is malformed"))
    }

    /// Refuse a caller who may not define the domain, before anything is
    /// said about its changesets.
    async fn may_define(&self, view: &dyn StateView) -> Result<(), Refused> {
        let grants = in_force(view, self.caller)
            .await
            .map_err(|error| Refused::unreadable(&error))?;
        let wanted = Wanted::Act {
            verb: Verb::Define,
            at: AccessTarget::Scope(Scope::Domain(self.domain.to_owned())),
        };
        match decide(&self.caller.identity, &wanted, &grants) {
            Decision::Allowed => Ok(()),
            Decision::Refused(missing) => Err(Refused::new(
                ErrorCode::NoGrant,
                no_grant(&self.caller.identity, &missing, &grants),
            )),
        }
    }

    /// The changeset `id` as it stands, after the caller is found to define
    /// the domain.
    async fn read(&self, id: &str) -> Result<(Changeset, Position), Refused> {
        let view = self.view().await?;
        let view = view.as_ref();
        self.may_define(view).await?;
        let found = changeset(view, self.domain, id)
            .await
            .map_err(|error| Refused::unreadable(&error))?
            .ok_or_else(|| {
                Refused::new(
                    ErrorCode::NotFound,
                    format!("there is no changeset `{id}` in `{}`", self.domain),
                )
            })?;
        let version = found
            .version
            .clone()
            .unwrap_or_else(|| Version::from(std::num::NonZeroU64::MIN));
        let position = structure::row(view, &found.item_id, &version)
            .await
            .map_err(|error| Refused::unreadable(&error))?
            .map_or_else(|| view.watermark(), |row| row.position);
        Ok((found, position))
    }

    /// The changeset `id` as a touch finds it: one open past its lifetime
    /// is first abandoned, with a record of its own.
    async fn touch(&self, id: &str) -> Result<(Changeset, Position), Refused> {
        let (found, position) = self.read(id).await?;
        if !found.expired(self.now) {
            return Ok((found, position));
        }
        let closed = Changeset {
            status: Status::Abandoned,
            ..found
        };
        let batch = Batch {
            envelopes: vec![changeset_put(&closed, self.attribution.clone())],
        };
        let answer = self.govern(None, &batch).await;
        if moved(&answer) {
            // Another call moved it first: as it stands now.
            return self.read(id).await;
        }
        let position = written(answer)?;
        Ok((closed, position))
    }

    async fn govern(&self, based: Option<Based>, batch: &Batch) -> Answer {
        self.writer
            .govern_in(self.domain, based, batch, self.caller)
            .await
    }

    /// What registration says of each guard of `draft`, judged against the
    /// domain's types as the draft would leave them.
    ///
    /// # Errors
    /// `invalid_request` naming each constraint that cannot be registered
    /// and why.
    pub async fn checks(&self, draft: &Draft) -> Result<Vec<constraint::Check>, Refused> {
        let view = self.view().await?;
        let schema = state::schema(view.as_ref(), self.domain)
            .await
            .map_err(|error| Refused::unreadable(&error))?;
        let types = drafted_types(&schema, &draft.types);
        let names: Vec<&str> = types.iter().map(|decl| decl.name.as_str()).collect();
        let plaintext_at = plaintext_through(self.log, self.tenant)
            .await
            .map_err(|error| Refused::unreadable(&error))?;
        let mut facts = self.facts.clone();
        facts.plaintext_at = plaintext_at;
        Policy::parse(&draft.policy)
            .and_then(|policy| policy.check(&names, &facts))
            .map_err(|refusal| Refused::new(refusal.code, refusal.message))?;
        constraint::compile(&draft.constraints, &drafted_types(&schema, &draft.types))
            .map(|(_, checks)| checks)
            .map_err(|problems| {
                Refused::new(
                    ErrorCode::InvalidRequest,
                    format!(
                        "the draft's constraints cannot be registered: {}",
                        problems_said(&problems)
                    ),
                )
            })
    }

    /// How `draft` changes the definition that stands, with the schema
    /// before and after it and the covenant it would put. Inside, what keeps
    /// the draft from being declared or registered.
    async fn assess(
        &self,
        view: &dyn StateView,
        draft: &Draft,
    ) -> Result<Result<Assessed, Refused>, Refused> {
        let unreadable = |error: StateError| Refused::unreadable(&error);
        let standing = state::schema(view, self.domain).await.map_err(unreadable)?;
        let kept = covenant(view, self.domain).await.map_err(unreadable)?;
        let Some(envelopes) = draft
            .types
            .iter()
            .map(|drafted| declaration(drafted, self.attribution.clone()))
            .collect::<Option<Vec<Envelope>>>()
        else {
            return Ok(Err(Refused::new(
                ErrorCode::InvalidRequest,
                "every type of a draft has a name",
            )));
        };
        let schema = match evolution::declared(&standing, &envelopes, Evolving::MayTighten) {
            Ok(schema) => schema,
            Err(refused) => {
                let said: Vec<String> = refused
                    .iter()
                    .map(|violation| violation.message.clone())
                    .collect();
                return Ok(Err(Refused::new(
                    refused
                        .first()
                        .map_or(ErrorCode::InvalidRequest, |violation| violation.code),
                    format!("the draft's types cannot be declared: {}", said.join("; ")),
                )));
            }
        };
        let compiled = match constraint::compile(&draft.constraints, &domain_types(&schema)) {
            Ok((compiled, _)) => compiled,
            Err(problems) => {
                return Ok(Err(Refused::new(
                    ErrorCode::InvalidRequest,
                    format!(
                        "the draft's constraints cannot be registered: {}",
                        problems_said(&problems)
                    ),
                )));
            }
        };
        let decls = |values: &[Value]| -> Vec<constraint::ConstraintDecl> {
            values
                .iter()
                .filter_map(|value| serde_json::from_value(value.clone()).ok())
                .collect()
        };
        let (was, stands) = (
            decls(
                kept.as_ref()
                    .map_or(&[][..], |kept| kept.constraints.as_slice()),
            ),
            decls(&draft.constraints),
        );
        let policy_of = |value: &Map<String, Value>| {
            Policy::parse(value).map_err(|refusal| Refused::new(refusal.code, refusal.message))
        };
        let was_policy = match &kept {
            Some(kept) => policy_of(&kept.policy)?,
            None => Policy::default(),
        };
        let policy = match policy_of(&draft.policy) {
            Ok(policy) => policy,
            Err(refused) => return Ok(Err(refused)),
        };
        let classification = evolution::classify(
            &evolution::Definition {
                types: &domain_types(&standing),
                constraints: &was,
                policy: &was_policy,
            },
            &evolution::Definition {
                types: &domain_types(&schema),
                constraints: &stands,
                policy: &policy,
            },
        );
        Ok(Ok(Assessed {
            classification,
            standing,
            schema,
            covenant: compiled,
        }))
    }

    /// Work out what activating the open changeset `id` would do, writing
    /// nothing but the abandonment of one past its lifetime.
    ///
    /// # Errors
    /// `changeset_closed` for a committed or abandoned changeset, and what
    /// [`Refused`] lists.
    pub async fn dry_run(&self, id: &str) -> Result<DryRun, Refused> {
        let (found, _) = self.touch(id).await?;
        if step(found.status, Asked::DryRun) != Step::Write {
            return Err(closed(&found));
        }
        let view = self.view().await?;
        let view = view.as_ref();
        let Assessed {
            classification,
            standing,
            schema,
            covenant,
        } = self.assess(view, &found.draft).await??;
        let relaxes = relaxes(&classification);
        let renewed = renewed(
            &covenant_of(view, self.domain)
                .await
                .map_err(|error| Refused::unreadable(&error))?,
            &found.draft.constraints,
        );
        let found_now = if relaxes {
            Found::default()
        } else {
            judged(
                view,
                self.domain,
                &standing,
                &schema,
                &covenant,
                &renewed,
                Some(DRY_RUN_LIMIT),
            )
            .await
            .map_err(|error| Refused::unreadable(&error))?
        };
        let judged_types = if relaxes {
            Vec::new()
        } else {
            domain_types(&schema)
                .into_iter()
                // A type a new constraint names has that guard or shape in
                // the draft's covenant, so renewed is enough.
                .filter(|decl| {
                    standing
                        .types
                        .iter()
                        .any(|known| known.number == decl.number && known != decl)
                        || renewed.contains(&decl.name)
                })
                .map(|decl| decl.name)
                .collect()
        };
        Ok(DryRun {
            changeset: found.id,
            classification,
            found: found_now,
            judged: judged_types,
            rebuild: Vec::new(),
        })
    }

    /// Open a changeset with `draft`, or, with `id`, replace the draft of
    /// that open changeset; either way it is based on the definition as it
    /// stands and lives `lifetime` seconds from now. With
    /// [`Apply::IfRelaxing`], a draft the kernel accepts as it is is
    /// activated at once, without passing through open; one it does not is
    /// left open and answered with the violations.
    ///
    /// # Errors
    /// `changeset_closed` for a committed or abandoned changeset, and what
    /// [`Refused`] lists.
    pub async fn propose(
        &self,
        id: Option<&str>,
        draft: Draft,
        lifetime: u64,
        apply: Apply,
    ) -> Result<Changed, Refused> {
        let standing = if let Some(id) = id {
            let (found, _) = self.touch(id).await?;
            if step(found.status, Asked::Propose) != Step::Write {
                return Err(closed(&found));
            }
            Some(found)
        } else {
            let view = self.view().await?;
            self.may_define(view.as_ref()).await?;
            None
        };
        // A draft whose constraints cannot be registered changes nothing.
        self.checks(&draft).await?;
        let (base, classification) = {
            let view = self.view().await?;
            let base = based(view.as_ref(), self.domain)
                .await
                .map_err(|error| Refused::unreadable(&error))?;
            // A draft whose types cannot be declared is kept all the same;
            // its activation names what is wrong with it.
            let classification = self
                .assess(view.as_ref(), &draft)
                .await?
                .ok()
                .map(|assessed| assessed.classification);
            (base, classification)
        };
        let (id, item_id, version) = if let Some(found) = standing {
            (found.id, found.item_id, found.version)
        } else {
            let item_id = self.minted()?;
            (item_id.to_string(), item_id, None)
        };
        let changeset = Changeset {
            id,
            item_id,
            version,
            status: Status::Open,
            base,
            draft,
            expires_at: self.now.saturating_add(lifetime),
            covenant_version: None,
        };
        let violations = match (apply, &classification) {
            // A draft that does more than relax waits for its activation,
            // which checks what stands.
            (Apply::IfRelaxing, Some(classification)) if !relaxes(classification) => {
                Some(vec![not_relaxing(classification)])
            }
            (Apply::IfRelaxing, _) => match self.activate_as(&changeset).await? {
                Err(violations) => Some(violations),
                Ok(activated) => return Ok(activated),
            },
            (Apply::OnActivation, _) => None,
        };
        let batch = Batch {
            envelopes: vec![changeset_put(&changeset, self.attribution.clone())],
        };
        let position = written(self.govern(None, &batch).await)?;
        Ok(match violations {
            Some(violations) => Changed::Rejected {
                changeset: changeset.id,
                position,
                violations,
            },
            None => Changed::Proposed {
                changeset: changeset.id,
                position,
                classification,
            },
        })
    }

    /// Make the open changeset `id`'s draft the definition, while the
    /// definition it was based on still stands. Activating a committed one
    /// answers its activation again.
    ///
    /// # Errors
    /// `stale` when the definition moved since the draft was based on it,
    /// `changeset_closed` for an abandoned changeset, and what [`Refused`]
    /// lists.
    pub async fn activate(&self, id: &str) -> Result<Changed, Refused> {
        let (found, position) = self.touch(id).await?;
        match step(found.status, Asked::Activate) {
            Step::Write => Ok(self
                .activate_as(&found)
                .await?
                .unwrap_or_else(|violations| Changed::Rejected {
                    changeset: found.id,
                    position,
                    violations,
                })),
            Step::Again => self.activated(&found, position).await,
            Step::Closed => Err(closed(&found)),
        }
    }

    /// Close the open changeset `id`. Abandoning an abandoned one answers
    /// where it was closed.
    ///
    /// # Errors
    /// `changeset_closed` for a committed changeset, and what [`Refused`]
    /// lists.
    pub async fn abandon(&self, id: &str) -> Result<Changed, Refused> {
        // A request that moved the changeset between the read and the
        // write is answered as the changeset then stands; a second such
        // move is refused as the conflict it is.
        let mut tries = 0;
        loop {
            let (found, position) = self.touch(id).await?;
            match step(found.status, Asked::Abandon) {
                Step::Again => {
                    return Ok(Changed::Abandoned {
                        changeset: found.id,
                        position,
                    });
                }
                Step::Closed => return Err(closed(&found)),
                Step::Write => {}
            }
            let closing = Changeset {
                status: Status::Abandoned,
                ..found
            };
            let batch = Batch {
                envelopes: vec![changeset_put(&closing, self.attribution.clone())],
            };
            let answer = self.govern(None, &batch).await;
            if moved(&answer) && tries == 0 {
                tries += 1;
                continue;
            }
            return Ok(Changed::Abandoned {
                changeset: closing.id,
                position: written(answer)?,
            });
        }
    }

    /// Activate `changeset` as it is given: one record, judged against the
    /// definition it was based on. `Err` inside holds the violations the
    /// kernel refused the draft with.
    async fn activate_as(
        &self,
        changeset: &Changeset,
    ) -> Result<Result<Changed, Vec<Violation>>, Refused> {
        let batch = activation(changeset, self.minted()?, &self.attribution).ok_or_else(|| {
            Refused::new(
                ErrorCode::InvalidRequest,
                "every type of a draft has a name",
            )
        })?;
        match self.govern(Some(changeset.base), &batch).await {
            Answer::Applied { receipt, .. } => Ok(Ok(Changed::Activated {
                changeset: changeset.id.clone(),
                position: receipt.position,
                schema_version: schema_after(&receipt.settled).unwrap_or(changeset.base.schema),
                covenant_version: changeset.base.covenant + 1,
            })),
            // The changeset moved since it was read, or the definition did:
            // one activated or abandoned meanwhile answers as it now stands;
            // otherwise the refusal stands.
            answer @ (Answer::Conflict { .. } | Answer::Rejected { .. })
                if changeset.version.is_some()
                    && (moved(&answer) || matches!(answer, Answer::Conflict { .. })) =>
            {
                let (now, position) = self.read(&changeset.id).await?;
                match now.status {
                    Status::Committed => self.activated(&now, position).await.map(Ok),
                    Status::Abandoned => Err(closed(&now)),
                    Status::Open => match answer {
                        Answer::Rejected { violations } => Ok(Err(violations)),
                        Answer::Conflict { code, message, .. } => Err(Refused::new(code, message)),
                        _ => unreachable!("matched as a conflict or a rejection"),
                    },
                }
            }
            Answer::Rejected { violations } => Ok(Err(violations)),
            Answer::Conflict { code, message, .. } => Err(Refused::new(code, message)),
            answer => written(answer).and_then(|_| {
                Err(Refused::new(
                    ErrorCode::Internal,
                    "an activation was answered without a record",
                ))
            }),
        }
    }

    /// The activation of a committed changeset, answered again: where it
    /// was committed and the versions that record left.
    async fn activated(
        &self,
        changeset: &Changeset,
        position: Position,
    ) -> Result<Changed, Refused> {
        let records = read_opened(self.log, self.tenant, position.clone(), 1, self.keyring)
            .await
            .map_err(|error| Refused::unreadable(&error))?;
        let schema_version = records
            .first()
            .and_then(|opened| schema_after(&opened.record.receipt.settled))
            .unwrap_or(changeset.base.schema);
        let covenant_version = changeset.covenant_version.ok_or_else(|| {
            Refused::new(
                ErrorCode::Maintenance,
                format!(
                    "the committed changeset `{}` keeps no covenant version",
                    changeset.id
                ),
            )
        })?;
        Ok(Changed::Activated {
            changeset: changeset.id.clone(),
            position,
            schema_version,
            covenant_version,
        })
    }
}

/// The most records one step of the scan for a record kept in the clear
/// reads.
const PLAINTEXT_PAGE: u64 = 256;

/// The last position in the tenant's log of a record written in an older
/// format that keeps content in the clear; `None` when every record seals
/// its content. The records of older formats precede the sealed ones, so
/// the scan starts at the head and works back a page at a time.
async fn plaintext_through(
    log: &dyn LogStore,
    tenant: &TenantId,
) -> Result<Option<u64>, crate::ports::LogError> {
    let head = log.head(tenant).await?.0;
    let mut end = head;
    while end >= 1 {
        let start = end.saturating_sub(PLAINTEXT_PAGE - 1).max(1);
        let limit = usize::try_from(end - start + 1).unwrap_or(usize::MAX);
        let records = log.read(tenant, Position::from(start), limit).await?;
        if let Some(record) = records
            .iter()
            .rev()
            .find(|record| record.format() < crate::seal::WRITTEN_FORMAT)
        {
            return Ok(Some(record.position().0));
        }
        if start == 1 {
            break;
        }
        end = start - 1;
    }
    Ok(None)
}

/// Whether a write of a changeset was refused because another call moved
/// it first: the version it was based on is no longer current.
fn moved(answer: &Answer) -> bool {
    matches!(answer, Answer::Rejected { violations }
        if violations.iter().any(|violation| violation.code == ErrorCode::VersionConflict))
}

fn closed(changeset: &Changeset) -> Refused {
    Refused::new(
        ErrorCode::ChangesetClosed,
        format!(
            "changeset `{}` is {}",
            changeset.id,
            changeset.status.as_str()
        ),
    )
}

/// Where a write landed, or why it did not.
fn written(answer: Answer) -> Result<Position, Refused> {
    match answer {
        Answer::Applied { receipt, .. } | Answer::Replayed { receipt } => Ok(receipt.position),
        Answer::Unchanged { position, .. } => Ok(position),
        Answer::Rejected { violations } => Err(violations.into_iter().next().map_or_else(
            || Refused::new(ErrorCode::InvalidRequest, "the change was refused"),
            |violation| Refused::new(violation.code, violation.message),
        )),
        Answer::Conflict { code, message, .. } | Answer::NotServable { code, message } => {
            Err(Refused::new(code, message))
        }
        Answer::NoGrant { message } => Err(Refused::new(ErrorCode::NoGrant, message)),
    }
}

/// The types of `schema` a covenant is compiled against: the domain's
/// own, not the system's.
pub fn domain_types(schema: &Schema) -> Vec<TypeDecl> {
    schema
        .types
        .iter()
        .filter(|decl| !engram_kernel::reserved_name(&decl.name))
        .cloned()
        .collect()
}

/// The domain's types as a draft would leave them, for compiling the
/// draft's constraints before it is activated: a drafted type keeps the
/// number it has, a new one takes the next, and edge ends are found by
/// name among them and the built-in types. Fields are not carried; no
/// constraint is registered by them.
fn drafted_types(schema: &Schema, drafted: &[Value]) -> Vec<TypeDecl> {
    let mut types = domain_types(schema);
    let mut next = schema.next_type;
    let named = |value: &Value| value.get("name").and_then(Value::as_str).map(str::to_owned);
    for draft in drafted {
        let Some(name) = named(draft) else { continue };
        let kind = match draft.get("kind").and_then(Value::as_str) {
            Some("node") => engram_kernel::TypeKind::Node,
            Some("edge") => engram_kernel::TypeKind::Edge,
            _ => continue,
        };
        let number = types.iter().find(|known| known.name == name).map_or_else(
            || {
                next += 1;
                next - 1
            },
            |known| known.number,
        );
        types.retain(|known| known.name != name);
        types.push(TypeDecl {
            number,
            kind,
            name,
            fields: Vec::new(),
            from: Vec::new(),
            to: Vec::new(),
        });
    }
    let numbers: Vec<(String, u64)> = engram_kernel::BUILT_IN
        .iter()
        .map(|(name, number)| ((*name).to_owned(), *number))
        .chain(types.iter().map(|decl| (decl.name.clone(), decl.number)))
        .collect();
    let ends = |draft: &Value, side: &str| -> Vec<u64> {
        draft
            .get(side)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|end| {
                numbers
                    .iter()
                    .find(|(name, _)| name == end)
                    .map(|(_, n)| *n)
            })
            .collect()
    };
    for draft in drafted {
        let Some(name) = named(draft) else { continue };
        if let Some(decl) = types.iter_mut().find(|decl| decl.name == name) {
            decl.from = ends(draft, "from");
            decl.to = ends(draft, "to");
        }
    }
    types
}

/// Compile a covenant's constraints for a domain of `schema`.
///
/// # Errors
/// What keeps each constraint that cannot be registered from it.
pub fn compiled(
    constraints: &[Value],
    schema: &Schema,
) -> Result<(constraint::Covenant, Vec<constraint::Check>), Vec<constraint::Problem>> {
    constraint::compile(constraints, &domain_types(schema))
}

/// The problems of a draft's constraints, said in one sentence each.
pub fn problems_said(problems: &[constraint::Problem]) -> String {
    problems
        .iter()
        .map(|problem| {
            format!(
                "`{}`: {}: {}",
                problem.constraint, problem.rule, problem.message
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The covenant that stands in `domain`, compiled against its schema, and
/// its policy: the empty ones before a changeset was first activated there.
///
/// # Errors
/// The view cannot be read, or the covenant kept there does not compile.
pub async fn standing(
    view: &dyn StateView,
    domain: &str,
) -> Result<(u64, constraint::Covenant, Policy), StateError> {
    let Some(kept) = covenant(view, domain).await? else {
        return Ok((0, constraint::Covenant::default(), Policy::default()));
    };
    let schema = state::schema(view, domain).await?;
    let (compiled, _) = compiled(&kept.constraints, &schema).map_err(|problems| {
        StateError::Corrupt(format!(
            "the covenant of `{domain}` does not compile: {}",
            problems_said(&problems)
        ))
    })?;
    let policy = Policy::parse(&kept.policy).map_err(|refusal| {
        StateError::Corrupt(format!(
            "the policy of `{domain}` does not read: {}",
            refusal.message
        ))
    })?;
    Ok((kept.version, compiled, policy))
}

/// The covenant a batch puts in its domain, when it puts one: the
/// constraints of its covenant node.
fn put_by(effects: &[AtomicOp]) -> Option<Result<Vec<Value>, String>> {
    let decl = domain_type(COVENANT_TYPE);
    let field = decl
        .fields
        .iter()
        .find(|field| field.name == "constraints")?
        .number;
    effects.iter().find_map(|effect| match effect {
        AtomicOp::PutStruct {
            value:
                ItemValue::Node {
                    type_number,
                    key,
                    fields,
                    ..
                },
            ..
        } if *type_number == decl.number && key == COVENANT_KEY => {
            let text = fields.iter().find_map(|(number, value)| match value {
                FieldValue::Text(text) if *number == field => Some(text.as_str()),
                _ => None,
            });
            Some(
                text.ok_or_else(|| "the covenant puts no constraints".to_owned())
                    .and_then(|text| {
                        serde_json::from_str(text)
                            .map_err(|error| format!("the constraints do not read: {error}"))
                    }),
            )
        }
        _ => None,
    })
}

/// The schema of `domain` once `effects` declared their types.
async fn schema_declared(
    view: &dyn StateView,
    domain: &str,
    effects: &[AtomicOp],
) -> Result<Schema, StateError> {
    let mut schema = state::schema(view, domain).await?;
    for effect in effects {
        if let AtomicOp::PutType { decl, .. } = effect {
            schema.types.retain(|kept| kept.number != decl.number);
            schema.types.push(decl.clone());
        }
    }
    Ok(schema)
}

fn violation(code: ErrorCode, message: String) -> KernelViolation {
    KernelViolation {
        index: 0,
        code,
        path: None,
        message,
        details: Vec::new(),
        rule: None,
    }
}

/// How many standing values a dry run judges before it says it is partial.
pub const DRY_RUN_LIMIT: u64 = 10_000;

/// What a definition finds in what stands: the error violations of the
/// values it judged, how many it judged, and whether it stopped at its
/// limit before judging them all.
#[derive(Debug, Default)]
pub struct Found {
    pub violations: Vec<KernelViolation>,
    pub checked: u64,
    pub partial: bool,
}

impl Found {
    /// How many values the violations are of: those of one value count
    /// once; one that names no value, a shape's over the edges together,
    /// counts on its own.
    pub fn nonconforming(&self) -> u64 {
        let mut named = BTreeSet::new();
        let mut unnamed = 0_u64;
        for violation in &self.violations {
            match violation.details.iter().find(|(key, _)| key == "item_id") {
                Some((_, item_id)) => {
                    named.insert(item_id.as_str());
                }
                None => unnamed += 1,
            }
        }
        u64::try_from(named.len())
            .unwrap_or(u64::MAX)
            .saturating_add(unnamed)
    }

    /// Whether one more value may be judged; past the limit the scan is
    /// partial.
    fn admit(&mut self, limit: Option<u64>) -> bool {
        if limit.is_some_and(|limit| self.checked >= limit) {
            self.partial = true;
            return false;
        }
        self.checked += 1;
        true
    }

    fn keep(&mut self, mut broken: KernelViolation, item_id: &ItemId, key: Option<&String>) {
        let error = broken
            .rule
            .as_ref()
            .is_none_or(|rule| rule.severity == constraint::Severity::Error);
        if !error {
            return;
        }
        broken
            .details
            .push(("item_id".to_owned(), item_id.as_str().to_owned()));
        if let Some(key) = key {
            broken.details.push(("key".to_owned(), key.clone()));
        }
        self.violations.push(broken);
    }
}

/// Whether what stands in `domain` keeps the definition a governing batch
/// leaves: the values of each type whose declaration it changes, judged
/// against the new declaration; the values of each guarded type, judged as
/// a write of them would be; and the edges of each shaped type as they
/// stand. Nothing when the batch puts no covenant.
///
/// # Errors
/// The view cannot be read.
pub async fn conformance(
    view: &dyn StateView,
    domain: &str,
    effects: &[AtomicOp],
) -> Result<Vec<KernelViolation>, StateError> {
    let Some(constraints) = put_by(effects) else {
        return Ok(Vec::new());
    };
    let constraints = match constraints {
        Ok(constraints) => constraints,
        Err(message) => return Ok(vec![violation(ErrorCode::InvalidRequest, message)]),
    };
    let standing = state::schema(view, domain).await?;
    let schema = schema_declared(view, domain, effects).await?;
    let covenant = match compiled(&constraints, &schema) {
        Ok((covenant, _)) => covenant,
        Err(problems) => {
            return Ok(vec![violation(
                ErrorCode::InvalidRequest,
                problems_said(&problems),
            )]);
        }
    };
    let was = covenant_of(view, domain).await?;
    let renewed = renewed(&was, &constraints);
    Ok(
        judged(view, domain, &standing, &schema, &covenant, &renewed, None)
            .await?
            .violations,
    )
}

/// The constraints that stand in `domain`: none before its first
/// activation.
async fn covenant_of(view: &dyn StateView, domain: &str) -> Result<Vec<Value>, StateError> {
    Ok(covenant(view, domain)
        .await?
        .map_or_else(Vec::new, |kept| kept.constraints))
}

/// The types that constraints in `stands` and not in `was` are drawn on:
/// a guard's type and a shape's edge type. What stands kept every other
/// constraint already, so only these need judging again.
fn renewed(was: &[Value], stands: &[Value]) -> BTreeSet<String> {
    stands
        .iter()
        .filter(|value| !was.contains(value))
        .filter_map(|value| {
            value
                .get("on_type")
                .or_else(|| value.get("edge_type"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// What `schema` and `covenant` find in what stands in `domain`, which
/// stood under `standing`, judging at most `limit` values. A type is judged
/// when its declaration changed or a constraint on it is in `renewed`;
/// what stands kept the rest already.
///
/// # Errors
/// The view cannot be read.
pub async fn judged(
    view: &dyn StateView,
    domain: &str,
    standing: &Schema,
    schema: &Schema,
    covenant: &constraint::Covenant,
    renewed: &BTreeSet<String>,
    limit: Option<u64>,
) -> Result<Found, StateError> {
    let mut found = Found::default();
    let retyped = |decl: &engram_kernel::TypeDecl| {
        standing
            .types
            .iter()
            .any(|known| known.number == decl.number && known != decl)
    };
    let again = |decl: &engram_kernel::TypeDecl| retyped(decl) || renewed.contains(&decl.name);
    // Whether a type's values are judged one by one, for their fields or
    // their guards; each is then counted there, and not again for a shape.
    let one_by_one = |decl: &engram_kernel::TypeDecl| {
        retyped(decl) || (covenant.guards(&decl.name) && again(decl))
    };
    for decl in schema
        .types
        .iter()
        .filter(|decl| !engram_kernel::reserved_name(&decl.name))
    {
        let retyped = retyped(decl);
        let guarded = covenant.guards(&decl.name) && again(decl);
        if !(retyped || guarded) {
            continue;
        }
        let range = match decl.kind {
            engram_kernel::TypeKind::Node => keys::node_keys(domain, decl.number, "", None),
            engram_kernel::TypeKind::Edge => keys::edges_of_type(domain, decl.number),
        };
        for (_, value) in state::scan_all(view, range).await? {
            let item_id = structure::stored_id("current value", value)?;
            let Some(entry) = structure::entry(view, &item_id)
                .await?
                .filter(|e| !e.deleted)
            else {
                continue;
            };
            if !found.admit(limit) {
                return Ok(found);
            }
            let fields = structure::kernel_fields(&entry.fields);
            if retyped {
                for broken in evolution::admits(decl, &fields) {
                    found.keep(broken, &item_id, entry.key.as_ref());
                }
            }
            if guarded {
                let judged = match (&entry.from, &entry.to) {
                    (Some(from), Some(to)) => match (
                        end_fields(view, schema, from).await?,
                        end_fields(view, schema, to).await?,
                    ) {
                        (Ok(from), Ok(to)) => covenant.judge(decl, &fields, Some((&from, &to))),
                        (Err(reason), _) | (_, Err(reason)) => {
                            covenant.unread(decl, &format!("an end does not read: {reason}"))
                        }
                    },
                    _ => covenant.judge(decl, &fields, None),
                };
                for broken in judged {
                    found.keep(broken, &item_id, entry.key.as_ref());
                }
            }
        }
    }
    for decl in schema
        .types
        .iter()
        .filter(|decl| covenant.shaped(&decl.name) && again(decl))
    {
        let counted = one_by_one(decl);
        let mut edges = Vec::new();
        for (_, value) in state::scan_all(view, keys::edges_of_type(domain, decl.number)).await? {
            let item_id = structure::stored_id("current value", value)?;
            let entry = structure::entry(view, &item_id).await?;
            if let Some(StructEntry {
                from: Some(from),
                to: Some(to),
                deleted: false,
                ..
            }) = entry
            {
                if !counted && !found.admit(limit) {
                    return Ok(found);
                }
                edges.push((from, to));
            }
        }
        for broken in covenant.standing(decl, &edges) {
            let error = broken
                .rule
                .as_ref()
                .is_none_or(|rule| rule.severity == constraint::Severity::Error);
            if error {
                found.violations.push(broken);
            }
        }
    }
    Ok(found)
}

/// The fields of a stored node as a guard on an edge reads its end; inside,
/// why they do not read when a guard cannot hold one of them.
///
/// # Errors
/// The view cannot be read.
async fn end_fields(
    view: &dyn StateView,
    schema: &Schema,
    item_id: &ItemId,
) -> Result<Result<constraint::Fields, String>, StateError> {
    let Some(entry) = structure::entry(view, item_id).await? else {
        return Ok(Ok(constraint::Fields::new()));
    };
    let Some(decl) = schema
        .types
        .iter()
        .find(|decl| decl.number == entry.type_number)
    else {
        return Ok(Ok(constraint::Fields::new()));
    };
    Ok(
        constraint::fields_of(decl, &structure::kernel_fields(&entry.fields))
            .map_err(|error| error.to_string()),
    )
}
