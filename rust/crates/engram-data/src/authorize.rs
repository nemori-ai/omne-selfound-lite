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
    Address, Boundary, Decision, Grant, GrantSet, Holder, Identity, Kind, Missing, Party, Scope,
    Target, Verb, Wanted, Whose, decide,
};
use engram_contract::{ErrorCode, ItemId, Path, TenantId};
use engram_kernel::{
    AtomicOp, BOUNDARY_TYPE, BUILT_IN, Batch, FieldValue, GRANT_TYPE, ItemValue, SYSTEM_DOMAIN,
    Schema, Target as EnvelopeTarget,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::commit::{Answer, on_the_wire};
use crate::ports::{StateError, StateView};
use crate::record::RecordedFieldValue;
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
fn system_need(type_number: u64, fields: &[(u64, String)]) -> Option<Vec<(Wanted, bool)>> {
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
    domain: &str,
    schema: &Schema,
    named: &BTreeSet<ItemId>,
    effect: &AtomicOp,
) -> Result<Vec<Need>, Answer> {
    let system = domain == SYSTEM_DOMAIN;
    let need = |wanted, item: Option<&ItemId>| Need {
        wanted,
        above_boundaries: false,
        by_identifier: item.filter(|item| named.contains(*item)).cloned(),
    };
    let structure_of = |item_id: &ItemId, number: u64, texts: Vec<(u64, String)>| {
        if system {
            let needs = system_need(number, &texts)
                .ok_or_else(|| invalid("the system domain keeps grants and boundaries only"))?;
            return Ok(needs
                .into_iter()
                .map(|(wanted, above_boundaries)| Need {
                    wanted,
                    above_boundaries,
                    by_identifier: named.contains(item_id).then(|| item_id.clone()),
                })
                .collect());
        }
        let name = type_name(schema, number)
            .ok_or_else(|| invalid(format!("type number {number} is not declared")))?;
        Ok(vec![need(
            act(Verb::Write, address(domain, &name, None)),
            Some(item_id),
        )])
    };
    if system
        && !matches!(
            effect,
            AtomicOp::PutStruct { .. } | AtomicOp::DeleteStruct { .. }
        )
    {
        return Err(invalid(
            "the system domain keeps grants and boundaries only",
        ));
    }
    match effect {
        AtomicOp::PutNode(node) => {
            let kind = value_kind_name(&node.value);
            let mut needs = vec![need(
                act(Verb::Write, address(domain, kind, Some(&node.path))),
                Some(&node.item_id),
            )];
            // A move also writes where the item leaves.
            let current = state::item(view, &node.item_id)
                .await
                .map_err(|error| unreadable(&error))?;
            if let Some(entry) = current.filter(|entry| !entry.deleted && entry.path != node.path) {
                needs.push(need(
                    act(
                        Verb::Write,
                        address(domain, kind_name(entry.kind), Some(&entry.path)),
                    ),
                    Some(&node.item_id),
                ));
            }
            Ok(needs)
        }
        AtomicOp::EditText { item_id, path, .. } => Ok(vec![need(
            act(Verb::Write, address(domain, "text", Some(path))),
            Some(item_id),
        )]),
        AtomicOp::DeleteNode { item_id, path, .. } => {
            let kind = state::item(view, item_id)
                .await
                .map_err(|error| unreadable(&error))?
                .map_or("text", |entry| kind_name(entry.kind));
            Ok(vec![need(
                act(Verb::Write, address(domain, kind, Some(path))),
                Some(item_id),
            )])
        }
        AtomicOp::PutType { .. } => Ok(vec![need(
            act(
                Verb::Define,
                Target::Scope(Scope::Domain(domain.to_owned())),
            ),
            None,
        )]),
        AtomicOp::PutStruct { item_id, value, .. } => {
            let number = value_type(value)
                .ok_or_else(|| invalid("a structure put holds a node or an edge"))?;
            structure_of(item_id, number, value_texts(value))
        }
        AtomicOp::DeleteStruct { item_id, .. } => {
            let entry = structure::entry(view, item_id)
                .await
                .map_err(|error| unreadable(&error))?
                .ok_or_else(|| invalid("a structure delete names no node or edge"))?;
            structure_of(item_id, entry.type_number, stored_texts(&entry.fields))
        }
    }
}

/// What it takes to have found an item already as asked: the write that
/// would have made it so.
async fn standing(
    view: &dyn StateView,
    domain: &str,
    schema: &Schema,
    named: &BTreeSet<ItemId>,
    item_id: &ItemId,
) -> Result<Vec<Need>, Answer> {
    if let Some(entry) = structure::entry(view, item_id)
        .await
        .map_err(|error| unreadable(&error))?
    {
        let delete = AtomicOp::DeleteStruct {
            item_id: item_id.clone(),
            version: entry.version,
        };
        return Box::pin(wanted(view, domain, schema, named, &delete)).await;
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

/// The refusal that says whose grant fell short and what it lacked.
pub fn no_grant(identity: &Identity, missing: &Missing) -> String {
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
    };
    Answer::Rejected {
        violations: vec![on_the_wire(violation, batch)],
    }
}

/// Whether a batch that came to `effects`, and settled `settled` without an
/// effect, is `caller`'s to make in `domain`, judged in `view`.
pub(crate) async fn allowed(
    view: &dyn StateView,
    domain: &str,
    caller: &Caller,
    batch: &Batch,
    effects: &[AtomicOp],
    unchanged: &[ItemId],
) -> Result<(), Answer> {
    let schema = if domain == SYSTEM_DOMAIN {
        Schema::system()
    } else {
        state::schema(view)
            .await
            .map_err(|error| unreadable(&error))?
    };
    let named = by_identifier(batch);
    let mut needs = Vec::new();
    for effect in effects {
        needs.extend(wanted(view, domain, &schema, &named, effect).await?);
    }
    for item_id in unchanged {
        needs.extend(standing(view, domain, &schema, &named, item_id).await?);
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
            message: no_grant(&caller.identity, &missing),
        });
    }
    Ok(())
}
