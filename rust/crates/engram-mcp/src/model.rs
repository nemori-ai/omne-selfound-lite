//! `model_read` and `model_change`: a domain's definition as it stands, and
//! changing it through changesets. What a changeset may do in which state
//! is the data plane's; this face parses the request and words the answer.

use engram_boundary::{BoundaryError, Principal};
use engram_contract::{
    ChangesetDraft, ChangesetStatus, Classification, ClassificationCausesItem,
    ClassificationCausesItemClass, ClassificationClass, Constraint, DryRunReport, EffectivePolicy,
    ErrorCode, GuardCheck, GuardCheckLiveness, ModelChangeRequest, ModelChangeRequestAction,
    ModelChangeResult, ModelChangeResultOutcome, ModelReadRequest, ModelReadResult,
    ModelReadResultOutcome, PolicySource, PolicySourceLayer, TypeListResult,
};
use engram_data::Source;
use engram_data::bucket::Rejection;
use engram_data::graph::list_types;
use engram_data::model::{
    self, Apply, Changed, Changeset, Draft, DryRun, Governing, LIFETIME_SECONDS, Status,
};
use engram_data::read::ReadError;
use engram_kernel::constraint::Liveness;
use engram_kernel::evolution;
use engram_kernel::policy::{self, Policy};
use serde_json::Value;

use crate::access::caller;
use crate::{TenantRuntime, attribution, parse, to_value};

fn unreadable(error: &impl std::fmt::Debug) -> BoundaryError {
    BoundaryError::Named(
        ErrorCode::Maintenance,
        format!("the domain's definition cannot be read: {error:?}"),
    )
}

fn invalid(message: impl Into<String>) -> BoundaryError {
    BoundaryError::InvalidRequest(message.into())
}

fn status(status: Status) -> ChangesetStatus {
    match status {
        Status::Open => ChangesetStatus::Open,
        Status::Committed => ChangesetStatus::Committed,
        Status::Abandoned => ChangesetStatus::Abandoned,
    }
}

/// A changeset's draft in the shape `model_read` gives it.
fn drafted(changeset: Changeset) -> Result<ChangesetDraft, BoundaryError> {
    let types = changeset
        .draft
        .types
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()
        .map_err(|error| unreadable(&error))?;
    let constraints = kept_constraints(changeset.draft.constraints)?;
    Ok(ChangesetDraft {
        changeset: changeset.id,
        status: status(changeset.status),
        base_schema: changeset.base.schema,
        base_covenant: changeset.base.covenant,
        types,
        constraints,
        policy: changeset.draft.policy,
        expires_at: format!("unix:{}", changeset.expires_at),
    })
}

/// `model_read`: the definition of the read's domain as it stands, or one
/// changeset's draft and status.
pub(crate) async fn read(source: &Source<'_>, arguments: Value) -> Result<Value, BoundaryError> {
    let request: ModelReadRequest = parse(arguments)?;
    let domain = source.scope.domain();
    let served = list_types(source.view, source.scope, request.at_least.as_ref())
        .await
        .map_err(|error: ReadError| BoundaryError::Named(error.code, error.message))?;
    let (types, schema_version, position) = match served {
        TypeListResult::Served {
            types,
            schema_version,
            position,
        } => (types, schema_version, position),
        TypeListResult::NotCaughtUp {
            requested,
            watermark,
        } => {
            return Err(BoundaryError::Named(
                ErrorCode::NotCaughtUp,
                format!(
                    "the state stands at {} and the read asked for {}",
                    watermark.0, requested.0
                ),
            ));
        }
    };
    let mut result = ModelReadResult {
        outcome: ModelReadResultOutcome::Served,
        domain: engram_contract::Domain::try_from(domain).map_err(|error| unreadable(&error))?,
        position,
        schema_version: None,
        covenant_version: None,
        types: Vec::new(),
        constraints: Vec::new(),
        policy: serde_json::Map::new(),
        effective: None,
        changeset: None,
    };
    if let Some(id) = request.changeset {
        match model::changeset(source.view, domain, &id)
            .await
            .map_err(|error| unreadable(&error))?
        {
            Some(changeset) => result.changeset = Some(drafted(changeset)?),
            None => result.outcome = ModelReadResultOutcome::NotFound,
        }
        return Ok(to_value(&result));
    }
    let covenant = model::covenant(source.view, domain)
        .await
        .map_err(|error| unreadable(&error))?;
    result.schema_version = Some(schema_version);
    result.types = types;
    if let Some(covenant) = covenant {
        result.covenant_version = Some(covenant.version);
        result.policy = covenant.policy;
        result.constraints = kept_constraints(covenant.constraints)?;
    } else {
        result.covenant_version = Some(0);
    }
    if let Some(address) = &request.effective {
        let declared = Policy::parse(&result.policy).map_err(|refusal| unreadable(&refusal))?;
        let path = address.path.as_ref().map(|path| path.as_str());
        result.effective = Some(effective(&declared.effective(&address.type_, path))?);
    }
    Ok(to_value(&result))
}

/// Where a facet's value comes from, in the contract's shape.
fn source_of(source: &policy::Source) -> PolicySource {
    let (layer, target) = match source {
        policy::Source::Default => (PolicySourceLayer::Default, None),
        policy::Source::Rule(on) => match on.parts() {
            ("domain", _) => (PolicySourceLayer::Domain, None),
            ("type", target) => (PolicySourceLayer::Type, target.map(str::to_owned)),
            (_, target) => (PolicySourceLayer::Prefix, target.map(str::to_owned)),
        },
    };
    PolicySource { layer, target }
}

/// A facet's value in the contract's type, read through serde, which spells
/// it the way the rules do.
fn wire<T: serde::de::DeserializeOwned>(value: &impl serde::Serialize) -> Result<T, BoundaryError> {
    serde_json::from_value(to_value(value)).map_err(|error| unreadable(&error))
}

/// The policy that holds at an address, in the contract's shape.
fn effective(held: &policy::Effective) -> Result<EffectivePolicy, BoundaryError> {
    Ok(EffectivePolicy {
        history: wire(&held.history.0)?,
        history_from: source_of(&held.history.1),
        attributes: wire(&held.attributes.0)?,
        attributes_from: source_of(&held.attributes.1),
        lineage: wire(&held.lineage.0)?,
        lineage_from: source_of(&held.lineage.1),
        retention: wire(&held.retention.0)?,
        retention_from: source_of(&held.retention.1),
        as_of: wire(&held.as_of.0)?,
        as_of_from: source_of(&held.as_of.1),
    })
}

/// Whether a facet the request names says anything: `null`, `{}` and `[]`
/// say nothing.
fn says_something(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Object(map)) => !map.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// `model_change` in the domain `domain`: propose a draft, activate or
/// abandon a changeset.
pub(crate) async fn change(
    runtime: &TenantRuntime,
    plan: &engram_data::composition::Plan,
    principal: &Principal,
    domain: &str,
    arguments: Value,
) -> Result<Value, BoundaryError> {
    let request: ModelChangeRequest = parse(arguments)?;
    for (facet, value) in [
        ("query", request.query.as_ref()),
        ("ownership", request.ownership.as_ref()),
        ("lifecycle", request.lifecycle.as_ref()),
    ] {
        if says_something(value) {
            return Err(BoundaryError::Named(
                ErrorCode::Unsupported,
                format!(
                    "`{facet}` cannot be declared here: this deployment does not keep that facet \
                     of a covenant"
                ),
            ));
        }
    }
    let caller = caller(principal);
    let governing = Governing {
        tenant: &principal.tenant,
        writer: &runtime.writer,
        states: runtime.states.as_ref(),
        log: runtime.log.as_ref(),
        keyring: runtime.keyring.as_ref(),
        domain,
        caller: &caller,
        attribution: attribution(&principal.subject, "model_change"),
        now: now(),
        facts: plan.policy_facts(),
    };
    let id = request.changeset.as_ref().map(|id| id.as_str());
    let action = request.action.unwrap_or(ModelChangeRequestAction::Propose);
    if action == ModelChangeRequestAction::Propose {
        let draft = Draft {
            types: request.types.iter().map(to_value).collect(),
            constraints: request.constraints.iter().map(to_value).collect(),
            policy: match request.policy.as_ref().map(to_value) {
                Some(Value::Object(policy)) => policy,
                _ => serde_json::Map::new(),
            },
        };
        let lifetime = request
            .lifetime_seconds
            .map_or(LIFETIME_SECONDS, std::num::NonZeroU64::get);
        let apply = if request.apply.is_some() {
            Apply::IfRelaxing
        } else {
            Apply::OnActivation
        };
        let changed = governing
            .propose(id, draft.clone(), lifetime, apply)
            .await
            .map_err(|refused| BoundaryError::Named(refused.code, refused.message))?;
        let mut result = result_of(changed);
        result.checks = guard_checks(&governing, &draft).await?;
        return Ok(to_value(&result));
    }
    if !(request.types.is_empty()
        && request.constraints.is_empty()
        && request.policy.is_none()
        && request.apply.is_none()
        && request.lifetime_seconds.is_none())
    {
        return Err(invalid(
            "dry_run, activate and abandon take only a changeset; a draft is given with propose",
        ));
    }
    let id = id.ok_or_else(|| invalid("dry_run, activate and abandon name the changeset"))?;
    let named = |refused: model::Refused| BoundaryError::Named(refused.code, refused.message);
    let changed = match action {
        ModelChangeRequestAction::DryRun => {
            let ran = governing.dry_run(id).await.map_err(named)?;
            return Ok(to_value(&dry_run_result(ran, &governing).await?));
        }
        ModelChangeRequestAction::Activate => governing.activate(id).await,
        ModelChangeRequestAction::Abandon => governing.abandon(id).await,
        ModelChangeRequestAction::Propose => unreachable!("a proposal was answered above"),
    };
    Ok(to_value(&result_of(changed.map_err(named)?)))
}

/// What registration tells of each guard of a draft, once the draft is in.
async fn guard_checks(
    governing: &Governing<'_>,
    draft: &Draft,
) -> Result<Vec<GuardCheck>, BoundaryError> {
    Ok(governing
        .checks(draft)
        .await
        .map_err(|refused| BoundaryError::Named(refused.code, refused.message))?
        .into_iter()
        .map(|check| GuardCheck {
            guard: check.guard,
            liveness: match check.liveness {
                Liveness::AlwaysAccepts => GuardCheckLiveness::AlwaysAccepts,
                Liveness::AlwaysRejects => GuardCheckLiveness::AlwaysRejects,
                Liveness::Undecided => GuardCheckLiveness::Undecided,
            },
        })
        .collect())
}

/// A covenant's constraints as they were kept, in the contract's shape.
fn kept_constraints(kept: Vec<Value>) -> Result<Vec<Constraint>, BoundaryError> {
    kept.into_iter()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()
        .map_err(|error| unreadable(&error))
}

/// A classification in the contract's shape.
fn classified(classification: &evolution::Classification) -> Classification {
    let class = |class: evolution::Class| match class {
        evolution::Class::Equivalent => ClassificationClass::Equivalent,
        evolution::Class::Relaxing => ClassificationClass::Relaxing,
        evolution::Class::Tightening => ClassificationClass::Tightening,
        evolution::Class::Incomparable => ClassificationClass::Incomparable,
    };
    let cause_class = |class: evolution::Class| match class {
        evolution::Class::Equivalent => ClassificationCausesItemClass::Equivalent,
        evolution::Class::Relaxing => ClassificationCausesItemClass::Relaxing,
        evolution::Class::Tightening => ClassificationCausesItemClass::Tightening,
        evolution::Class::Incomparable => ClassificationCausesItemClass::Incomparable,
    };
    Classification {
        class: class(classification.class),
        causes: classification
            .causes
            .iter()
            .map(|cause| ClassificationCausesItem {
                element: cause.element.clone(),
                class: cause_class(cause.class),
                change: cause.change.clone(),
            })
            .collect(),
    }
}

/// A dry run's answer: the changeset as it stands, how its draft changes
/// the definition, and what it found.
async fn dry_run_result(
    ran: DryRun,
    governing: &Governing<'_>,
) -> Result<ModelChangeResult, BoundaryError> {
    let position = governing
        .position()
        .await
        .map_err(|refused| BoundaryError::Named(refused.code, refused.message))?;
    let nonconforming = ran.found.nonconforming();
    let wire: Vec<_> = ran
        .found
        .violations
        .into_iter()
        .map(engram_data::commit::on_the_wire_alone)
        .collect();
    let rejection = Rejection::from(wire);
    Ok(ModelChangeResult {
        outcome: ModelChangeResultOutcome::DryRun,
        changeset: ran.changeset,
        status: ChangesetStatus::Open,
        position,
        schema_version: None,
        covenant_version: None,
        violations: Vec::new(),
        buckets: Vec::new(),
        violations_total: None,
        checks: Vec::new(),
        classification: Some(classified(&ran.classification)),
        report: Some(DryRunReport {
            checked: ran.found.checked,
            judged: ran.judged,
            nonconforming,
            violations: rejection.violations,
            buckets: rejection.buckets,
            rebuild: ran.rebuild,
            partial: ran.found.partial,
        }),
    })
}

/// A change's answer in the shape `model_change` gives.
fn result_of(changed: Changed) -> ModelChangeResult {
    let result = |outcome, changeset, position, state| ModelChangeResult {
        outcome,
        changeset,
        status: state,
        position,
        schema_version: None,
        covenant_version: None,
        violations: Vec::new(),
        buckets: Vec::new(),
        violations_total: None,
        checks: Vec::new(),
        classification: None,
        report: None,
    };
    match changed {
        Changed::Proposed {
            changeset,
            position,
            classification,
        } => ModelChangeResult {
            classification: classification.as_ref().map(classified),
            ..result(
                ModelChangeResultOutcome::Proposed,
                changeset,
                position,
                ChangesetStatus::Open,
            )
        },
        Changed::Activated {
            changeset,
            position,
            schema_version,
            covenant_version,
        } => ModelChangeResult {
            schema_version: Some(schema_version),
            covenant_version: Some(covenant_version),
            ..result(
                ModelChangeResultOutcome::Activated,
                changeset,
                position,
                ChangesetStatus::Committed,
            )
        },
        Changed::Abandoned {
            changeset,
            position,
        } => result(
            ModelChangeResultOutcome::Abandoned,
            changeset,
            position,
            ChangesetStatus::Abandoned,
        ),
        Changed::Rejected {
            changeset,
            position,
            violations,
        } => {
            let rejection = Rejection::from(violations);
            ModelChangeResult {
                violations: rejection.violations,
                buckets: rejection.buckets,
                violations_total: Some(rejection.total),
                ..result(
                    ModelChangeResultOutcome::Rejected,
                    changeset,
                    position,
                    ChangesetStatus::Open,
                )
            }
        }
    }
}
