//! The face's part of access: the two tools that give, take back and list
//! grants, and the check a read passes before it is served.
//!
//! A grant and an inheritance boundary are nodes of the system domain. The
//! tools frame them as the data plane keeps them and hand the batch to the
//! tenant's writer, which judges it against the caller's grants in commit
//! order; nothing here decides whether a write is allowed.

use engram_access::{
    Boundary, Decision, Grant, GrantSet, Holder, Scope, Target, Verb, Wanted, decide,
};
use engram_boundary::{BoundaryError, Principal, Tokens};
use engram_contract::{
    AccessBoundaryEntry, AccessGrantEntry, AccessGrantRequest, AccessGrantRequestAction,
    AccessGrantResult, AccessGrantResultOutcome, AccessHolder, AccessHolderKind, AccessListRequest,
    AccessListResult, AccessScope, AccessScopeKind, AccessVerb, ErrorCode, ItemId, Position,
};
use engram_data::authorize::{
    Caller, all_kept_grants, boundary_key, boundary_payload, grant_key, grant_payload,
    in_force_parts, kept_boundaries, kept_grants, no_grant,
};
use engram_data::keys::DEFAULT_DOMAIN;
use engram_data::scope::ReadScope;
use engram_data::{Answer, StateView, domain, state, structure};
use engram_kernel::{BOUNDARY_TYPE, BUILT_IN, Batch, Envelope, GRANT_TYPE, SYSTEM_DOMAIN, Schema};
use serde_json::{Value, json};

use crate::{TenantRuntime, attribution, minted, open_view, parse, to_value};

/// Who the writer judges a batch for.
pub(crate) fn caller(principal: &Principal) -> Caller {
    Caller {
        identity: principal.identity.clone(),
        initial: principal.initial.clone(),
    }
}

fn invalid(message: impl Into<String>) -> BoundaryError {
    BoundaryError::InvalidRequest(message.into())
}

fn unreadable(error: &engram_data::ports::StateError) -> BoundaryError {
    BoundaryError::Named(
        ErrorCode::Maintenance,
        format!("the grants cannot be read: {error:?}"),
    )
}

/// The verb a wire verb names.
fn verb_of(verb: AccessVerb) -> Verb {
    match verb {
        AccessVerb::Read => Verb::Read,
        AccessVerb::Write => Verb::Write,
        AccessVerb::Define => Verb::Define,
        AccessVerb::Erase => Verb::Erase,
        AccessVerb::Share => Verb::Share,
    }
}

fn wire_verb(verb: Verb) -> AccessVerb {
    match verb {
        Verb::Read => AccessVerb::Read,
        Verb::Write => AccessVerb::Write,
        Verb::Define => AccessVerb::Define,
        Verb::Erase => AccessVerb::Erase,
        Verb::Share => AccessVerb::Share,
    }
}

fn holder_of(holder: &AccessHolder) -> Holder {
    match holder.kind {
        AccessHolderKind::Principal => Holder::Principal(holder.name.to_string()),
        AccessHolderKind::Group => Holder::Group(holder.name.to_string()),
    }
}

fn wire_holder(holder: &Holder) -> Result<AccessHolder, BoundaryError> {
    let (kind, name) = match holder {
        Holder::Principal(name) => (AccessHolderKind::Principal, name),
        Holder::Group(name) => (AccessHolderKind::Group, name),
    };
    Ok(AccessHolder {
        kind,
        name: name
            .clone()
            .try_into()
            .map_err(|_| invalid("a kept grant names an empty holder"))?,
    })
}

/// A wire scope as the decision reads it. Every member a kind does not
/// take must be absent; a domain it names must be one the caller reads in,
/// and a type a declared type of that domain.
async fn scope_of(
    scope: &AccessScope,
    view: &dyn StateView,
    caller: &Caller,
) -> Result<Scope, BoundaryError> {
    let domain = scope.domain.clone().map(String::from);
    let prefix = scope.prefix.clone().map(String::from);
    let type_ = scope.type_.clone().map(String::from);
    match (scope.kind, domain, prefix, type_) {
        (AccessScopeKind::Tenant, None, None, None) => Ok(Scope::Tenant),
        (AccessScopeKind::Domain, Some(domain), None, None) => {
            Ok(Scope::Domain(known(view, caller, domain).await?))
        }
        (AccessScopeKind::Prefix, Some(domain), Some(prefix), None) => Ok(Scope::Prefix {
            domain: known(view, caller, domain).await?,
            prefix,
        }),
        (AccessScopeKind::Type, Some(domain), None, Some(name)) => {
            let domain = known(view, caller, domain).await?;
            let schema = state::schema(view, &domain)
                .await
                .map_err(|error| unreadable(&error))?;
            let declared = BUILT_IN.iter().any(|(built_in, _)| *built_in == name)
                || schema.find(&name).is_some();
            if !declared {
                return Err(BoundaryError::Named(
                    ErrorCode::TypeNotFound,
                    format!("`{name}` is not a declared type of `{domain}`"),
                ));
            }
            Ok(Scope::Type { domain, name })
        }
        _ => Err(invalid(
            "a tenant scope takes no other member; a domain scope takes domain; a prefix scope \
             takes domain and prefix; a type scope takes domain and type",
        )),
    }
}

/// A domain a scope names, when it exists and the caller reads in it; any
/// other is answered as one that does not exist.
async fn known(
    view: &dyn StateView,
    caller: &Caller,
    name: String,
) -> Result<String, BoundaryError> {
    let exists = domain::exists(view, &name)
        .await
        .map_err(|error| unreadable(&error))?;
    let reads = ReadScope::of(view, caller, &name)
        .await
        .map_err(|error| unreadable(&error))?
        .reads_in_domain();
    if exists && reads {
        Ok(name)
    } else {
        Err(domain_not_found(&name))
    }
}

/// The answer for a domain the tenant does not have, or that the caller
/// reads nothing in: the same for both.
pub(crate) fn domain_not_found(name: &str) -> BoundaryError {
    BoundaryError::Named(
        ErrorCode::DomainNotFound,
        format!("there is no domain `{name}`"),
    )
}

/// A kept text as a constrained wire string; a kept scope's texts are never
/// empty, so nothing is lost.
fn text<T: TryFrom<String>>(value: &str) -> Option<T> {
    T::try_from(value.to_owned()).ok()
}

fn wire_scope(scope: &Scope) -> AccessScope {
    let (kind, domain, prefix, type_) = match scope {
        Scope::Tenant => (AccessScopeKind::Tenant, None, None, None),
        Scope::Domain(domain) => (AccessScopeKind::Domain, text(domain), None, None),
        Scope::Prefix { domain, prefix } => {
            (AccessScopeKind::Prefix, text(domain), text(prefix), None)
        }
        Scope::Type { domain, name } => (AccessScopeKind::Type, text(domain), None, text(name)),
    };
    AccessScope {
        kind,
        domain,
        prefix,
        type_,
    }
}

fn act(verb: Verb, scope: &Scope) -> Wanted {
    Wanted::Act {
        verb,
        at: Target::Scope(scope.clone()),
    }
}

/// The node of a system type a key names, if one is current.
async fn kept(
    view: &dyn StateView,
    type_name: &str,
    key: &str,
) -> Result<Option<ItemId>, BoundaryError> {
    let number = Schema::system()
        .find(type_name)
        .map(|decl| decl.number)
        .ok_or_else(|| invalid("the system schema has no such type"))?;
    structure::node_in(view, SYSTEM_DOMAIN, number, key)
        .await
        .map_err(|error| unreadable(&error))
}

/// The grants `caller` is judged by in `view`: with the boundaries, or,
/// for setting and removing a boundary, without them.
async fn judged_by(
    view: &dyn StateView,
    caller: &Caller,
    boundaries: Boundaries,
) -> Result<GrantSet, BoundaryError> {
    let (grants, kept) = in_force_parts(view, caller)
        .await
        .map_err(|error| unreadable(&error))?;
    Ok(match boundaries {
        Boundaries::Apply => GrantSet::new(grants, kept),
        Boundaries::Above => GrantSet::new(grants, []),
    })
}

/// Whether the boundaries in force bear on a decision.
#[derive(Clone, Copy)]
enum Boundaries {
    Apply,
    /// A boundary is set and removed from above it.
    Above,
}

/// Refuse unless `caller` may have every one of `wanted`.
fn may(caller: &Caller, wanted: &[Wanted], grants: &GrantSet) -> Result<(), BoundaryError> {
    for want in wanted {
        if let Decision::Refused(missing) = decide(&caller.identity, want, grants) {
            return Err(BoundaryError::Named(
                ErrorCode::NoGrant,
                no_grant(&caller.identity, &missing, grants),
            ));
        }
    }
    Ok(())
}

/// The answer the writer gave a governance batch, in the tool's shape. An
/// item that is gone by the time a removal lands was removed by someone
/// else: what was asked already holds.
fn governed(answer: Answer, watermark: Position) -> Result<AccessGrantResult, BoundaryError> {
    let item = |settled: &[engram_data::record::RecordedSettled]| {
        settled.iter().find_map(|settled| match settled {
            engram_data::record::RecordedSettled::Item { item_id, .. } => Some(item_id.clone()),
            engram_data::record::RecordedSettled::Type { .. } => None,
        })
    };
    match answer {
        Answer::Applied { receipt, .. } | Answer::Replayed { receipt } => Ok(AccessGrantResult {
            outcome: AccessGrantResultOutcome::Applied,
            item_id: item(&receipt.settled),
            position: receipt.position,
        }),
        Answer::Unchanged { settled, position } => Ok(AccessGrantResult {
            outcome: AccessGrantResultOutcome::Unchanged,
            item_id: item(&settled),
            position,
        }),
        Answer::Rejected { violations }
            if violations
                .iter()
                .all(|violation| violation.code == ErrorCode::NotFound) =>
        {
            Ok(AccessGrantResult {
                outcome: AccessGrantResultOutcome::Unchanged,
                item_id: None,
                position: watermark,
            })
        }
        Answer::Rejected { violations } => {
            let first = violations.into_iter().next();
            Err(BoundaryError::Named(
                first.as_ref().map_or(ErrorCode::InvalidRequest, |v| v.code),
                first.map_or_else(|| "the request was refused".to_owned(), |v| v.message),
            ))
        }
        Answer::Conflict { code, message, .. } | Answer::NotServable { code, message } => {
            Err(BoundaryError::Named(code, message))
        }
        Answer::NoGrant { message } => Err(BoundaryError::Named(ErrorCode::NoGrant, message)),
    }
}

/// What a governance request keeps or removes: a grant or a boundary, by
/// its system type, key and payload.
struct Kept {
    type_name: &'static str,
    key: String,
    payload: Value,
}

/// `access_grant`: give, take back, set or remove.
pub(crate) async fn grant(
    runtime: &TenantRuntime,
    tokens: &Tokens,
    principal: &Principal,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    let request: AccessGrantRequest = parse(arguments)?;
    let caller = caller(principal);
    // The view is let go before the writer is waited on: the writer cannot
    // apply a group while a view of the tenant's state is held.
    let (envelope, watermark) = match framed(runtime, tokens, principal, &request, &caller).await? {
        Framed::Batch(envelope, watermark) => (*envelope, watermark),
        Framed::Answered(result) => return Ok(to_value(&result)),
    };
    let answer = runtime
        .writer
        .govern(
            request.operation_id,
            &Batch {
                envelopes: vec![envelope],
            },
            &caller,
        )
        .await;
    Ok(to_value(&governed(answer, watermark)?))
}

/// What a governance request comes to before the writer: the envelope to
/// commit and where the store stood, or an answer that needs no commit.
enum Framed {
    Batch(Box<Envelope>, Position),
    Answered(AccessGrantResult),
}

async fn framed(
    runtime: &TenantRuntime,
    tokens: &Tokens,
    principal: &Principal,
    request: &AccessGrantRequest,
    caller: &Caller,
) -> Result<Framed, BoundaryError> {
    let view = open_view(runtime, &principal.tenant).await?;
    let view = view.as_ref();
    let scope = scope_of(&request.scope, view, caller).await?;
    let removing = matches!(
        request.action,
        AccessGrantRequestAction::Revoke | AccessGrantRequestAction::BoundaryRemove
    );
    let (kept, wanted, boundaries) = match request.action {
        AccessGrantRequestAction::Grant | AccessGrantRequestAction::Revoke => {
            let (Some(holder), Some(verb)) = (&request.holder, request.verb) else {
                return Err(invalid("grant and revoke take holder, scope and verb"));
            };
            let grant = Grant {
                holder: holder_of(holder),
                scope: scope.clone(),
                verb: verb_of(verb),
            };
            if removing && tokens.table().gives(&principal.tenant.to_string(), &grant) {
                return Err(invalid(
                    "the deployment gives this grant in its identity file; it is taken back there",
                ));
            }
            let wanted = vec![act(Verb::Share, &scope), act(grant.verb, &scope)];
            let kept = Kept {
                type_name: GRANT_TYPE,
                key: grant_key(&grant),
                payload: grant_payload(&grant),
            };
            (kept, wanted, Boundaries::Apply)
        }
        AccessGrantRequestAction::BoundarySet | AccessGrantRequestAction::BoundaryRemove => {
            let Scope::Prefix { domain, prefix } = &scope else {
                return Err(invalid("an inheritance boundary is set on a prefix scope"));
            };
            if request.holder.is_some() || request.verb.is_some() {
                return Err(invalid("a boundary takes a prefix scope and nothing else"));
            }
            let boundary = Boundary {
                domain: domain.clone(),
                prefix: prefix.clone(),
            };
            let kept = Kept {
                type_name: BOUNDARY_TYPE,
                key: boundary_key(&boundary),
                payload: boundary_payload(&boundary),
            };
            (kept, vec![act(Verb::Share, &scope)], Boundaries::Above)
        }
    };
    let tool = "access_grant";
    let envelope = if removing {
        let Some(item_id) = kept_node(view, &kept).await? else {
            // Nothing to take back: say so only to someone who could have.
            may(caller, &wanted, &judged_by(view, caller, boundaries).await?)?;
            return Ok(Framed::Answered(AccessGrantResult {
                outcome: AccessGrantResultOutcome::Unchanged,
                item_id: None,
                position: view.watermark(),
            }));
        };
        Envelope {
            kind: "item_delete".to_owned(),
            target: engram_kernel::Target::Item { item_id },
            payload: json!({ "form": "delete" }),
            based_on: None,
            attribution: attribution(&principal.subject, tool),
        }
    } else {
        Envelope {
            kind: "node_put".to_owned(),
            target: engram_kernel::Target::Key {
                node_type: kept.type_name.to_owned(),
                key: kept.key,
                item_id: minted(runtime)?,
            },
            payload: kept.payload,
            based_on: None,
            attribution: attribution(&principal.subject, tool),
        }
    };
    Ok(Framed::Batch(Box::new(envelope), view.watermark()))
}

async fn kept_node(view: &dyn StateView, kept: &Kept) -> Result<Option<ItemId>, BoundaryError> {
    self::kept(view, kept.type_name, &kept.key).await
}

/// `access_list`: the caller's own grants, or every grant and boundary at
/// or below a scope.
pub(crate) async fn list(
    runtime: &TenantRuntime,
    principal: &Principal,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    let request: AccessListRequest = parse(arguments)?;
    let caller = caller(principal);
    let view = open_view(runtime, &principal.tenant).await?;
    let view = view.as_ref();
    let position = view.watermark();
    if let Some(requested) = &request.at_least
        && requested.0 > position.0
    {
        return Err(BoundaryError::Named(
            ErrorCode::NotCaughtUp,
            format!(
                "the store stands at {}; asked for at least {}",
                position.0, requested.0
            ),
        ));
    }
    let entry = |grant: &Grant, initial: bool, item_id: Option<ItemId>| {
        Ok::<_, BoundaryError>(AccessGrantEntry {
            holder: wire_holder(&grant.holder)?,
            scope: wire_scope(&grant.scope),
            verb: wire_verb(grant.verb),
            initial,
            item_id,
        })
    };
    let mut grants = Vec::new();
    let mut boundaries = Vec::new();
    match &request.scope {
        None => {
            let own: Vec<Holder> =
                std::iter::once(Holder::Principal(caller.identity.actor.name.clone()))
                    .chain(
                        caller
                            .identity
                            .actor
                            .groups
                            .iter()
                            .map(|group| Holder::Group(group.clone())),
                    )
                    .collect();
            for grant in caller
                .initial
                .iter()
                .filter(|grant| own.contains(&grant.holder))
            {
                grants.push(entry(grant, true, None)?);
            }
            for holder in &own {
                for (item_id, grant) in kept_grants(view, holder)
                    .await
                    .map_err(|error| unreadable(&error))?
                {
                    grants.push(entry(&grant, false, Some(item_id))?);
                }
            }
        }
        Some(scope) => {
            let scope = scope_of(scope, view, &caller).await?;
            let judged = judged_by(view, &caller, Boundaries::Apply).await?;
            may(&caller, &[act(Verb::Share, &scope)], &judged)?;
            // Listed as the change feed tells them: under the scope asked
            // for, and shown to the caller by the same read scope. Whom a
            // grant or a boundary is shown to does not depend on the read's
            // domain: each names its own.
            let shown = ReadScope::of(view, &caller, DEFAULT_DOMAIN)
                .await
                .map_err(|error| unreadable(&error))?;
            for (item_id, grant) in all_kept_grants(view)
                .await
                .map_err(|error| unreadable(&error))?
            {
                if scope.covers(&grant.scope) && shown.shares(grant.scope.clone()) {
                    grants.push(entry(&grant, false, Some(item_id))?);
                }
            }
            for (item_id, boundary) in kept_boundaries(view)
                .await
                .map_err(|error| unreadable(&error))?
            {
                let at = Scope::Prefix {
                    domain: boundary.domain.clone(),
                    prefix: boundary.prefix.clone(),
                };
                if scope.covers(&at) && shown.bounds(at) {
                    boundaries.push(AccessBoundaryEntry {
                        domain: boundary.domain,
                        prefix: boundary.prefix,
                        item_id,
                    });
                }
            }
        }
    }
    Ok(to_value(&AccessListResult {
        grants,
        boundaries,
        position,
    }))
}
