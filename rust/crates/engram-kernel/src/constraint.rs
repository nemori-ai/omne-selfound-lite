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
use engram_contract::ErrorCode;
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
    /// `constraint.shape`, `constraint.duplicate`, `constraint.type`,
    /// `guard.compile`, `guard.variable` or `guard.function`.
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
}

impl std::fmt::Debug for Covenant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.guards.iter().map(|guard| &guard.name))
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
/// the domain the covenant will stand beside, by name and kind. Every
/// problem is reported, not only the first.
///
/// # Errors
/// What keeps each constraint that cannot be registered from it.
pub fn compile(
    constraints: &[serde_json::Value],
    types: &[(String, TypeKind)],
) -> Result<(Covenant, Vec<Check>), Vec<Problem>> {
    let mut guards = Vec::new();
    let mut checks = Vec::new();
    let mut problems = Vec::new();
    for (index, declared) in constraints.iter().enumerate() {
        let named = declared
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map_or_else(|| format!("#{index}"), str::to_owned);
        let problem = |rule, message: String| Problem {
            constraint: named.clone(),
            rule,
            message,
        };
        let decl: ConstraintDecl = match serde_json::from_value(declared.clone()) {
            Ok(decl) => decl,
            Err(error) => {
                problems.push(problem(
                    "constraint.shape",
                    format!("not a constraint this deployment keeps: {error}"),
                ));
                continue;
            }
        };
        let ConstraintDecl::Guard {
            name,
            on_type,
            program,
            severity,
        } = decl;
        if guards.iter().any(|guard: &Guard| guard.name == name) {
            problems.push(problem(
                "constraint.duplicate",
                format!("another constraint is named `{name}`"),
            ));
            continue;
        }
        let Some((_, kind)) = types.iter().find(|(declared, _)| *declared == on_type) else {
            problems.push(problem(
                "constraint.type",
                format!("`{on_type}` is not a declared type"),
            ));
            continue;
        };
        match guard(&name, &on_type, &program, *kind, severity) {
            Ok((compiled, liveness)) => {
                checks.push(Check {
                    guard: name,
                    liveness,
                });
                guards.push(compiled);
            }
            Err((rule, message)) => problems.push(problem(rule, message)),
        }
    }
    if problems.is_empty() {
        Ok((
            Covenant {
                guards: guards.into(),
            },
            checks,
        ))
    } else {
        Err(problems)
    }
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
            Err(error) => {
                for guard in guarded {
                    found.push(violated(
                        guard,
                        GUARD_ERROR,
                        Severity::Error,
                        error.to_string(),
                    ));
                }
                return found;
            }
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
