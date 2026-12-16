//! A domain's knowledge policy: what it promises to keep, how long, and
//! how far back it can be read, and where each promise holds.
//!
//! A policy is a list of rules. Each rule sits at one layer, the domain,
//! a type, or a path prefix, and names some of the five facets. For each
//! facet the most specific rule that names it holds: the longest prefix a
//! path starts with, then the item's type, then the domain, then the
//! defaults every domain has. Two rules for one target that give one facet
//! two values conflict. A domain accepts only the promises this deployment
//! can keep; the rest are refused by name.

use engram_contract::ErrorCode;
use serde::{Deserialize, Serialize};

use crate::schema::BUILT_IN;

/// Whether earlier values are kept, and whether a value may change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum History {
    /// Only the latest value is promised.
    Latest,
    /// Every version is kept and readable.
    Versioned,
    /// Every version is kept, and a value once written is not replaced or
    /// deleted: corrections are appended.
    Immutable,
}

/// Whether an item's attributes are versioned with its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Attributes {
    WithValue,
    LatestOnly,
}

/// How far a derived item's provenance can be followed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lineage {
    None,
    Audit,
    Full,
}

/// How long an item is kept, and who can make it go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Retention {
    Forever,
    /// Kept for this many days.
    Period {
        days: u64,
    },
    LegalHold,
    OnRequest,
}

/// Whether an item can be read as it stood at an earlier time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AsOf {
    Unsupported,
    /// Readable as it stood up to this many days back.
    Window {
        days: u64,
    },
}

/// The layer a rule sits at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerKind {
    Domain,
    Type,
    Prefix,
}

/// Where a rule holds.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    Domain,
    /// Items of the type with this name: a declared type, `text` or
    /// `media`.
    Type(String),
    /// Texts and media whose path starts with this prefix.
    Prefix(String),
}

impl Layer {
    /// The layer's name and its target, as a rule names them.
    pub fn parts(&self) -> (&'static str, Option<&str>) {
        match self {
            Self::Domain => ("domain", None),
            Self::Type(name) => ("type", Some(name)),
            Self::Prefix(prefix) => ("prefix", Some(prefix)),
        }
    }
}

/// One rule as a covenant declares it: where it holds, and the facets it
/// names.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub layer: LayerKind,
    /// The type's name or the path prefix; none for the domain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<History>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<Attributes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<Lineage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<Retention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<AsOf>,
}

impl Rule {
    /// Where the rule holds, or why its layer and target do not go
    /// together.
    ///
    /// # Errors
    /// A domain rule with a target, or a type or prefix rule without one.
    pub fn on(&self) -> Result<Layer, Refusal> {
        match (self.layer, &self.target) {
            (LayerKind::Domain, None) => Ok(Layer::Domain),
            (LayerKind::Type, Some(name)) if !name.is_empty() => Ok(Layer::Type(name.clone())),
            (LayerKind::Prefix, Some(prefix)) if !prefix.is_empty() => {
                Ok(Layer::Prefix(prefix.clone()))
            }
            (LayerKind::Domain, Some(_)) => Err(refusal(
                ErrorCode::InvalidRequest,
                "a domain rule names no target".to_owned(),
            )),
            (LayerKind::Type | LayerKind::Prefix, _) => Err(refusal(
                ErrorCode::InvalidRequest,
                "a type rule names its type and a prefix rule its prefix".to_owned(),
            )),
        }
    }

    /// The first facet this rule and `other` both name and give different
    /// values.
    fn clash(&self, other: &Self) -> Option<&'static str> {
        fn differ<T: PartialEq>(one: Option<T>, two: Option<T>) -> bool {
            matches!((one, two), (Some(one), Some(two)) if one != two)
        }
        [
            ("history", differ(self.history, other.history)),
            ("attributes", differ(self.attributes, other.attributes)),
            ("lineage", differ(self.lineage, other.lineage)),
            ("retention", differ(self.retention, other.retention)),
            ("as_of", differ(self.as_of, other.as_of)),
        ]
        .into_iter()
        .find_map(|(facet, differs)| differs.then_some(facet))
    }
}

/// A domain's policy as its covenant declares it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    #[serde(default)]
    pub rules: Vec<Rule>,
}

/// Which layer a facet's value comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// No rule names it: what every domain promises.
    Default,
    Rule(Layer),
}

/// The policy that holds for one item: each facet's value and where it
/// comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Effective {
    pub history: (History, Source),
    pub attributes: (Attributes, Source),
    pub lineage: (Lineage, Source),
    pub retention: (Retention, Source),
    pub as_of: (AsOf, Source),
}

/// Why a policy cannot stand: the code a caller is answered with, and
/// what is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: ErrorCode,
    pub message: String,
}

/// A type name no rule can name, since a type rule names a declared type:
/// what holds for a type declared later.
const UNNAMED_TYPE: &str = "\0";

fn refusal(code: ErrorCode, message: String) -> Refusal {
    Refusal { code, message }
}

/// What a rule's target is called, for a refusal.
fn named(on: &Layer) -> String {
    match on {
        Layer::Domain => "the domain".to_owned(),
        Layer::Type(name) => format!("type `{name}`"),
        Layer::Prefix(prefix) => format!("prefix `{prefix}`"),
    }
}

fn held<T>(found: Option<(T, Layer)>, default: T) -> (T, Source) {
    found.map_or((default, Source::Default), |(value, on)| {
        (value, Source::Rule(on))
    })
}

impl Policy {
    /// Read a policy as a covenant keeps it: an empty object is no rules.
    ///
    /// # Errors
    /// What keeps the value from reading as a policy.
    pub fn parse(value: &serde_json::Map<String, serde_json::Value>) -> Result<Self, Refusal> {
        serde_json::from_value(serde_json::Value::Object(value.clone())).map_err(|error| {
            refusal(
                ErrorCode::InvalidRequest,
                format!("not a policy this deployment reads: {error}"),
            )
        })
    }

    /// The facet `pick` of the most specific rule that names it, for an
    /// item of type `type_name` at `path`: the longest prefix the path
    /// starts with, then the type, then the domain.
    fn most_specific<T: Copy>(
        &self,
        type_name: &str,
        path: Option<&str>,
        pick: impl Fn(&Rule) -> Option<T>,
    ) -> Option<(T, Layer)> {
        let placed: Vec<(Layer, T)> = self
            .rules
            .iter()
            .filter_map(|rule| Some((rule.on().ok()?, pick(rule)?)))
            .collect();
        let prefixed = path.and_then(|path| {
            placed
                .iter()
                .filter_map(|(on, value)| match on {
                    Layer::Prefix(prefix) if path.starts_with(prefix.as_str()) => {
                        Some((prefix.len(), *value, on.clone()))
                    }
                    _ => None,
                })
                .max_by_key(|(length, _, _)| *length)
                .map(|(_, value, on)| (value, on))
        });
        let at = |layer: Layer| {
            placed
                .iter()
                .find(|(on, _)| *on == layer)
                .map(|(on, value)| (*value, on.clone()))
        };
        prefixed
            .or_else(|| at(Layer::Type(type_name.to_owned())))
            .or_else(|| at(Layer::Domain))
    }

    /// The policy that holds for an item of type `type_name` at `path`.
    pub fn effective(&self, type_name: &str, path: Option<&str>) -> Effective {
        Effective {
            history: held(
                self.most_specific(type_name, path, |rule| rule.history),
                History::Versioned,
            ),
            attributes: held(
                self.most_specific(type_name, path, |rule| rule.attributes),
                Attributes::WithValue,
            ),
            lineage: held(
                self.most_specific(type_name, path, |rule| rule.lineage),
                Lineage::None,
            ),
            retention: held(
                self.most_specific(type_name, path, |rule| rule.retention),
                Retention::Forever,
            ),
            as_of: held(
                self.most_specific(type_name, path, |rule| rule.as_of),
                AsOf::Unsupported,
            ),
        }
    }

    /// The policy that holds where a rule holds: for a type rule, items of
    /// that type; for a prefix or the domain, texts there.
    fn at(&self, on: &Layer) -> Effective {
        match on {
            Layer::Domain => self.effective("text", None),
            Layer::Type(name) => self.effective(name, None),
            Layer::Prefix(prefix) => self.effective("text", Some(prefix)),
        }
    }

    /// Whether this deployment can keep the policy's promises, the domain
    /// declaring the types `types` besides `text` and `media`. Each rule is
    /// placed first; then the declaration checks run in turn, and the first
    /// that fails is the answer.
    ///
    /// # Errors
    /// The first rule that cannot stand, and why.
    pub fn check(&self, types: &[&str]) -> Result<(), Refusal> {
        let placed = Placed::new(self, types)?;
        CHECKS.iter().try_for_each(|check| check(&placed))
    }
}

/// A policy with each of its rules placed where it holds: what the
/// declaration checks read.
struct Placed<'policy> {
    policy: &'policy Policy,
    rules: Vec<(Layer, &'policy Rule)>,
    /// The types the domain declares, `text` and `media` aside.
    types: &'policy [&'policy str],
}

impl<'policy> Placed<'policy> {
    /// Place each rule in turn, refusing the first whose layer and target
    /// do not go together or whose type the domain does not have.
    fn new(policy: &'policy Policy, types: &'policy [&'policy str]) -> Result<Self, Refusal> {
        let rules = policy
            .rules
            .iter()
            .map(|rule| {
                let on = rule.on()?;
                if let Layer::Type(name) = &on
                    && !(types.contains(&name.as_str())
                        || BUILT_IN.iter().any(|(built, _)| built == name))
                {
                    return Err(refusal(
                        ErrorCode::InvalidRequest,
                        format!(
                            "type `{name}` is not declared, and a policy for it would hold nowhere"
                        ),
                    ));
                }
                Ok((on, rule))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            policy,
            rules,
            types,
        })
    }
}

/// One declaration check: what a placed policy must pass.
type Check = fn(&Placed<'_>) -> Result<(), Refusal>;

/// The declaration checks, in the order a refusal is chosen: the first
/// that fails is the answer. Agreement comes first, since the lineage and
/// window checks read the policy that holds, which two rules that disagree
/// leave ambiguous; the rest follow the order of the model governance page.
const CHECKS: [Check; 5] = [
    facets_agree,
    full_lineage_keeps_history,
    window_within_retention,
    no_erasure_on_request,
    promises_have_executors,
];

/// Two rules for one target give no facet two values.
fn facets_agree(placed: &Placed<'_>) -> Result<(), Refusal> {
    for (index, (on, rule)) in placed.rules.iter().enumerate() {
        for (earlier_on, earlier) in &placed.rules[..index] {
            if earlier_on == on
                && let Some(facet) = earlier.clash(rule)
            {
                return Err(refusal(
                    ErrorCode::PolicyConflict,
                    format!("two rules for {} give `{facet}` two values", named(on)),
                ));
            }
        }
    }
    Ok(())
}

/// Full lineage follows the versions of its sources, so it cannot meet a
/// latest history: on each type a rule could hold for, on one that no rule
/// names, and at each prefix a rule is placed at.
fn full_lineage_keeps_history(placed: &Placed<'_>) -> Result<(), Refusal> {
    let kinds = BUILT_IN
        .iter()
        .map(|(name, _)| Some(*name))
        .chain([None])
        .chain(placed.types.iter().copied().map(Some));
    let paths: Vec<Option<&str>> = [None]
        .into_iter()
        .chain(placed.rules.iter().filter_map(|(on, _)| match on {
            Layer::Prefix(prefix) => Some(Some(prefix.as_str())),
            Layer::Domain | Layer::Type(_) => None,
        }))
        .collect();
    for kind in kinds {
        for path in &paths {
            let held = placed.policy.effective(kind.unwrap_or(UNNAMED_TYPE), *path);
            if held.lineage.0 == Lineage::Full && held.history.0 == History::Latest {
                let at = path.map_or(String::new(), |prefix| format!(" under `{prefix}`"));
                let of = kind.map_or("a type no rule names".to_owned(), |name| {
                    format!("type `{name}`")
                });
                return Err(refusal(
                    ErrorCode::LineageNeedsHistory,
                    format!(
                        "{of}{at}: full lineage follows the versions of its sources, and the \
                         history there is latest"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// A rule reads no further back than items are kept where it holds.
fn window_within_retention(placed: &Placed<'_>) -> Result<(), Refusal> {
    for (on, rule) in &placed.rules {
        if let Some(AsOf::Window { days }) = rule.as_of
            && let Retention::Period { days: kept } = placed.policy.at(on).retention.0
            && days > kept
        {
            return Err(refusal(
                ErrorCode::AsOfExceedsRetention,
                format!(
                    "{}: reads {days} days back, and items are kept {kept} days",
                    named(on)
                ),
            ));
        }
    }
    Ok(())
}

/// No rule promises erasure on request: it needs every backend that holds
/// content to purge it, and none here can.
fn no_erasure_on_request(placed: &Placed<'_>) -> Result<(), Refusal> {
    match placed
        .rules
        .iter()
        .find(|(_, rule)| rule.retention == Some(Retention::OnRequest))
    {
        Some((on, _)) => Err(refusal(
            ErrorCode::ErasureUnsupported,
            format!(
                "{}: erasure on request needs every backend that holds content to purge it, and \
                 this composition has none that can",
                named(on)
            ),
        )),
        None => Ok(()),
    }
}

/// A promise this deployment has no executor for.
struct Unexecuted {
    /// Whether a rule makes the promise.
    made: fn(&Rule) -> bool,
    /// What keeping it would need.
    needs: &'static str,
}

/// The promises besides erasure that this deployment has no executor for.
/// A rule is refused for the first of them it makes.
const UNEXECUTED: [Unexecuted; 3] = [
    Unexecuted {
        made: |rule| rule.attributes == Some(Attributes::LatestOnly),
        needs: "attributes versioned apart from their value",
    },
    Unexecuted {
        made: |rule| matches!(rule.retention, Some(Retention::Period { .. })),
        needs: "reclaiming items when their period ends",
    },
    Unexecuted {
        made: |rule| matches!(rule.as_of, Some(AsOf::Window { .. })),
        needs: "reading as of an earlier time",
    },
];

/// Every promise a rule makes has an executor in this deployment.
fn promises_have_executors(placed: &Placed<'_>) -> Result<(), Refusal> {
    for (on, rule) in &placed.rules {
        if let Some(promise) = UNEXECUTED.iter().find(|promise| (promise.made)(rule)) {
            return Err(refusal(
                ErrorCode::Unsupported,
                format!(
                    "{}: needs {}, which this deployment does not do",
                    named(on),
                    promise.needs
                ),
            ));
        }
    }
    Ok(())
}
