//! `domain_create`: a tenant's domains, each created once through the
//! writer as a node of the system domain.

use engram_access::{Decision, Scope, Target, Verb, Wanted, decide};
use engram_boundary::{BoundaryError, Principal};
use engram_contract::{
    Domain, DomainCreateRequest, DomainCreateResult, DomainCreateResultOutcome, ErrorCode, Position,
};
use engram_data::authorize::{in_force, no_grant};
use engram_data::{Answer, domain};
use engram_kernel::{Batch, DOMAIN_TYPE, Envelope};
use serde_json::{Value, json};

use crate::access::caller;
use crate::{TenantRuntime, attribution, minted, open_view, parse, to_value};

fn unreadable(error: &engram_data::ports::StateError) -> BoundaryError {
    BoundaryError::Named(
        ErrorCode::Maintenance,
        format!("the tenant's domains cannot be read: {error:?}"),
    )
}

fn result(outcome: DomainCreateResultOutcome, name: &Domain, position: Position) -> Value {
    to_value(&DomainCreateResult {
        outcome,
        domain: name.clone(),
        position,
    })
}

/// `domain_create`: create a domain, or say where the one of that name was
/// created. Only a caller who may define the domain is told either.
pub(crate) async fn create(
    runtime: &TenantRuntime,
    principal: &Principal,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    let request: DomainCreateRequest = parse(arguments)?;
    let name = request.name;
    if !domain::well_formed(&name) {
        return Err(BoundaryError::InvalidRequest(format!(
            "`{}` is not a domain name: lowercase letters, digits and hyphens, starting with a \
             letter or a digit",
            name.as_str()
        )));
    }
    let caller = caller(principal);
    // The view is let go before the writer is waited on.
    let standing = {
        let view = open_view(runtime, &principal.tenant).await?;
        let view = view.as_ref();
        let grants = in_force(view, &caller)
            .await
            .map_err(|error| unreadable(&error))?;
        let wanted = Wanted::Act {
            verb: Verb::Define,
            at: Target::Scope(Scope::Domain(name.to_string())),
        };
        if let Decision::Refused(missing) = decide(&caller.identity, &wanted, &grants) {
            return Err(BoundaryError::Named(
                ErrorCode::NoGrant,
                no_grant(&caller.identity, &missing, &grants),
            ));
        }
        domain::created_at(view, &name)
            .await
            .map_err(|error| unreadable(&error))?
    };
    if let Some(position) = standing {
        return Ok(result(
            DomainCreateResultOutcome::Unchanged,
            &name,
            position,
        ));
    }
    let envelope = Envelope {
        kind: "node_put".to_owned(),
        target: engram_kernel::Target::Key {
            node_type: DOMAIN_TYPE.to_owned(),
            key: name.to_string(),
            item_id: minted(runtime)?,
        },
        payload: json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution(&principal.subject, "domain_create"),
    };
    let answer = runtime
        .writer
        .govern(
            None,
            &Batch {
                envelopes: vec![envelope],
            },
            &caller,
        )
        .await;
    match answer {
        Answer::Applied { receipt, .. } | Answer::Replayed { receipt } => Ok(result(
            DomainCreateResultOutcome::Applied,
            &name,
            receipt.position,
        )),
        // Another call created it first: say where.
        Answer::Unchanged { .. } => {
            let view = open_view(runtime, &principal.tenant).await?;
            let position = domain::created_at(view.as_ref(), &name)
                .await
                .map_err(|error| unreadable(&error))?
                .ok_or_else(|| {
                    BoundaryError::Named(
                        ErrorCode::Internal,
                        "a domain the writer found standing is not there".to_owned(),
                    )
                })?;
            Ok(result(
                DomainCreateResultOutcome::Unchanged,
                &name,
                position,
            ))
        }
        Answer::NoGrant { message } => Err(BoundaryError::Named(ErrorCode::NoGrant, message)),
        Answer::Conflict { code, message, .. } | Answer::NotServable { code, message } => {
            Err(BoundaryError::Named(code, message))
        }
        Answer::Rejected { violations } => {
            let first = violations.into_iter().next();
            Err(BoundaryError::Named(
                first.as_ref().map_or(ErrorCode::InvalidRequest, |v| v.code),
                first.map_or_else(|| "the domain was refused".to_owned(), |v| v.message),
            ))
        }
    }
}
