//! What a change of a domain's definition does to the states it admits.
//!
//! A definition admits a set of states; the more it says, the fewer. A
//! change is relaxing when every state the old definition admits the new
//! one admits too, tightening when the other way round, equivalent when
//! both, and incomparable when neither. The classes come from the
//! structure of the two definitions, element by element: a field's
//! presence and value type, a type's ends, the guards that refuse, and per
//! edge type the properties and degree bounds its shapes add up to. What
//! only warns refuses nothing and does not count. The class of a whole
//! change is the join of its elements' classes. Whether one guard entails
//! another is not decided: a guard whose program changed is incomparable.
//! A policy says how values are kept, not which states are admitted, and
//! policies are not ordered here: a change of the policy is incomparable,
//! so it waits for its activation.

use std::collections::{BTreeMap, BTreeSet};

use engram_contract::ErrorCode;

use crate::constraint::{Bounds, ConstraintDecl, Severity};
use crate::kinds::{self, Read};
use crate::policy::Policy;
use crate::schema::{Change, Evolving, FieldDecl, FieldType, Schema, TypeDecl, declare};
use crate::{Envelope, FieldValue, Violation};

/// How a change relates the states two definitions admit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Equivalent,
    Relaxing,
    Tightening,
    Incomparable,
}

impl Class {
    /// The class of two changes made together.
    #[must_use]
    pub fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Equivalent, other) | (other, Self::Equivalent) => other,
            (one, two) if one == two => one,
            _ => Self::Incomparable,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Equivalent => "equivalent",
            Self::Relaxing => "relaxing",
            Self::Tightening => "tightening",
            Self::Incomparable => "incomparable",
        }
    }
}

/// One element a change touched, and what it did to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cause {
    /// A type, `type.field`, `type.from` or `type.to`, a guard's name, or
    /// `edge_type.property` of a shape.
    pub element: String,
    pub class: Class,
    pub change: String,
}

/// A change's class and the elements that made it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Classification {
    pub class: Class,
    pub causes: Vec<Cause>,
}

/// A domain's definition as a change compares it: its types, the
/// constraints of its covenant, and its policy.
#[derive(Clone, Copy, Debug)]
pub struct Definition<'a> {
    pub types: &'a [TypeDecl],
    pub constraints: &'a [ConstraintDecl],
    pub policy: &'a Policy,
}

/// Classify the change from `old` to `new`.
pub fn classify(old: &Definition<'_>, new: &Definition<'_>) -> Classification {
    let mut causes = Vec::new();
    types(old.types, new.types, &mut causes);
    guards(old.constraints, new.constraints, &mut causes);
    shapes(old.constraints, new.constraints, &mut causes);
    policies(old.policy, new.policy, &mut causes);
    let class = causes
        .iter()
        .fold(Class::Equivalent, |class, cause| class.join(cause.class));
    Classification { class, causes }
}

/// The class of the policy: none when its rules are the same in any order,
/// incomparable when they differ.
fn policies(old: &Policy, new: &Policy, causes: &mut Vec<Cause>) {
    let within =
        |one: &Policy, other: &Policy| one.rules.iter().all(|rule| other.rules.contains(rule));
    if !(within(old, new) && within(new, old)) {
        cause(
            causes,
            "policy".to_owned(),
            Class::Incomparable,
            "the policy changed; policies are not ordered, so it waits for its activation",
        );
    }
}

fn cause(causes: &mut Vec<Cause>, element: String, class: Class, change: &str) {
    causes.push(Cause {
        element,
        class,
        change: change.to_owned(),
    });
}

/// The classes of the types: those added and removed, and in those that
/// stay, their fields and ends.
fn types(old: &[TypeDecl], new: &[TypeDecl], causes: &mut Vec<Cause>) {
    for decl in new {
        match old.iter().find(|known| known.name == decl.name) {
            None => cause(causes, decl.name.clone(), Class::Relaxing, "type added"),
            Some(known) if known.kind != decl.kind => cause(
                causes,
                decl.name.clone(),
                Class::Incomparable,
                "type changed kind",
            ),
            Some(known) => {
                fields(known, decl, causes);
                for (side, was, stands) in [
                    ("from", &known.from, &decl.from),
                    ("to", &known.to, &decl.to),
                ] {
                    let element = || format!("{}.{side}", decl.name);
                    if stands.iter().any(|end| !was.contains(end)) {
                        cause(causes, element(), Class::Relaxing, "end type added");
                    }
                    if was.iter().any(|end| !stands.contains(end)) {
                        cause(causes, element(), Class::Tightening, "end type removed");
                    }
                }
            }
        }
    }
    for known in old {
        if !new.iter().any(|decl| decl.name == known.name) {
            cause(
                causes,
                known.name.clone(),
                Class::Tightening,
                "type removed",
            );
        }
    }
}

fn fields(known: &TypeDecl, decl: &TypeDecl, causes: &mut Vec<Cause>) {
    let element = |field: &FieldDecl| format!("{}.{}", decl.name, field.name);
    for field in &decl.fields {
        match known.fields.iter().find(|was| was.name == field.name) {
            None if field.required => {
                cause(
                    causes,
                    element(field),
                    Class::Tightening,
                    "required field added",
                );
            }
            None => cause(
                causes,
                element(field),
                Class::Relaxing,
                "optional field added",
            ),
            Some(was) if was.value != field.value => {
                cause(
                    causes,
                    element(field),
                    Class::Incomparable,
                    "value type changed",
                );
            }
            Some(was) if field.required && !was.required => {
                cause(
                    causes,
                    element(field),
                    Class::Tightening,
                    "optional became required",
                );
            }
            Some(was) if was.required && !field.required => {
                cause(
                    causes,
                    element(field),
                    Class::Relaxing,
                    "required became optional",
                );
            }
            Some(_) => {}
        }
    }
    for was in &known.fields {
        if !decl.fields.iter().any(|field| field.name == was.name) {
            cause(causes, element(was), Class::Tightening, "field removed");
        }
    }
}

/// The guards that refuse: one on a type with a program, by name.
fn refusing_guards(constraints: &[ConstraintDecl]) -> BTreeMap<(&str, &str), &str> {
    constraints
        .iter()
        .filter_map(|decl| match decl {
            ConstraintDecl::Guard {
                name,
                on_type,
                program,
                severity: Severity::Error,
            } => Some(((on_type.as_str(), program.as_str()), name.as_str())),
            ConstraintDecl::Guard { .. } | ConstraintDecl::Shape { .. } => None,
        })
        .collect()
}

fn guards(old: &[ConstraintDecl], new: &[ConstraintDecl], causes: &mut Vec<Cause>) {
    let (was, stands) = (refusing_guards(old), refusing_guards(new));
    for (key, name) in &stands {
        if !was.contains_key(key) {
            cause(causes, (*name).to_owned(), Class::Tightening, "guard added");
        }
    }
    for (key, name) in &was {
        if !stands.contains_key(key) {
            cause(causes, (*name).to_owned(), Class::Relaxing, "guard removed");
        }
    }
}

/// What the shapes on one edge type add up to: each property any of them
/// has, the centers, and the narrowest bounds. Only shapes that refuse
/// count.
#[derive(Debug, Default, PartialEq, Eq)]
struct Drawn {
    functional: bool,
    inverse_functional: bool,
    acyclic: bool,
    centers: BTreeSet<String>,
    out: (u64, Option<u64>),
    into: (u64, Option<u64>),
}

fn narrowed((min, max): (u64, Option<u64>), bounds: Bounds) -> (u64, Option<u64>) {
    let min = bounds.min.map_or(min, |low| min.max(low));
    let max = match (max, bounds.max) {
        (Some(one), Some(two)) => Some(one.min(two)),
        (one, two) => one.or(two),
    };
    (min, max)
}

fn drawn(constraints: &[ConstraintDecl]) -> BTreeMap<&str, Drawn> {
    let mut drawn: BTreeMap<&str, Drawn> = BTreeMap::new();
    for decl in constraints {
        let ConstraintDecl::Shape {
            edge_type,
            functional,
            inverse_functional,
            acyclic,
            out,
            into,
            center,
            severity: Severity::Error,
            ..
        } = decl
        else {
            continue;
        };
        let on = drawn.entry(edge_type.as_str()).or_default();
        on.functional |= functional;
        on.inverse_functional |= inverse_functional;
        on.acyclic |= acyclic;
        on.centers.extend(center.iter().cloned());
        on.out = narrowed(on.out, *out);
        on.into = narrowed(on.into, *into);
    }
    drawn
}

/// How the degrees a bound admits relate: the same, fewer, more, or
/// neither.
fn interval(
    (old_min, old_max): (u64, Option<u64>),
    (new_min, new_max): (u64, Option<u64>),
) -> Class {
    let below = |one: Option<u64>, two: Option<u64>| match (one, two) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(one), Some(two)) => one <= two,
    };
    let narrower = new_min >= old_min && below(new_max, old_max);
    let wider = new_min <= old_min && below(old_max, new_max);
    match (narrower, wider) {
        (true, true) => Class::Equivalent,
        (true, false) => Class::Tightening,
        (false, true) => Class::Relaxing,
        (false, false) => Class::Incomparable,
    }
}

fn shapes(old: &[ConstraintDecl], new: &[ConstraintDecl], causes: &mut Vec<Cause>) {
    let (was, stands) = (drawn(old), drawn(new));
    let none = Drawn::default();
    let edge_types: BTreeSet<&str> = was.keys().chain(stands.keys()).copied().collect();
    for edge_type in edge_types {
        let (before, after) = (
            was.get(edge_type).unwrap_or(&none),
            stands.get(edge_type).unwrap_or(&none),
        );
        let element = |property: &str| format!("{edge_type}.{property}");
        for (property, had, has) in [
            ("functional", before.functional, after.functional),
            (
                "inverse_functional",
                before.inverse_functional,
                after.inverse_functional,
            ),
            ("acyclic", before.acyclic, after.acyclic),
        ] {
            match (had, has) {
                (false, true) => cause(
                    causes,
                    element(property),
                    Class::Tightening,
                    "property added",
                ),
                (true, false) => cause(
                    causes,
                    element(property),
                    Class::Relaxing,
                    "property removed",
                ),
                _ => {}
            }
        }
        if after.centers.difference(&before.centers).next().is_some() {
            cause(causes, element("center"), Class::Tightening, "center added");
        }
        if before.centers.difference(&after.centers).next().is_some() {
            cause(causes, element("center"), Class::Relaxing, "center removed");
        }
        for (way, had, has) in [
            ("out", before.out, after.out),
            ("in", before.into, after.into),
        ] {
            let class = interval(had, has);
            if class != Class::Equivalent {
                cause(causes, element(way), class, "degree bounds changed");
            }
        }
    }
}

fn admitted(value: FieldType, held: &FieldValue) -> bool {
    match (value, held) {
        (FieldType::Text, FieldValue::Text(_))
        | (FieldType::Integer, FieldValue::Integer(_))
        | (FieldType::Number, FieldValue::Number(_))
        | (FieldType::Boolean, FieldValue::Boolean(_)) => true,
        (FieldType::Time, FieldValue::Time(moment)) => crate::structure::is_timestamp(moment),
        _ => false,
    }
}

fn failed(code: ErrorCode, field: &str, message: String) -> Violation {
    Violation {
        index: 0,
        code,
        path: None,
        message,
        details: vec![("field".to_owned(), field.to_owned())],
        rule: None,
    }
}

/// What `decl` says of a stored value's fields, by their numbers: each
/// field it does not declare, each value not of its declared type, and
/// each required field missing. A value it admits gives nothing.
pub fn admits(decl: &TypeDecl, fields: &[(u64, FieldValue)]) -> Vec<Violation> {
    let mut found = Vec::new();
    for (number, held) in fields {
        match decl.fields.iter().find(|field| field.number == *number) {
            None => found.push(failed(
                ErrorCode::FieldUndeclared,
                &number.to_string(),
                format!(
                    "`{}` no longer declares the field numbered {number}",
                    decl.name
                ),
            )),
            Some(field) if !admitted(field.value, held) => found.push(failed(
                ErrorCode::FieldType,
                &field.name,
                format!(
                    "`{}.{}` no longer holds a value of its type",
                    decl.name, field.name
                ),
            )),
            Some(_) => {}
        }
    }
    for field in decl.fields.iter().filter(|field| field.required) {
        if !fields.iter().any(|(number, _)| *number == field.number) {
            found.push(failed(
                ErrorCode::FieldMissing,
                &field.name,
                format!("`{}.{}` is required and missing", decl.name, field.name),
            ));
        }
    }
    found
}

/// The schema the type declarations among `envelopes` leave `schema` at,
/// taken in order as an activation takes them, or the violations of those
/// that cannot be taken; `evolving` says what a declaration may do.
///
/// # Errors
/// Each declaration that does not read, or is refused, with its index.
pub fn declared(
    schema: &Schema,
    envelopes: &[Envelope],
    evolving: Evolving,
) -> Result<Schema, Vec<Violation>> {
    let mut schema = schema.clone();
    let mut refused = Vec::new();
    for (index, envelope) in envelopes.iter().enumerate() {
        let asked = match kinds::resolve(envelope) {
            Ok((_, Read::Type(asked))) => asked,
            Ok(_) => continue,
            Err(mut violation) => {
                violation.index = index;
                refused.push(violation);
                continue;
            }
        };
        match declare(&schema, &asked, evolving) {
            Ok(Change::Declared {
                decl,
                next_type,
                next_field,
            }) => {
                schema.version += 1;
                schema.next_type = next_type;
                schema.next_field = next_field;
                schema.types.retain(|known| known.name != decl.name);
                schema.types.push(decl);
            }
            Ok(Change::Unchanged(_)) => {}
            Err(denied) => refused.push(Violation {
                index,
                code: denied.code,
                path: None,
                message: denied.message,
                details: denied.details,
                rule: None,
            }),
        }
    }
    if refused.is_empty() {
        Ok(schema)
    } else {
        Err(refused)
    }
}
