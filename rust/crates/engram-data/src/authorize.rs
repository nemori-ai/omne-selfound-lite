//! Whether a batch is its caller's to make.
//!
//! The kernel judges a batch against the state; this judges what the batch
//! came to against the caller's grants, read from the same view the kernel
//! was answered from. The writer settles a group's batches in commit order
//! over one view, so a grant or a revocation earlier in that order decides
//! every write after it.
//!
//! [`wanted`] is the one place an effect becomes the things it acts on: the
//! path a text or a media item has, and for a move also the path it
//! leaves; the type a node or an edge has; the domain a type is declared
//! in. A grant and an inheritance boundary are nodes of the system domain:
//! making or removing a grant needs `share` and the granted verb where the
//! grant reaches, and a boundary needs `share` at its prefix.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use engram_access::{
    Address, Boundary, Decision, Grant, GrantSet, Holder, Identity, Kind, Missing, Party, Reach,
    Scope, Target, Verb, Wanted, Whose, decide, reach,
};
use engram_contract::{ErrorCode, ItemId, Path, TenantId};
use engram_kernel::{
    AtomicOp, BOUNDARY_TYPE, BUILT_IN, Batch, DOMAIN_TYPE, Envelope, FieldValue, GRANT_TYPE,
    ItemValue, Ref, SYSTEM_DOMAIN, Schema, Target as EnvelopeTarget, reserved_name,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::commit::{Answer, on_the_wire};
use crate::ports::{StateError, StateView};
use crate::record::RecordedFieldValue;
use crate::scope::ReadScope;
use crate::state;
use crate::structure;

/// Who a batch is written for: the identity the request authenticated as,
/// and the grants the deployment gives it and the party it acts for.
#[derive(Clone, Debug)]
pub struct Caller {
    pub identity: Identity,
    pub initial: Vec<Grant>,
}

impl Caller {
    /// A person who holds every verb on the whole of `tenant`: the owner a
    /// deployment generates when it is given no identities.
    pub fn owner(tenant: TenantId) -> Self {
        let name = "owner".to_owned();
        Self {
            initial: Verb::ALL
                .into_iter()
                .map(|verb| Grant {
                    holder: Holder::Principal(name.clone()),
                    scope: Scope::Tenant,
                    verb,
                })
                .collect(),
            identity: Identity {
                tenant,
                actor: Party {
                    name,
                    groups: BTreeSet::new(),
                },
                kind: Kind::Human,
                on_behalf_of: None,
            },
        }
    }
}

/// Where a batch is judged: the domain it writes, and whether it changes
/// that domain's definition. Only a change of the definition writes the
/// domain's covenant and changesets, and it needs `define` there.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Judged<'a> {
    pub domain: &'a str,
    pub governing: bool,
}

impl Judged<'_> {
    /// What writing a node or an edge of `type_name` takes here.
    fn on_type(self, type_name: &str) -> Result<(Verb, Target), Answer> {
        if !reserved_name(type_name) {
            return Ok((Verb::Write, address(self.domain, type_name, None)));
        }
        if self.governing {
            return Ok((
                Verb::Define,
                Target::Scope(Scope::Domain(self.domain.to_owned())),
            ));
        }
        Err(invalid(format!(
            "`{type_name}` is a system type: only a change of the domain's definition \
             (model_change) writes it"
        )))
    }
}

/// How many grant nodes one scan reads.
const PAGE: usize = 256;

/// The number a system type has.
fn system_number(name: &str) -> u64 {
    Schema::system()
        .find(name)
        .map(|decl| decl.number)
        .expect("the system schema declares its types")
}

/// The key a holder's grants share at their start. Names may hold `|`, so
/// a scan by this prefix only narrows; each grant found is checked whole.
fn holder_prefix(holder: &Holder) -> String {
    match holder {
        Holder::Principal(name) => format!("p:{name}|"),
        Holder::Group(name) => format!("g:{name}|"),
    }
}

fn digest_of(parts: &[&str]) -> String {
    let canonical = serde_json::to_string(parts).expect("strings serialize");
    Sha256::digest(canonical.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// The fields a grant is kept as, by the system type's field names.
fn grant_fields(grant: &Grant) -> [(&'static str, Option<String>); 6] {
    let (holder_kind, holder) = match &grant.holder {
        Holder::Principal(name) => ("principal", name.clone()),
        Holder::Group(name) => ("group", name.clone()),
    };
    let (scope_kind, domain, value) = match &grant.scope {
        Scope::Tenant => ("tenant", None, None),
        Scope::Domain(domain) => ("domain", Some(domain.clone()), None),
        Scope::Prefix { domain, prefix } => ("prefix", Some(domain.clone()), Some(prefix.clone())),
        Scope::Type { domain, name } => ("type", Some(domain.clone()), Some(name.clone())),
    };
    [
        ("holder_kind", Some(holder_kind.to_owned())),
        ("holder", Some(holder)),
        ("scope_kind", Some(scope_kind.to_owned())),
        ("scope_domain", domain),
        ("scope_value", value),
        ("verb", Some(grant.verb.as_str().to_owned())),
    ]
}

/// The node key of a grant: its holder, then a digest of the whole grant,
/// so one grant is one node and every grant of a holder is one scan.
pub fn grant_key(grant: &Grant) -> String {
    let fields = grant_fields(grant);
    let parts: Vec<&str> = fields
        .iter()
        .map(|(_, value)| value.as_deref().unwrap_or(""))
        .collect();
    format!("{}{}", holder_prefix(&grant.holder), digest_of(&parts))
}

/// The node key of an inheritance boundary.
pub fn boundary_key(boundary: &Boundary) -> String {
    digest_of(&[&boundary.domain, &boundary.prefix])
}

fn text_fields(fields: &[(&str, Option<String>)]) -> Value {
    Value::Array(
        fields
            .iter()
            .filter_map(|(name, value)| {
                value
                    .as_ref()
                    .map(|value| json!({"type": "text", "name": name, "value": value}))
            })
            .collect(),
    )
}

/// The payload of a `node_put` that keeps a grant.
pub fn grant_payload(grant: &Grant) -> Value {
    json!({"form": "node", "fields": text_fields(&grant_fields(grant))})
}

/// The payload of a `node_put` that keeps an inheritance boundary.
pub fn boundary_payload(boundary: &Boundary) -> Value {
    let fields = [
        ("domain", Some(boundary.domain.clone())),
        ("prefix", Some(boundary.prefix.clone())),
    ];
    json!({"form": "node", "fields": text_fields(&fields)})
}

/// A field value by its name, from fields kept by number.
fn named<'a>(
    schema: &'a Schema,
    type_name: &str,
    fields: &'a [(u64, String)],
    name: &str,
) -> Option<&'a str> {
    let number = schema
        .find(type_name)?
        .fields
        .iter()
        .find(|field| field.name == name)?
        .number;
    fields
        .iter()
        .find(|(field, _)| *field == number)
        .map(|(_, value)| value.as_str())
}

/// A grant read back from its fields; `None` when they do not make one.
fn grant_of(fields: &[(u64, String)]) -> Option<Grant> {
    let schema = Schema::system();
    let get = |name| named(&schema, GRANT_TYPE, fields, name);
    let holder = match get("holder_kind")? {
        "principal" => Holder::Principal(get("holder")?.to_owned()),
        "group" => Holder::Group(get("holder")?.to_owned()),
        _ => return None,
    };
    let domain = || get("scope_domain").map(str::to_owned);
    let value = || get("scope_value").map(str::to_owned);
    let scope = match get("scope_kind")? {
        "tenant" => Scope::Tenant,
        "domain" => Scope::Domain(domain()?),
        "prefix" => Scope::Prefix {
            domain: domain()?,
            prefix: value()?,
        },
        "type" => Scope::Type {
            domain: domain()?,
            name: value()?,
        },
        _ => return None,
    };
    let verb = Verb::ALL
        .into_iter()
        .find(|verb| Some(verb.as_str()) == get("verb"))?;
    Some(Grant {
        holder,
        scope,
        verb,
    })
}

fn boundary_of(fields: &[(u64, String)]) -> Option<Boundary> {
    let schema = Schema::system();
    let get = |name| named(&schema, BOUNDARY_TYPE, fields, name).map(str::to_owned);
    Some(Boundary {
        domain: get("domain")?,
        prefix: get("prefix")?,
    })
}

/// The text fields of a stored node, by number.
fn stored_texts(fields: &[RecordedFieldValue]) -> Vec<(u64, String)> {
    fields
        .iter()
        .filter_map(|field| match field {
            RecordedFieldValue::Text { field, value } => Some((*field, value.clone())),
            _ => None,
        })
        .collect()
}

/// The text fields of a value the kernel judged, by number.
fn value_texts(value: &ItemValue) -> Vec<(u64, String)> {
    match value {
        ItemValue::Node { fields, .. } | ItemValue::Edge { fields, .. } => fields
            .iter()
            .filter_map(|(number, value)| match value {
                FieldValue::Text(text) => Some((*number, text.clone())),
                _ => None,
            })
            .collect(),
        ItemValue::Text { .. } | ItemValue::Media { .. } => Vec::new(),
    }
}

/// The grant a system node's stored fields keep, when they keep one.
pub fn grant_kept(fields: &[RecordedFieldValue]) -> Option<Grant> {
    grant_of(&stored_texts(fields))
}

/// The inheritance boundary a system node's stored fields keep, when they
/// keep one.
pub fn boundary_kept(fields: &[RecordedFieldValue]) -> Option<Boundary> {
    boundary_of(&stored_texts(fields))
}

/// Every current node of a system type whose key starts with `prefix`, as
/// its stored text fields.
async fn system_nodes(
    view: &dyn StateView,
    type_name: &str,
    prefix: &str,
) -> Result<Vec<(ItemId, Vec<(u64, String)>)>, StateError> {
    let number = system_number(type_name);
    let mut found = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page =
            structure::node_page_in(view, SYSTEM_DOMAIN, number, prefix, after.as_deref(), PAGE)
                .await?;
        let full = page.len() == PAGE;
        for (key, item_id) in page {
            if let Some(entry) = structure::entry(view, &item_id).await? {
                found.push((item_id, stored_texts(&entry.fields)));
            }
            after = Some(key);
        }
        if !full {
            return Ok(found);
        }
    }
}

/// The holders an identity's grants may be given to: the actor and its
/// groups, and the party it acts for and that party's groups.
fn holders(identity: &Identity) -> BTreeSet<Holder> {
    let parties = std::iter::once(&identity.actor).chain(identity.on_behalf_of.as_ref());
    parties
        .flat_map(|party| {
            std::iter::once(Holder::Principal(party.name.clone())).chain(
                party
                    .groups
                    .iter()
                    .map(|group| Holder::Group(group.clone())),
            )
        })
        .collect()
}

/// The grants kept in `view` for `holder`.
pub async fn kept_grants(
    view: &dyn StateView,
    holder: &Holder,
) -> Result<Vec<(ItemId, Grant)>, StateError> {
    Ok(system_nodes(view, GRANT_TYPE, &holder_prefix(holder))
        .await?
        .into_iter()
        .filter_map(|(item_id, fields)| grant_of(&fields).map(|grant| (item_id, grant)))
        .filter(|(_, grant)| &grant.holder == holder)
        .collect())
}

/// Every grant kept in `view`, whoever holds it.
pub async fn all_kept_grants(view: &dyn StateView) -> Result<Vec<(ItemId, Grant)>, StateError> {
    Ok(system_nodes(view, GRANT_TYPE, "")
        .await?
        .into_iter()
        .filter_map(|(item_id, fields)| grant_of(&fields).map(|grant| (item_id, grant)))
        .collect())
}

/// Every inheritance boundary kept in `view`.
pub async fn kept_boundaries(view: &dyn StateView) -> Result<Vec<(ItemId, Boundary)>, StateError> {
    Ok(system_nodes(view, BOUNDARY_TYPE, "")
        .await?
        .into_iter()
        .filter_map(|(item_id, fields)| boundary_of(&fields).map(|boundary| (item_id, boundary)))
        .collect())
}

/// The grants and boundaries in force for `caller` in `view`: what the
/// system domain keeps for its holders, and what the deployment gives it.
pub async fn in_force(view: &dyn StateView, caller: &Caller) -> Result<GrantSet, StateError> {
    let (grants, boundaries) = in_force_parts(view, caller).await?;
    Ok(GrantSet::new(grants, boundaries))
}

/// The grants and the boundaries in force for `caller` in `view`, apart.
pub async fn in_force_parts(
    view: &dyn StateView,
    caller: &Caller,
) -> Result<(Vec<Grant>, Vec<Boundary>), StateError> {
    let mut grants = caller.initial.clone();
    for holder in holders(&caller.identity) {
        grants.extend(
            kept_grants(view, &holder)
                .await?
                .into_iter()
                .map(|(_, grant)| grant),
        );
    }
    let boundaries = kept_boundaries(view)
        .await?
        .into_iter()
        .map(|(_, boundary)| boundary)
        .collect();
    Ok((grants, boundaries))
}

/// Whether `caller` may write a media item somewhere in `view`, in any
/// domain: every party it acts as has a grant of `write` that reaches some
/// media path.
///
/// This only gates an upload. It does not look at boundaries, and it takes
/// any prefix grant as reaching media. The write that places the uploaded
/// bytes is judged in the writer, so passing here and failing there costs
/// only the bytes uploaded.
///
/// # Errors
/// The view's grants cannot be read.
pub async fn may_write_media(view: &dyn StateView, caller: &Caller) -> Result<bool, StateError> {
    let grants = in_force(view, caller).await?;
    Ok(engram_access::holds_anywhere(
        &caller.identity,
        Verb::Write,
        "media",
        &grants,
    ))
}

/// One thing a batch needs, and whether the batch named it by identifier.
struct Need {
    wanted: Wanted,
    /// Grants only, not boundaries: a boundary is declared and removed by
    /// whoever may share at its prefix from above it.
    above_boundaries: bool,
    /// The item the request named by identifier, when it did: a caller who
    /// cannot read it learns no more than that it is not there.
    by_identifier: Option<ItemId>,
}

fn act(verb: Verb, at: Target) -> Wanted {
    Wanted::Act { verb, at }
}

fn address(domain: &str, type_name: &str, path: Option<&Path>) -> Target {
    Target::Address(Address {
        domain: domain.to_owned(),
        type_name: type_name.to_owned(),
        path: path.map(|path| path.as_str().to_owned()),
    })
}

/// The name of a type by its number, built-in or declared.
fn type_name(schema: &Schema, number: u64) -> Option<String> {
    BUILT_IN
        .iter()
        .find(|(_, built_in)| *built_in == number)
        .map(|(name, _)| (*name).to_owned())
        .or_else(|| {
            schema
                .types
                .iter()
                .find(|decl| decl.number == number)
                .map(|decl| decl.name.clone())
        })
}

fn value_type(value: &ItemValue) -> Option<u64> {
    match value {
        ItemValue::Node { type_number, .. } | ItemValue::Edge { type_number, .. } => {
            Some(*type_number)
        }
        ItemValue::Text { .. } | ItemValue::Media { .. } => None,
    }
}

fn kind_name(kind: state::ItemKind) -> &'static str {
    match kind {
        state::ItemKind::Text => "text",
        state::ItemKind::Media => "media",
    }
}

fn value_kind_name(value: &ItemValue) -> &'static str {
    match value {
        ItemValue::Media { .. } => "media",
        ItemValue::Text { .. } | ItemValue::Node { .. } | ItemValue::Edge { .. } => "text",
    }
}

/// What it takes to keep or remove a node of a system type with these
/// fields; `None` when the fields do not make one.
fn system_need(
    type_number: u64,
    key: Option<&str>,
    fields: &[(u64, String)],
) -> Option<Vec<(Wanted, bool)>> {
    if type_number == system_number(GRANT_TYPE) {
        let grant = grant_of(fields)?;
        let at = Target::Scope(grant.scope);
        Some(vec![
            (act(Verb::Share, at.clone()), false),
            (act(grant.verb, at), false),
        ])
    } else if type_number == system_number(BOUNDARY_TYPE) {
        let boundary = boundary_of(fields)?;
        let at = Target::Scope(Scope::Prefix {
            domain: boundary.domain,
            prefix: boundary.prefix,
        });
        Some(vec![(act(Verb::Share, at), true)])
    } else if type_number == system_number(DOMAIN_TYPE) {
        // Creating a domain is defining it. A domain is never taken back.
        let at = Target::Scope(Scope::Domain(key?.to_owned()));
        Some(vec![(act(Verb::Define, at), false)])
    } else {
        None
    }
}

fn invalid(message: impl Into<String>) -> Answer {
    Answer::NotServable {
        code: ErrorCode::InvalidRequest,
        message: message.into(),
    }
}

fn unreadable(error: &StateError) -> Answer {
    Answer::NotServable {
        code: ErrorCode::Maintenance,
        message: format!("cannot read the grants: {error:?}"),
    }
}

/// The items a batch named by identifier.
fn by_identifier(batch: &Batch) -> BTreeSet<ItemId> {
    batch
        .envelopes
        .iter()
        .filter_map(|envelope| match &envelope.target {
            EnvelopeTarget::Item { item_id } => Some(item_id.clone()),
            _ => None,
        })
        .collect()
}

/// What one effect needs: [`wanted`] for one effect.
async fn wanted(
    view: &dyn StateView,
    judged: Judged<'_>,
    schema: &Schema,
    named: &BTreeSet<ItemId>,
    effect: &AtomicOp,
) -> Result<Vec<Need>, Answer> {
    let domain = judged.domain;
    let context = Needs {
        judged,
        system: domain == SYSTEM_DOMAIN,
        schema,
        named,
    };
    if context.system
        && !matches!(
            effect,
            AtomicOp::PutStruct { .. } | AtomicOp::DeleteStruct { .. }
        )
    {
        return Err(invalid(
            "the system domain keeps grants, boundaries and domains only",
        ));
    }
    match effect {
        AtomicOp::Erase { item_id } => erase_need(view, &context, item_id).await,
        AtomicOp::PutNode(node) => {
            let kind = value_kind_name(&node.value);
            let mut needs = vec![context.item(
                act(Verb::Write, address(domain, kind, Some(&node.path))),
                Some(&node.item_id),
            )];
            // A move also writes where the item leaves.
            let current = state::item(view, &node.item_id)
                .await
                .map_err(|error| unreadable(&error))?;
            if let Some(entry) = current.filter(|entry| !entry.deleted && entry.path != node.path) {
                needs.push(context.item(
                    act(
                        Verb::Write,
                        address(domain, kind_name(entry.kind), Some(&entry.path)),
                    ),
                    Some(&node.item_id),
                ));
            }
            Ok(needs)
        }
        AtomicOp::EditText { item_id, path, .. } => Ok(vec![context.item(
            act(Verb::Write, address(domain, "text", Some(path))),
            Some(item_id),
        )]),
        AtomicOp::DeleteNode { item_id, path, .. } => {
            let kind = state::item(view, item_id)
                .await
                .map_err(|error| unreadable(&error))?
                .map_or("text", |entry| kind_name(entry.kind));
            Ok(vec![context.item(
                act(Verb::Write, address(domain, kind, Some(path))),
                Some(item_id),
            )])
        }
        AtomicOp::PutType { .. } => Ok(vec![context.item(
            act(
                Verb::Define,
                Target::Scope(Scope::Domain(domain.to_owned())),
            ),
            None,
        )]),
        AtomicOp::PutStruct { item_id, value, .. } => {
            let number = value_type(value)
                .ok_or_else(|| invalid("a structure put holds a node or an edge"))?;
            let key = match value {
                ItemValue::Node { key, .. } => Some(key.as_str()),
                _ => None,
            };
            context.structure(item_id, number, key, &value_texts(value))
        }
        AtomicOp::DeleteStruct { item_id, .. } => {
            let entry = structure::entry(view, item_id)
                .await
                .map_err(|error| unreadable(&error))?
                .ok_or_else(|| invalid("a structure delete names no node or edge"))?;
            context.structure(
                item_id,
                entry.type_number,
                None,
                &stored_texts(&entry.fields),
            )
        }
    }
}

/// What one effect's writes need, worked out in one domain.
struct Needs<'a> {
    judged: Judged<'a>,
    /// Whether the domain is the system's, which keeps its own nodes only.
    system: bool,
    schema: &'a Schema,
    /// The items the batch named by identifier.
    named: &'a BTreeSet<ItemId>,
}

impl Needs<'_> {
    /// The need for one write, saying whether the batch named the item.
    fn item(&self, wanted: Wanted, item: Option<&ItemId>) -> Need {
        Need {
            wanted,
            above_boundaries: false,
            by_identifier: item.filter(|item| self.named.contains(*item)).cloned(),
        }
    }

    /// What writing a node or an edge takes: none in the system domain,
    /// which keeps grants, boundaries and domains only; elsewhere the write
    /// on the declared type.
    fn structure(
        &self,
        item_id: &ItemId,
        number: u64,
        key: Option<&str>,
        texts: &[(u64, String)],
    ) -> Result<Vec<Need>, Answer> {
        if self.system {
            let needs = system_need(number, key, texts).ok_or_else(|| {
                invalid("the system domain keeps grants, boundaries and domains only")
            })?;
            return Ok(needs
                .into_iter()
                .map(|(wanted, above_boundaries)| Need {
                    wanted,
                    above_boundaries,
                    // Taking a grant or a boundary back names it; whoever may
                    // not is refused as such, never told it is not there.
                    by_identifier: None,
                })
                .collect());
        }
        let name = type_name(self.schema, number)
            .ok_or_else(|| invalid(format!("type number {number} is not declared")))?;
        let (verb, at) = self.judged.on_type(&name)?;
        Ok(vec![self.item(act(verb, at), Some(item_id))])
    }
}

/// What an erasure asks: the erase verb at the address the item has now,
/// or nothing when no item of this domain has the identifier.
async fn erase_need(
    view: &dyn StateView,
    context: &Needs<'_>,
    item_id: &ItemId,
) -> Result<Vec<Need>, Answer> {
    let domain = context.judged.domain;
    if let Some(entry) = state::item(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    {
        return Ok(vec![context.item(
            act(
                Verb::Erase,
                address(domain, kind_name(entry.kind), Some(&entry.path)),
            ),
            Some(item_id),
        )]);
    }
    let Some(entry) = structure::entry(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    else {
        return Ok(Vec::new());
    };
    let Some(name) = type_name(context.schema, entry.type_number) else {
        return Ok(Vec::new());
    };
    Ok(vec![context.item(
        act(Verb::Erase, address(domain, &name, None)),
        Some(item_id),
    )])
}

/// What it takes to have found an item already as asked: the write that
/// would have made it so.
async fn standing(
    view: &dyn StateView,
    judged: Judged<'_>,
    schema: &Schema,
    named: &BTreeSet<ItemId>,
    item_id: &ItemId,
) -> Result<Vec<Need>, Answer> {
    let domain = judged.domain;
    if let Some(entry) = structure::entry(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    {
        let delete = AtomicOp::DeleteStruct {
            item_id: item_id.clone(),
            version: entry.version,
        };
        return Box::pin(wanted(view, judged, schema, named, &delete)).await;
    }
    let Some(entry) = state::item(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    else {
        return Ok(Vec::new());
    };
    Ok(vec![Need {
        wanted: act(
            Verb::Write,
            address(domain, kind_name(entry.kind), Some(&entry.path)),
        ),
        above_boundaries: false,
        by_identifier: named.contains(item_id).then(|| item_id.clone()),
    }])
}

fn verb_on(verb: Verb, at: &Target) -> String {
    let place = match at {
        Target::Scope(Scope::Tenant) => "the whole tenant".to_owned(),
        Target::Scope(Scope::Domain(domain)) => format!("domain `{domain}`"),
        Target::Scope(Scope::Prefix { domain, prefix }) => format!("`{domain}:{prefix}`"),
        Target::Scope(Scope::Type { domain, name }) => format!("type `{name}` of `{domain}`"),
        Target::Address(Address {
            domain,
            path: Some(path),
            ..
        }) => format!("`{domain}:{path}`"),
        Target::Address(Address {
            domain, type_name, ..
        }) => format!("type `{type_name}` of `{domain}`"),
    };
    format!("`{}` on {place}", verb.as_str())
}

/// The refusal that says whose grant fell short and what it lacked, and,
/// for an item at a path, where the caller may do it instead.
pub fn no_grant(identity: &Identity, missing: &Missing, grants: &GrantSet) -> String {
    let mut refusal = lacking(identity, missing);
    match missing {
        Missing::Grant {
            verb,
            at:
                Target::Address(Address {
                    domain,
                    type_name,
                    path: Some(_),
                }),
            ..
        } => refusal.push_str(&elsewhere(identity, *verb, domain, type_name, grants)),
        Missing::Grant { .. } | Missing::OperatorKind => {}
    }
    refusal
}

/// The most prefixes a refusal names as where the caller may act.
const NAMED_PREFIXES: usize = 5;

/// Where the grants of every party let the caller do `verb` to items of
/// `type_name` in `domain`. Nothing when they reach every path: a boundary
/// is what stopped the request, and no other place is to be offered.
fn elsewhere(
    identity: &Identity,
    verb: Verb,
    domain: &str,
    type_name: &str,
    grants: &GrantSet,
) -> String {
    let verb_name = verb.as_str();
    match reach(identity, verb, domain, &[type_name], grants) {
        Reach::All => String::new(),
        Reach::Prefixes(prefixes) if prefixes.is_empty() => {
            format!("; it may `{verb_name}` nowhere in `{domain}`")
        }
        Reach::Prefixes(prefixes) => {
            let named: Vec<String> = prefixes
                .iter()
                .take(NAMED_PREFIXES)
                .map(|prefix| format!("`{domain}:{prefix}`"))
                .collect();
            let more = prefixes.len().saturating_sub(NAMED_PREFIXES);
            let rest = if more == 0 {
                String::new()
            } else {
                format!(" and {more} more")
            };
            format!("; it may `{verb_name}` under {}{rest}", named.join(", "))
        }
    }
}

fn lacking(identity: &Identity, missing: &Missing) -> String {
    match missing {
        Missing::Grant {
            whose: Whose::Actor,
            verb,
            at,
        } => format!(
            "the caller `{}` holds no {}",
            identity.actor.name,
            verb_on(*verb, at)
        ),
        Missing::Grant {
            whose: Whose::Represented,
            verb,
            at,
        } => format!(
            "the party the caller acts for, `{}`, holds no {}",
            identity
                .on_behalf_of
                .as_ref()
                .map_or("", |party| party.name.as_str()),
            verb_on(*verb, at)
        ),
        Missing::OperatorKind => "only a service or an operator identity may do this".to_owned(),
    }
}

/// The answer for an item named by identifier that the caller cannot read:
/// the one an identifier that names nothing gets.
fn not_found(batch: &Batch, index: usize) -> Answer {
    let violation = engram_kernel::Violation {
        index,
        code: ErrorCode::NotFound,
        path: None,
        message: "the identifier names no current item".to_owned(),
        details: Vec::new(),
        rule: None,
    };
    Answer::Rejected {
        violations: vec![on_the_wire(violation, batch)],
    }
}

/// Whether the caller may make a batch of these targets, judged before
/// anything about what they hold is said: an item named by identifier that
/// it may not read is not there; a target it may not write is refused as
/// `no_grant`. The effects the kernel decides are judged again afterwards,
/// by [`allowed`].
pub(crate) async fn targets(
    view: &dyn StateView,
    judged: Judged<'_>,
    caller: &Caller,
    batch: &Batch,
) -> Result<(), Answer> {
    let domain = judged.domain;
    if domain == SYSTEM_DOMAIN {
        return Ok(());
    }
    let grants = in_force(view, caller)
        .await
        .map_err(|error| unreadable(&error))?;
    let schema = state::schema(view, domain)
        .await
        .map_err(|error| unreadable(&error))?;
    let judging = Judging {
        view,
        judged,
        caller,
        grants: &grants,
        schema: &schema,
    };
    let mut scope: Option<ReadScope> = None;
    for (index, envelope) in batch.envelopes.iter().enumerate() {
        let erasing = envelope.kind == "item_erase";
        if erasing && let EnvelopeTarget::Item { item_id } = &envelope.target {
            judging.erase_grant(item_id).await?;
            continue;
        }
        for (verb, at) in judging.target(envelope, index, batch, &mut scope).await? {
            if let Decision::Refused(missing) = judging.judge(verb, at) {
                return Err(judging.refuse(&missing));
            }
        }
    }
    Ok(())
}

/// One batch's targets judged against the caller's grants: what each kind
/// of address asks for, before the kernel sees the batch.
struct Judging<'a> {
    view: &'a dyn StateView,
    judged: Judged<'a>,
    caller: &'a Caller,
    grants: &'a GrantSet,
    schema: &'a Schema,
}

impl Judging<'_> {
    fn judge(&self, verb: Verb, at: Target) -> Decision {
        decide(&self.caller.identity, &act(verb, at), self.grants)
    }

    fn refuse(&self, missing: &Missing) -> Answer {
        Answer::NoGrant {
            message: no_grant(&self.caller.identity, missing, self.grants),
        }
    }

    fn domain(&self) -> &str {
        self.judged.domain
    }

    /// The erase grant of an identifier's address is judged before whether
    /// the item is there: a caller with no erase grant anywhere in the
    /// domain is refused as such even for an identifier nothing has.
    async fn erase_grant(&self, item_id: &ItemId) -> Result<(), Answer> {
        match current_address(self.view, self.schema, self.domain(), item_id).await? {
            Found::At(at) => {
                if let Decision::Refused(missing) = self.judge(Verb::Erase, at) {
                    return Err(self.refuse(&missing));
                }
            }
            Found::Nothing | Found::Hidden => {
                let mut types: Vec<&str> = vec!["text", "media"];
                types.extend(self.schema.types.iter().map(|decl| decl.name.as_str()));
                let held = match reach(
                    &self.caller.identity,
                    Verb::Erase,
                    self.domain(),
                    &types,
                    self.grants,
                ) {
                    Reach::All => true,
                    Reach::Prefixes(prefixes) => !prefixes.is_empty(),
                };
                if !held
                    && let Decision::Refused(missing) =
                        self.judge(Verb::Erase, address(self.domain(), "text", None))
                {
                    return Err(self.refuse(&missing));
                }
            }
        }
        Ok(())
    }

    /// What one envelope's target asks of the caller: the verbs and
    /// addresses judged before it is settled.
    async fn target(
        &self,
        envelope: &Envelope,
        index: usize,
        batch: &Batch,
        scope: &mut Option<ReadScope>,
    ) -> Result<Vec<(Verb, Target)>, Answer> {
        let verb = if envelope.kind == "item_erase" {
            Verb::Erase
        } else {
            Verb::Write
        };
        match &envelope.target {
            EnvelopeTarget::Item { item_id } => self.item(item_id, index, batch).await,
            EnvelopeTarget::Path { path, .. } => self.path(path, verb, index, batch, scope).await,
            EnvelopeTarget::Type { name } => self.type_target(name, verb),
            EnvelopeTarget::Key { node_type, .. } => Ok(vec![self.judged.on_type(node_type)?]),
            EnvelopeTarget::Ends {
                edge_type,
                from,
                to,
                ..
            } => self.ends(edge_type, from, to, index, batch).await,
        }
    }

    async fn item(
        &self,
        item_id: &ItemId,
        index: usize,
        batch: &Batch,
    ) -> Result<Vec<(Verb, Target)>, Answer> {
        Ok(
            match current_address(self.view, self.schema, self.domain(), item_id).await? {
                Found::Nothing => Vec::new(),
                Found::Hidden => return Err(not_found(batch, index)),
                Found::At(at) => {
                    if self.judge(Verb::Read, at.clone()) != Decision::Allowed {
                        return Err(not_found(batch, index));
                    }
                    vec![(Verb::Write, at)]
                }
            },
        )
    }

    async fn path(
        &self,
        path: &Path,
        verb: Verb,
        index: usize,
        batch: &Batch,
        scope: &mut Option<ReadScope>,
    ) -> Result<Vec<(Verb, Target)>, Answer> {
        let text = self.judge(verb, address(self.domain(), "text", Some(path)));
        let media = self.judge(verb, address(self.domain(), "media", Some(path)));
        if let (Decision::Refused(missing), Decision::Refused(_)) = (text, media) {
            return Err(self.refuse(&missing));
        }
        // An erase by path names an item the caller may read: one it may
        // not read is not there.
        if matches!(verb, Verb::Erase) {
            let scope = match &scope {
                Some(scope) => scope,
                None => scope.insert(
                    ReadScope::of(self.view, self.caller, self.domain())
                        .await
                        .map_err(|error| unreadable(&error))?,
                ),
            };
            if let Some(reference) = state::at_path(self.view, self.domain(), path)
                .await
                .map_err(|error| unreadable(&error))?
                && let Some(entry) = state::item(self.view, &reference.item_id)
                    .await
                    .map_err(|error| unreadable(&error))?
                && !scope.sees_item(entry.kind, path)
            {
                return Err(not_found(batch, index));
            }
        }
        Ok(Vec::new())
    }

    fn type_target(&self, name: &str, verb: Verb) -> Result<Vec<(Verb, Target)>, Answer> {
        if matches!(verb, Verb::Erase) {
            // A type is not an item: the erase grant is judged where the
            // type's items would be, and the kernel answers not_found.
            if let Decision::Refused(missing) =
                self.judge(Verb::Erase, address(self.domain(), name, None))
            {
                return Err(self.refuse(&missing));
            }
            return Ok(Vec::new());
        }
        Ok(vec![(
            Verb::Define,
            Target::Scope(Scope::Domain(self.domain().to_owned())),
        )])
    }

    async fn ends(
        &self,
        edge_type: &str,
        from: &Ref,
        to: &Ref,
        index: usize,
        batch: &Batch,
    ) -> Result<Vec<(Verb, Target)>, Answer> {
        // An end the caller may not read is not there; one named by type
        // and key is refused unless that type is read.
        for end in [from, to] {
            match end {
                Ref::Item(item_id) => {
                    match current_address(self.view, self.schema, self.domain(), item_id).await? {
                        Found::Nothing => {}
                        Found::Hidden => {
                            // An end of another domain the caller reads
                            // there is named; one it does not read is not
                            // there.
                            if let Some((other, at)) = home(self.view, item_id).await?
                                && other != self.domain()
                                && self.judge(Verb::Read, at) == Decision::Allowed
                            {
                                return Err(invalid(format!(
                                    "the end `{}` is in domain `{other}`: an edge joins \
                                     two nodes of one domain",
                                    item_id.as_str()
                                )));
                            }
                            return Err(not_found(batch, index));
                        }
                        Found::At(at) => {
                            if self.judge(Verb::Read, at) != Decision::Allowed {
                                return Err(not_found(batch, index));
                            }
                        }
                    }
                }
                Ref::Key { node_type, .. } => {
                    if let Decision::Refused(missing) =
                        self.judge(Verb::Read, address(self.domain(), node_type, None))
                    {
                        return Err(self.refuse(&missing));
                    }
                }
            }
        }
        Ok(vec![(Verb::Write, address(self.domain(), edge_type, None))])
    }
}

/// What an identifier names, for a write by identifier.
enum Found {
    Nothing,
    /// A node of a type the domain does not declare: a grant or a
    /// boundary, which no general write reaches and none is told of.
    Hidden,
    /// An item at the address the decision reads: a text or media item at
    /// its path, a node or an edge by its type.
    At(Target),
}

async fn current_address(
    view: &dyn StateView,
    schema: &Schema,
    domain: &str,
    item_id: &ItemId,
) -> Result<Found, Answer> {
    if let Some(entry) = state::item(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    {
        // An item of another domain is not there for this batch.
        if entry.domain != domain {
            return Ok(Found::Hidden);
        }
        return Ok(Found::At(address(
            domain,
            kind_name(entry.kind),
            Some(&entry.path),
        )));
    }
    let Some(entry) = structure::entry(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    else {
        return Ok(Found::Nothing);
    };
    if entry.domain != domain {
        return Ok(Found::Hidden);
    }
    // The domain's covenant and changesets are not reached by identifier.
    Ok(type_name(schema, entry.type_number)
        .filter(|name| !reserved_name(name))
        .map_or(Found::Hidden, |name| {
            Found::At(address(domain, &name, None))
        }))
}

/// The domain an item or a node is in, and its address there; `None` for
/// an identifier nothing has, or a node of a system type.
async fn home(view: &dyn StateView, item_id: &ItemId) -> Result<Option<(String, Target)>, Answer> {
    if let Some(entry) = state::item(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    {
        let at = address(&entry.domain, kind_name(entry.kind), Some(&entry.path));
        return Ok(Some((entry.domain, at)));
    }
    let Some(entry) = structure::entry(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    else {
        return Ok(None);
    };
    if entry.domain == SYSTEM_DOMAIN {
        return Ok(None);
    }
    let schema = state::schema(view, &entry.domain)
        .await
        .map_err(|error| unreadable(&error))?;
    Ok(type_name(&schema, entry.type_number)
        .filter(|name| !reserved_name(name))
        .map(|name| {
            let at = address(&entry.domain, &name, None);
            (entry.domain, at)
        }))
}

/// The first envelope of a general batch that names a grant or a boundary
/// by identifier.
async fn names_a_hidden_node(
    view: &dyn StateView,
    schema: &Schema,
    domain: &str,
    batch: &Batch,
) -> Result<Option<usize>, Answer> {
    for (index, envelope) in batch.envelopes.iter().enumerate() {
        if let EnvelopeTarget::Item { item_id } = &envelope.target
            && matches!(
                current_address(view, schema, domain, item_id).await?,
                Found::Hidden
            )
        {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

/// Whether a batch that came to `effects`, and settled `settled` without an
/// effect, is `caller`'s to make in `domain`, judged in `view`.
pub(crate) async fn allowed(
    view: &dyn StateView,
    judged: Judged<'_>,
    caller: &Caller,
    batch: &Batch,
    effects: &[AtomicOp],
    unchanged: &[ItemId],
) -> Result<(), Answer> {
    let domain = judged.domain;
    let schema = if domain == SYSTEM_DOMAIN {
        Schema::system()
    } else {
        state::schema(view, domain)
            .await
            .map_err(|error| unreadable(&error))?
    };
    if domain != SYSTEM_DOMAIN
        && let Some(index) = names_a_hidden_node(view, &schema, domain, batch).await?
    {
        return Err(not_found(batch, index));
    }
    let named = by_identifier(batch);
    let mut needs = Vec::new();
    for effect in effects {
        needs.extend(wanted(view, judged, &schema, &named, effect).await?);
    }
    for item_id in unchanged {
        needs.extend(standing(view, judged, &schema, &named, item_id).await?);
    }
    let (kept, boundaries) = in_force_parts(view, caller)
        .await
        .map_err(|error| unreadable(&error))?;
    let without_boundaries = GrantSet::new(kept.iter().cloned(), []);
    let grants = GrantSet::new(kept, boundaries);
    for need in needs {
        let judged_by = if need.above_boundaries {
            &without_boundaries
        } else {
            &grants
        };
        let Decision::Refused(missing) = decide(&caller.identity, &need.wanted, judged_by) else {
            continue;
        };
        if let (Some(item_id), Wanted::Act { at, .. }) = (&need.by_identifier, &need.wanted) {
            let read = act(Verb::Read, at.clone());
            if decide(&caller.identity, &read, &grants) != Decision::Allowed {
                let index = batch
                    .envelopes
                    .iter()
                    .position(|envelope| {
                        matches!(&envelope.target, EnvelopeTarget::Item { item_id: named } if named == item_id)
                    })
                    .unwrap_or(0);
                return Err(not_found(batch, index));
            }
        }
        return Err(Answer::NoGrant {
            message: no_grant(&caller.identity, &missing, judged_by),
        });
    }
    Ok(())
}
