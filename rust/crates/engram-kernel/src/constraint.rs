//! A domain's covenant as the kernel judges writes by it: its layer-2
//! guards, compiled once when the covenant is registered.
//!
//! A guard is a CEL program over the value being written. Its evaluation
//! is bounded by an iteration budget, deterministic (the environment has
//! no clock and no randomness, and only the names the context gives), and
//! refuses on error: a program that fails, runs out of budget or yields
//! something other than a boolean rejects the write under a fixed rule
//! name. What a guard reads is the new value's fields by name as `self`;
//! a guard on an edge type also reads the fields of its two ends as `from`
//! and `to`.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use cel::common::value::Val;
use cel::{Context, Env, ExecutionError, Program, RuntimeOptions, Value};
use engram_contract::{ErrorCode, ItemId};
use serde::{Deserialize, Serialize};

use crate::schema::{TypeDecl, TypeKind};
use crate::{FieldValue, Violation};

/// How many iterations one evaluation of a guard may take, across all its
/// comprehensions.
pub const GUARD_BUDGET: u64 = 1_000;

/// The rule a failed evaluation is reported under.
pub const GUARD_ERROR: &str = "guard.error";
/// The rule an evaluation past the budget is reported under.
pub const GUARD_BUDGET_RULE: &str = "guard.budget";

/// How a violated rule weighs: an ERROR rejects the write; a WARNING or an
/// INFO lets it through and is told on the receipt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    #[default]
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

/// The layer a rule belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// Field types, required fields, ends: what the schema says.
    Fields,
    /// Guards.
    Guards,
    /// Shapes of the graph.
    Shapes,
}

impl Layer {
    /// The layer's number: 1, 2 or 3.
    pub fn number(self) -> u64 {
        match self {
            Self::Fields => 1,
            Self::Guards => 2,
            Self::Shapes => 3,
        }
    }
}

/// The rule a violation is of, for those that come from a covenant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub layer: Layer,
    pub name: String,
    pub severity: Severity,
    /// What violations of one rule on one type have in common: `rule @
    /// type`.
    pub aggregation_key: String,
}

/// One constraint as a covenant declares it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ConstraintDecl {
    Guard {
        name: String,
        on_type: String,
        program: String,
        #[serde(default)]
        severity: Severity,
    },
    /// The shape of the graph one edge type draws: properties of its
    /// edges at each node, its acyclicity, and the node a star hangs on.
    Shape {
        name: String,
        edge_type: String,
        #[serde(default)]
        functional: bool,
        #[serde(default)]
        inverse_functional: bool,
        #[serde(default)]
        acyclic: bool,
        #[serde(default)]
        out: Bounds,
        #[serde(default, rename = "in")]
        into: Bounds,
        #[serde(default)]
        center: Option<String>,
        #[serde(default)]
        severity: Severity,
    },
}

/// How many edges of a shape's type a node may have one way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Bounds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
}

/// How many nodes the search for a cycle may visit before it refuses the
/// write it searches for.
pub const SEARCH_BOUND: usize = 10_000;

/// How many edges the search for a cycle may read before it refuses the
/// write it searches for: a few nodes can hold many edges.
pub const SEARCH_EDGE_BOUND: usize = 100_000;

/// The rule an edge that gives its start a second edge is refused under.
pub const FUNCTIONAL: &str = "topology.functional";
/// The rule an edge that gives its end a second edge is refused under.
pub const INVERSE_FUNCTIONAL: &str = "topology.inverse_functional";
/// The rule of a bound on the edges leaving a node.
pub const OUT_DEGREE: &str = "topology.out_degree";
/// The rule of a bound on the edges arriving at a node.
pub const IN_DEGREE: &str = "topology.in_degree";
/// The rule an edge that closes a cycle is refused under.
pub const ACYCLIC: &str = "topology.acyclic";
/// The rule a write is refused under when the search for a cycle passes
/// its bound.
pub const SEARCH_BOUND_RULE: &str = "topology.search_bound";
/// The rule deleting the center of a star is refused under.
pub const CENTER: &str = "topology.center";

/// A shape ready to judge edges by.
#[derive(Clone, Debug)]
pub(crate) struct Shape {
    pub(crate) name: String,
    pub(crate) edge_type: String,
    pub(crate) functional: bool,
    pub(crate) inverse_functional: bool,
    pub(crate) acyclic: bool,
    pub(crate) out: Bounds,
    pub(crate) into: Bounds,
    /// The key of the star's center, and the node types it may be of.
    pub(crate) center: Option<(String, Vec<u64>)>,
    pub(crate) severity: Severity,
}

/// What registration can say of a guard without seeing any value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Liveness {
    /// It holds for every value: it reads nothing and is true.
    AlwaysAccepts,
    /// It holds for no value: it reads nothing and is false or fails.
    AlwaysRejects,
    /// It depends on the value.
    Undecided,
}

/// The registration check of one guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub guard: String,
    pub liveness: Liveness,
}

/// Why a constraint cannot be registered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// The constraint's name, or its place in the list when it has none.
    pub constraint: String,
    /// `constraint.shape`, `constraint.duplicate`, `constraint.reserved`,
    /// `constraint.type`, `guard.compile`, `guard.variable`,
    /// `guard.function`, `shape.empty`, `shape.bounds`, `shape.severity` or
    /// `shape.center`.
    pub rule: &'static str,
    pub message: String,
}

struct Guard {
    name: String,
    on_type: String,
    severity: Severity,
    program: Program,
}

/// A covenant ready to judge writes: what [`compile`] made of the
/// declarations.
#[derive(Clone, Default)]
pub struct Covenant {
    guards: Arc<[Guard]>,
    shapes: Arc<[Shape]>,
}

impl std::fmt::Debug for Covenant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.guards.iter().map(|guard| &guard.name))
            .entries(self.shapes.iter().map(|shape| &shape.name))
            .finish()
    }
}

/// The one environment every guard compiles and runs in: the standard
/// library, which has no clock and no randomness, and the budget.
fn env() -> &'static Arc<Env> {
    static ENV: OnceLock<Arc<Env>> = OnceLock::new();
    ENV.get_or_init(|| {
        let mut env = Env::stdlib();
        env.set_options(RuntimeOptions::default().with_max_iterations(GUARD_BUDGET));
        Arc::new(env)
    })
}

/// Whether a referenced name is an operator of the language rather than a
/// function: operators are written with a sign in them (`_>=_`, `!_`,
/// `@in`), which no function name has.
fn operator(name: &str) -> bool {
    name.starts_with('@') || name.chars().any(|c| !(c.is_alphanumeric() || c == '_'))
}

/// Compile the constraints a covenant declares. `types` are the types of
/// the domain the covenant will stand beside. Every problem is reported,
/// not only the first.
///
/// # Errors
/// What keeps each constraint that cannot be registered from it.
pub fn compile(
    constraints: &[serde_json::Value],
    types: &[TypeDecl],
) -> Result<(Covenant, Vec<Check>), Vec<Problem>> {
    let mut registry = Registry::default();
    let mut problems = Vec::new();
    for (index, declared) in constraints.iter().enumerate() {
        let named = declared
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| format!("#{index}"), str::to_owned);
        let refused = match serde_json::from_value::<ConstraintDecl>(declared.clone()) {
            Ok(decl) => registry.register(decl, types).err(),
            Err(error) => Some((
                "constraint.shape",
                format!("not a constraint this deployment keeps: {error}"),
            )),
        };
        if let Some((rule, message)) = refused {
            problems.push(Problem {
                constraint: named,
                rule,
                message,
            });
        }
    }
    if problems.is_empty() {
        Ok((
            Covenant {
                guards: registry.guards.into(),
                shapes: registry.shapes.into(),
            },
            registry.checks,
        ))
    } else {
        Err(problems)
    }
}

/// What has registered so far, and every name taken, registered or not.
#[derive(Default)]
struct Registry {
    guards: Vec<Guard>,
    shapes: Vec<Shape>,
    checks: Vec<Check>,
    taken: Vec<String>,
}

impl Registry {
    /// Register one constraint, or say the one thing that keeps it out: a
    /// name already taken, a type not declared, or what its kind finds.
    fn register(
        &mut self,
        decl: ConstraintDecl,
        types: &[TypeDecl],
    ) -> Result<(), (&'static str, String)> {
        let (name, target) = match &decl {
            ConstraintDecl::Guard { name, on_type, .. } => (name, on_type),
            ConstraintDecl::Shape {
                name, edge_type, ..
            } => (name, edge_type),
        };
        if self.taken.contains(name) {
            return Err((
                "constraint.duplicate",
                format!("another constraint is named `{name}`"),
            ));
        }
        if ["guard.", "topology."]
            .iter()
            .any(|reserved| name.starts_with(reserved))
        {
            return Err((
                "constraint.reserved",
                format!(
                    "`{name}` is under `guard.` or `topology.`, which name the fixed rules; \
                     a constraint is named otherwise"
                ),
            ));
        }
        self.taken.push(name.clone());
        let Some(on) = types.iter().find(|declared| declared.name == *target) else {
            return Err((
                "constraint.type",
                format!("`{target}` is not a declared type"),
            ));
        };
        match decl {
            ConstraintDecl::Guard {
                name,
                on_type,
                program,
                severity,
            } => {
                let (compiled, liveness) = guard(&name, &on_type, &program, on.kind, severity)?;
                self.checks.push(Check {
                    guard: name,
                    liveness,
                });
                self.guards.push(compiled);
            }
            ConstraintDecl::Shape {
                name,
                edge_type,
                functional,
                inverse_functional,
                acyclic,
                out,
                into,
                center,
                severity,
            } => {
                let asked = Shape {
                    name,
                    edge_type,
                    functional,
                    inverse_functional,
                    acyclic,
                    out,
                    into,
                    center: center.map(|key| (key, Vec::new())),
                    severity,
                };
                self.shapes.push(registered(asked, on, types)?);
            }
        }
        Ok(())
    }
}

/// A shape as it can stand on the edge type `decl`, or what keeps it from
/// it: a shape says something, its bounds can hold, a property that keeps
/// the structure whole is never a mere warning, and a center is a key of
/// a node type at one end of the edge.
fn registered(
    mut shape: Shape,
    decl: &TypeDecl,
    types: &[TypeDecl],
) -> Result<Shape, (&'static str, String)> {
    if decl.kind != TypeKind::Edge {
        return Err((
            "constraint.type",
            format!(
                "`{}` is not an edge type; a shape is drawn by edges",
                decl.name
            ),
        ));
    }
    let structural =
        shape.functional || shape.inverse_functional || shape.acyclic || shape.center.is_some();
    let bounded = [shape.out, shape.into]
        .iter()
        .any(|bounds| bounds.min.is_some() || bounds.max.is_some());
    if !(structural || bounded) {
        return Err((
            "shape.empty",
            "a shape names at least one property".to_owned(),
        ));
    }
    for (way, bounds) in [("out", shape.out), ("in", shape.into)] {
        if let (Some(min), Some(max)) = (bounds.min, bounds.max)
            && min > max
        {
            return Err((
                "shape.bounds",
                format!("the `{way}` bounds cannot both hold: min {min} is above max {max}"),
            ));
        }
    }
    if structural && shape.severity != Severity::Error {
        return Err((
            "shape.severity",
            format!(
                "functional, inverse_functional, acyclic and center keep the structure whole \
                 and are errors; only degree bounds may be a {}",
                shape.severity.as_str()
            ),
        ));
    }
    if let Some((key, ends)) = &mut shape.center {
        *ends = decl
            .from
            .iter()
            .chain(&decl.to)
            .copied()
            .filter(|number| {
                types
                    .iter()
                    .any(|known| known.number == *number && known.kind == TypeKind::Node)
            })
            .collect();
        ends.sort_unstable();
        ends.dedup();
        if ends.is_empty() {
            return Err((
                "shape.center",
                format!(
                    "the center `{key}` is a node, and no end of `{}` is a node type",
                    decl.name
                ),
            ));
        }
    }
    Ok(shape)
}

/// Compile one guard and say what registration can tell of it.
fn guard(
    name: &str,
    on_type: &str,
    source: &str,
    kind: TypeKind,
    severity: Severity,
) -> Result<(Guard, Liveness), (&'static str, String)> {
    let program = env().compile(source).map_err(|error| {
        let first = error.to_string();
        let first = first.lines().next().unwrap_or_default().to_owned();
        ("guard.compile", first)
    })?;
    let allowed: &[&str] = match kind {
        TypeKind::Node => &["self"],
        TypeKind::Edge => &["self", "from", "to"],
    };
    let references = program.references();
    let mut variables = references.variables();
    variables.sort_unstable();
    if let Some(stranger) = variables.iter().find(|name| !allowed.contains(name)) {
        return Err((
            "guard.variable",
            format!(
                "`{stranger}` is not a name a guard on `{on_type}` can read; it reads {}",
                allowed.join(", ")
            ),
        ));
    }
    let mut functions = references.functions();
    functions.sort_unstable();
    if let Some(unknown) = functions
        .iter()
        .find(|name| !operator(name) && env().function(name).is_none())
    {
        return Err((
            "guard.function",
            format!("`{unknown}` is not a function a guard can call"),
        ));
    }
    let liveness = if variables.is_empty() {
        match program.execute(&Context::with_env(Arc::clone(env()))) {
            Ok(Value::Bool(true)) => Liveness::AlwaysAccepts,
            Ok(_) | Err(_) => Liveness::AlwaysRejects,
        }
    } else {
        Liveness::Undecided
    };
    Ok((
        Guard {
            name: name.to_owned(),
            on_type: on_type.to_owned(),
            severity,
            program,
        },
        liveness,
    ))
}

/// The fields of a value, by name, as one variable of a guard's context.
pub type Fields = HashMap<String, Value>;

/// A field value as CEL reads it. A time becomes a timestamp, so that two
/// instants compare as instants whatever their offsets.
fn cel_value(value: &FieldValue) -> Result<Value, ExecutionError> {
    Ok(match value {
        FieldValue::Text(text) => Value::from(text.clone()),
        FieldValue::Integer(number) => Value::Int(*number),
        FieldValue::Number(number) => Value::Float(*number),
        FieldValue::Boolean(flag) => Value::Bool(*flag),
        FieldValue::Time(moment) => {
            static TIMESTAMP: OnceLock<Option<Program>> = OnceLock::new();
            let program = TIMESTAMP
                .get_or_init(|| env().compile("timestamp(t)").ok())
                .as_ref()
                .ok_or_else(|| ExecutionError::function_error("timestamp", "unavailable"))?;
            let mut context = Context::with_env(Arc::clone(env()));
            context.add_variable_as_val("t", as_val(Value::from(moment.clone()))?);
            program.execute(&context)?
        }
    })
}

fn as_val(value: Value) -> Result<Box<dyn Val>, ExecutionError> {
    value.try_into()
}

/// The fields of a value of `decl`, by name.
///
/// # Errors
/// A time field that does not read as a timestamp.
pub fn fields_of(decl: &TypeDecl, fields: &[(u64, FieldValue)]) -> Result<Fields, ExecutionError> {
    let mut named = Fields::new();
    for (number, value) in fields {
        if let Some(field) = decl.fields.iter().find(|field| field.number == *number) {
            named.insert(field.name.clone(), cel_value(value)?);
        }
    }
    Ok(named)
}

/// How one evaluation came out.
enum Outcome {
    Held,
    Broken,
    Failed(String),
    OverBudget,
}

fn evaluate(program: &Program, variables: &[(&str, &Fields)]) -> Outcome {
    let mut context = Context::with_env(Arc::clone(env()));
    for (name, fields) in variables {
        match as_val(Value::from((*fields).clone())) {
            Ok(value) => context.add_variable_as_val(*name, value),
            Err(error) => return Outcome::Failed(error.to_string()),
        }
    }
    match program.execute(&context) {
        Ok(Value::Bool(true)) => Outcome::Held,
        Ok(Value::Bool(false)) => Outcome::Broken,
        Ok(other) => Outcome::Failed(format!("it yields {other:?}, not a boolean")),
        Err(ExecutionError::IterationBudgetExceeded { .. }) => Outcome::OverBudget,
        Err(error) => Outcome::Failed(error.to_string()),
    }
}

impl Covenant {
    /// Whether the covenant has a guard on the type `name`.
    pub fn guards(&self, name: &str) -> bool {
        self.guards.iter().any(|guard| guard.on_type == name)
    }

    /// The shapes drawn by the edge type `name`, in the order declared.
    pub(crate) fn shapes_on<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Shape> {
        self.shapes
            .iter()
            .filter(move |shape| shape.edge_type == name)
    }

    /// Every shape, in the order declared.
    pub(crate) fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    /// Whether the covenant draws a shape with the edge type `name`.
    pub fn shaped(&self, name: &str) -> bool {
        self.shapes_on(name).next().is_some()
    }

    /// What the shapes drawn by `decl` say of the edges of it that stand,
    /// each by its two ends: the nodes that have more of them one way than
    /// a shape allows, and a cycle where a shape is acyclic.
    pub fn standing(&self, decl: &TypeDecl, edges: &[(ItemId, ItemId)]) -> Vec<Violation> {
        let shapes: Vec<&Shape> = self.shapes_on(&decl.name).collect();
        crate::shape::standing(&shapes, decl, edges)
    }

    /// Every guard on `decl` refusing a value it cannot be asked about,
    /// because the value's fields, or those of an edge's end, do not read:
    /// each under `guard.error`, as an error.
    pub fn unread(&self, decl: &TypeDecl, reason: &str) -> Vec<Violation> {
        self.guards
            .iter()
            .filter(|guard| guard.on_type == decl.name)
            .map(|guard| violated(guard, GUARD_ERROR, Severity::Error, reason.to_owned()))
            .collect()
    }

    /// The violations of the guards on `decl` by a value with these
    /// fields, and for an edge the fields of its ends, in the order the
    /// guards were declared. Each comes at the guard's severity, except
    /// failures and evaluations past the budget, which are errors.
    pub fn judge(
        &self,
        decl: &TypeDecl,
        fields: &[(u64, FieldValue)],
        ends: Option<(&Fields, &Fields)>,
    ) -> Vec<Violation> {
        let mut found = Vec::new();
        let guarded: Vec<&Guard> = self
            .guards
            .iter()
            .filter(|guard| guard.on_type == decl.name)
            .collect();
        if guarded.is_empty() {
            return found;
        }
        let this = match fields_of(decl, fields) {
            Ok(this) => this,
            Err(error) => return self.unread(decl, &error.to_string()),
        };
        for guard in guarded {
            let mut variables = vec![("self", &this)];
            if let Some((from, to)) = ends {
                variables.push(("from", from));
                variables.push(("to", to));
            }
            let (rule, severity, message) = match evaluate(&guard.program, &variables) {
                Outcome::Held => continue,
                Outcome::Broken => (
                    guard.name.as_str(),
                    guard.severity,
                    format!(
                        "the guard `{}` on `{}` does not hold",
                        guard.name, decl.name
                    ),
                ),
                Outcome::Failed(reason) => (
                    GUARD_ERROR,
                    Severity::Error,
                    format!("the guard `{}` failed: {reason}", guard.name),
                ),
                Outcome::OverBudget => (
                    GUARD_BUDGET_RULE,
                    Severity::Error,
                    format!(
                        "the guard `{}` took more than {GUARD_BUDGET} iterations",
                        guard.name
                    ),
                ),
            };
            found.push(violated(guard, rule, severity, message));
        }
        found
    }
}

fn violated(guard: &Guard, rule: &str, severity: Severity, message: String) -> Violation {
    Violation {
        index: 0,
        code: ErrorCode::ConstraintViolated,
        path: None,
        message,
        details: vec![("guard".to_owned(), guard.name.clone())],
        rule: Some(Box::new(Rule {
            layer: Layer::Guards,
            name: rule.to_owned(),
            severity,
            aggregation_key: format!("{rule} @ {}", guard.on_type),
        })),
    }
}
