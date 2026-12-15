//! The schema of a domain and the one function that changes it.
//!
//! A type is declared before it is used. A declaration names a node type or
//! an edge type, its fields, and for an edge type the types its two ends may
//! have. Types and fields are numbered by the kernel and a number is never
//! used twice: a record keeps numbers, a caller sees names.
//!
//! Only relaxations are accepted here: a new type, a new optional field, a
//! required field made optional, a further end type. Whatever was valid
//! before an accepted declaration is valid after it. Anything else is
//! refused by name; narrowing a type is not this function's business.

use engram_contract::ErrorCode;

/// The two types every domain has without declaring them, and their
/// numbers. They cannot be declared or changed.
pub const BUILT_IN: [(&str, u64); 2] = [("text", 1), ("media", 2)];

/// The most fields one type may have.
pub const FIELDS_PER_TYPE: usize = 64;

/// The domain the governance records of a tenant live in: grants,
/// inheritance boundaries and the tenant's domains. No request names it.
pub const SYSTEM_DOMAIN: &str = "_system";

/// The first number of the system types and their fields: a counter that
/// starts at 3 never reaches it.
const SYSTEM_BASE: u64 = 1 << 62;

/// The node type of a grant: who holds it, where it reaches, which verb.
pub const GRANT_TYPE: &str = "_grant";
/// The node type of an inheritance boundary: a prefix of a domain.
pub const BOUNDARY_TYPE: &str = "_boundary";
/// The node type of a domain the tenant created: its key is the domain's
/// name, and its being there is all it says.
pub const DOMAIN_TYPE: &str = "_domain";
/// The node type, in every domain, of the domain's covenant: one node, keyed
/// `current`, whose versions are the covenant's versions.
pub const COVENANT_TYPE: &str = "_covenant";
/// The node type, in every domain, of a changeset: a draft of the domain's
/// definition, keyed by its identifier.
pub const CHANGESET_TYPE: &str = "_changeset";

/// Fields of a system type, numbered from `first`: each by its name and
/// whether it is required. Every field holds text.
fn system_fields(first: u64, fields: &[(&str, bool)]) -> Vec<FieldDecl> {
    (first..)
        .zip(fields)
        .map(|(number, (name, required))| FieldDecl {
            number: SYSTEM_BASE + number,
            name: (*name).to_owned(),
            value: FieldType::Text,
            required: *required,
        })
        .collect()
}

impl Schema {
    /// The fixed types of the system domain. They are not declared and
    /// cannot be: a declaration of a name that starts with `_` is refused.
    pub fn system() -> Self {
        let grant = TypeDecl {
            number: SYSTEM_BASE,
            kind: TypeKind::Node,
            name: GRANT_TYPE.to_owned(),
            fields: system_fields(
                0,
                &[
                    ("holder_kind", true),
                    ("holder", true),
                    ("scope_kind", true),
                    ("scope_domain", false),
                    ("scope_value", false),
                    ("verb", true),
                ],
            ),
            from: Vec::new(),
            to: Vec::new(),
        };
        let boundary = TypeDecl {
            number: SYSTEM_BASE + 1,
            kind: TypeKind::Node,
            name: BOUNDARY_TYPE.to_owned(),
            fields: system_fields(6, &[("domain", true), ("prefix", true)]),
            from: Vec::new(),
            to: Vec::new(),
        };
        let domain = TypeDecl {
            number: SYSTEM_BASE + 2,
            kind: TypeKind::Node,
            name: DOMAIN_TYPE.to_owned(),
            fields: Vec::new(),
            from: Vec::new(),
            to: Vec::new(),
        };
        Self {
            version: 0,
            next_type: SYSTEM_BASE + 3,
            next_field: SYSTEM_BASE + 8,
            types: vec![grant, boundary, domain],
        }
    }
}

impl Schema {
    /// The fixed types every domain other than the system's has besides
    /// those it declares: its covenant and its changesets. They are not
    /// declared and cannot be, and are written only by changing the domain's
    /// definition.
    pub fn domain_types() -> Vec<TypeDecl> {
        let covenant = TypeDecl {
            number: SYSTEM_BASE + 3,
            kind: TypeKind::Node,
            name: COVENANT_TYPE.to_owned(),
            fields: system_fields(
                8,
                &[
                    ("constraints", true),
                    ("policy", true),
                    ("changeset", false),
                ],
            ),
            from: Vec::new(),
            to: Vec::new(),
        };
        let changeset = TypeDecl {
            number: SYSTEM_BASE + 4,
            kind: TypeKind::Node,
            name: CHANGESET_TYPE.to_owned(),
            fields: system_fields(
                11,
                &[
                    ("status", true),
                    ("base_schema", true),
                    ("base_covenant", true),
                    ("types", true),
                    ("constraints", true),
                    ("policy", true),
                    ("expires_at", true),
                    ("covenant_version", false),
                ],
            ),
            from: Vec::new(),
            to: Vec::new(),
        };
        vec![covenant, changeset]
    }
}

/// Whether a type name is reserved for the system types.
pub fn reserved_name(name: &str) -> bool {
    name.starts_with('_')
}

/// The types of a domain as they stand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    /// How many accepted declarations changed this schema.
    pub version: u64,
    /// The number the next new type takes.
    pub next_type: u64,
    /// The number the next new field takes, across all types.
    pub next_field: u64,
    pub types: Vec<TypeDecl>,
}

impl Schema {
    /// The schema of a domain nothing was declared in.
    pub fn empty() -> Self {
        Self {
            version: 0,
            next_type: 3,
            next_field: 1,
            types: Vec::new(),
        }
    }

    /// The declared type of this name.
    pub fn find(&self, name: &str) -> Option<&TypeDecl> {
        self.types.iter().find(|decl| decl.name == name)
    }

    /// The number a node type of this name has: a built-in or a declared
    /// one. No edge ends at a node of a system type.
    fn node_type(&self, name: &str) -> Option<u64> {
        BUILT_IN
            .iter()
            .find(|(built_in, _)| *built_in == name)
            .map(|(_, number)| *number)
            .or_else(|| {
                self.find(name)
                    .filter(|decl| decl.kind == TypeKind::Node && !reserved_name(&decl.name))
                    .map(|decl| decl.number)
            })
    }

    /// The names an edge end may be declared with, in order.
    fn node_type_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = BUILT_IN
            .iter()
            .map(|(name, _)| *name)
            .chain(
                self.types
                    .iter()
                    .filter(|decl| decl.kind == TypeKind::Node && !reserved_name(&decl.name))
                    .map(|decl| decl.name.as_str()),
            )
            .collect();
        names.sort_unstable();
        names
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeKind {
    Node,
    Edge,
}

/// The value type of a field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Text,
    Integer,
    Number,
    Boolean,
    /// An RFC 3339 timestamp.
    Time,
}

/// One declared type. `from` and `to` are the numbers of the node types an
/// edge's ends may have; a node type has neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeDecl {
    pub number: u64,
    pub kind: TypeKind,
    pub name: String,
    pub fields: Vec<FieldDecl>,
    pub from: Vec<u64>,
    pub to: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDecl {
    pub number: u64,
    pub name: String,
    pub value: FieldType,
    pub required: bool,
}

/// What a declaration asks for: a type by name, the fields it should have
/// and, for an edge type, the node types its ends should admit.
#[derive(Clone, Debug)]
pub(crate) struct Declaration {
    pub name: String,
    pub kind: TypeKind,
    pub fields: Vec<(String, FieldType, bool)>,
    pub from: Vec<String>,
    pub to: Vec<String>,
}

/// What an admissible declaration comes to.
#[derive(Clone, Debug)]
pub(crate) enum Change {
    /// Everything it asks for already stands.
    Unchanged(TypeDecl),
    /// The type as it now stands, and the counters after it.
    Declared {
        decl: TypeDecl,
        next_type: u64,
        next_field: u64,
    },
}

/// Why a declaration is refused: the code, the reason and what a caller
/// needs to put it right.
#[derive(Clone, Debug)]
pub(crate) struct Refused {
    pub code: ErrorCode,
    pub message: String,
    pub details: Vec<(String, String)>,
}

fn refuse(code: ErrorCode, message: String) -> Refused {
    Refused {
        code,
        message,
        details: Vec::new(),
    }
}

/// What a declaration may do to a type that stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evolving {
    /// Only relax it: a declaration made on its own.
    RelaxOnly,
    /// Also make a field required: a declaration of the batch that
    /// activates a changeset, whose host checks what stands.
    MayTighten,
}

/// Judge one declaration against the schema as it stands. At most one
/// refusal, in the order of the rows of the totalization table.
pub(crate) fn declare(
    schema: &Schema,
    asked: &Declaration,
    evolving: Evolving,
) -> Result<Change, Refused> {
    well_formed(asked)?;
    if reserved_name(&asked.name) {
        return Err(refuse(
            ErrorCode::InvalidRequest,
            format!(
                "`{}`: names that start with `_` are kept for the system types",
                asked.name
            ),
        ));
    }
    if BUILT_IN.iter().any(|(name, _)| *name == asked.name) {
        return Err(refuse(
            ErrorCode::TypeConflict,
            format!("`{}` is a built-in type and cannot be declared", asked.name),
        ));
    }
    let Some(known) = schema.find(&asked.name) else {
        return fresh(schema, asked);
    };
    if known.kind != asked.kind {
        return Err(refuse(
            ErrorCode::TypeConflict,
            format!(
                "`{}` is already declared as {} type",
                asked.name,
                match known.kind {
                    TypeKind::Node => "a node",
                    TypeKind::Edge => "an edge",
                }
            ),
        ));
    }
    evolved(schema, known, asked, evolving)
}

/// What can be told from the declaration alone.
fn well_formed(asked: &Declaration) -> Result<(), Refused> {
    let invalid = |message: String| refuse(ErrorCode::InvalidRequest, message);
    if asked.fields.len() > FIELDS_PER_TYPE {
        return Err(invalid(format!(
            "a type has at most {FIELDS_PER_TYPE} fields; this declaration names {}",
            asked.fields.len()
        )));
    }
    for (index, (name, _, _)) in asked.fields.iter().enumerate() {
        if asked.fields[..index]
            .iter()
            .any(|(earlier, _, _)| earlier == name)
        {
            return Err(invalid(format!("the field `{name}` is declared twice")));
        }
    }
    if asked.kind == TypeKind::Node && !(asked.from.is_empty() && asked.to.is_empty()) {
        return Err(invalid("a node type has no ends".to_owned()));
    }
    Ok(())
}

/// The numbers of the node types the names stand for, or the refusal that
/// says which one is not there.
fn ends(schema: &Schema, names: &[String]) -> Result<Vec<u64>, Refused> {
    names
        .iter()
        .map(|name| {
            schema.node_type(name).ok_or_else(|| Refused {
                code: ErrorCode::TypeNotFound,
                message: format!("`{name}` is not a node type an edge can end at"),
                details: vec![("declared".to_owned(), schema.node_type_names().join(", "))],
            })
        })
        .collect()
}

/// A name the schema does not have yet.
fn fresh(schema: &Schema, asked: &Declaration) -> Result<Change, Refused> {
    let (from, to) = match asked.kind {
        TypeKind::Node => (Vec::new(), Vec::new()),
        TypeKind::Edge => {
            if asked.from.is_empty() || asked.to.is_empty() {
                return Err(refuse(
                    ErrorCode::InvalidRequest,
                    "a new edge type names the node types of both its ends".to_owned(),
                ));
            }
            (ends(schema, &asked.from)?, ends(schema, &asked.to)?)
        }
    };
    let mut next_field = schema.next_field;
    let fields = asked
        .fields
        .iter()
        .map(|(name, value, required)| {
            let number = next_field;
            next_field += 1;
            FieldDecl {
                number,
                name: name.clone(),
                value: *value,
                required: *required,
            }
        })
        .collect();
    Ok(Change::Declared {
        decl: TypeDecl {
            number: schema.next_type,
            kind: asked.kind,
            name: asked.name.clone(),
            fields,
            from,
            to,
        },
        next_type: schema.next_type + 1,
        next_field,
    })
}

/// A name the schema has, of the same kind. Fields and ends are added to
/// what stands; a field keeps its value type. A field declared optional
/// becomes optional; one declared required becomes required only when the
/// declaration may tighten.
fn evolved(
    schema: &Schema,
    known: &TypeDecl,
    asked: &Declaration,
    evolving: Evolving,
) -> Result<Change, Refused> {
    let tightening = evolving == Evolving::MayTighten;
    let not_relaxing = |message: String| refuse(ErrorCode::EvolutionNotRelaxing, message);
    let standing = |name: &str| known.fields.iter().find(|field| field.name == name);
    // A required field that is new, or was optional.
    for (name, _, required) in &asked.fields {
        match standing(name) {
            _ if tightening => {}
            None if *required => {
                return Err(not_relaxing(format!(
                    "`{name}` is a new required field; a field can only be added as optional"
                )));
            }
            Some(field) if *required && !field.required => {
                return Err(not_relaxing(format!(
                    "`{name}` is optional and cannot become required"
                )));
            }
            None | Some(_) => {}
        }
    }
    // A field that is there with another value type.
    for (name, value, _) in &asked.fields {
        if standing(name).is_some_and(|field| field.value != *value) {
            return Err(not_relaxing(format!(
                "`{name}` is already declared with another value type"
            )));
        }
    }
    let (from, to) = (ends(schema, &asked.from)?, ends(schema, &asked.to)?);

    let mut decl = known.clone();
    let mut next_field = schema.next_field;
    for (name, value, required) in &asked.fields {
        if let Some(field) = decl.fields.iter_mut().find(|field| &field.name == name) {
            field.required = if tightening {
                *required
            } else {
                field.required && *required
            };
        } else {
            decl.fields.push(FieldDecl {
                number: next_field,
                name: name.clone(),
                value: *value,
                required: tightening && *required,
            });
            next_field += 1;
        }
    }
    if decl.fields.len() > FIELDS_PER_TYPE {
        return Err(refuse(
            ErrorCode::InvalidRequest,
            format!("a type has at most {FIELDS_PER_TYPE} fields"),
        ));
    }
    for (admitted, further) in [(&mut decl.from, from), (&mut decl.to, to)] {
        for end in further {
            if !admitted.contains(&end) {
                admitted.push(end);
            }
        }
    }
    if &decl == known {
        return Ok(Change::Unchanged(decl));
    }
    Ok(Change::Declared {
        decl,
        next_type: schema.next_type,
        next_field,
    })
}
