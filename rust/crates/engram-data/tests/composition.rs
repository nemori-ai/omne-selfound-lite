//! The composition's validation: every row of its totalization table.
//!
//! Property guarded: the system does not run on a composition that is not
//! valid, and says which rule it breaks. `validate` is the one place that
//! decides, as a pure function of the composition and the adapters'
//! declarations, so each row of the table is one example here. A row that
//! executes names the plan it gives; a row that refuses names the rule.
//!
//! The declarations are the real adapters' own, so a declaration that stops
//! covering the role its adapter takes turns the first tests red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_data::composition::{
    Assignments, BackendDeclaration, BackendUse, Capability, Composition, Cost, Guarantee,
    InvalidComposition, Plan, Planned, Role, validate,
};

/// What the adapters of this program declare.
fn adapters() -> [BackendDeclaration; 3] {
    [
        engram_store_fs::DECLARATION,
        engram_store_sqlite::DECLARATION,
        engram_index_tantivy::DECLARATION,
    ]
}

fn backend(name: &str, kind: &str) -> BackendUse {
    BackendUse {
        name: name.to_owned(),
        kind: kind.to_owned(),
        path: None,
    }
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// A valid composition to change one thing in: SQLite for the log, the
/// state and the keys, files for the content, the keyword index as the
/// side-band.
fn valid() -> Composition {
    Composition {
        backends: vec![
            backend("main", "sqlite"),
            backend("files", "file"),
            backend("words", "tantivy"),
        ],
        roles: Assignments {
            log: names(&["main"]),
            state: names(&["main"]),
            content: names(&["files"]),
            sideband: names(&["words"]),
            keys: names(&["main"]),
        },
    }
}

fn changed(change: impl FnOnce(&mut Composition)) -> Composition {
    let mut composition = valid();
    change(&mut composition);
    composition
}

fn plan(composition: &Composition) -> Plan {
    validate(composition, &adapters()).unwrap()
}

fn refusal(composition: &Composition) -> InvalidComposition {
    validate(composition, &adapters()).unwrap_err()
}

/// Who takes each role of a plan, by name and kind: the log, the state,
/// the content and the keys.
fn taken(plan: &Plan) -> [Option<(&str, &str)>; 4] {
    [
        Some(&plan.log),
        Some(&plan.state),
        plan.content.as_ref(),
        Some(&plan.keys),
    ]
    .map(|planned| planned.map(|planned| (planned.name.as_str(), planned.kind())))
}

/// A plan names each backend that holds content or derived copies and
/// declares no way to purge, once per backend, in the order the plan holds
/// them: the state, the content, then the side-bands. The log and the keys
/// keep no copies of content.
#[test]
fn a_plan_names_each_backend_that_cannot_purge_once() {
    let purging = BackendDeclaration {
        kind: "purging",
        roles: &[Role::State, Role::Content],
        guarantees: &[],
        capabilities: &[],
        shared_across_processes: false,
        conformance: &[],
        purges: &[Role::State, Role::Content],
        baseline: false,
    };
    let keeping = BackendDeclaration {
        purges: &[],
        ..purging
    };
    let planned = |name: &str, declaration: BackendDeclaration| Planned {
        name: name.to_owned(),
        path: None,
        declaration,
    };

    // Every backend purges: nothing is named.
    let all_purging = Plan {
        log: planned("files", purging),
        state: planned("files", purging),
        content: Some(planned("files", purging)),
        sidebands: Vec::new(),
        keys: planned("files", purging),
    };
    assert_eq!(all_purging.without_purge(), Vec::<String>::new());

    // A state and a side-band that keep their copies are named; a content
    // backend that purges is not.
    let mixed = Plan {
        log: planned("files", purging),
        state: planned("sqlite", keeping),
        content: Some(planned("files", purging)),
        sidebands: vec![planned("keywords", keeping)],
        keys: planned("files", purging),
    };
    assert_eq!(mixed.without_purge(), names(&["sqlite", "keywords"]));

    // One backend that takes two roles is named once.
    let twice = Plan {
        log: planned("files", purging),
        state: planned("sqlite", keeping),
        content: Some(planned("sqlite", keeping)),
        sidebands: vec![planned("sqlite", keeping)],
        keys: planned("files", purging),
    };
    assert_eq!(twice.without_purge(), names(&["sqlite"]));

    // The policy facts carry the same names and the log role's baseline
    // capability; a tenant's log adds the plaintext position separately.
    let facts = mixed.policy_facts();
    assert_eq!(facts.without_purge, names(&["sqlite", "keywords"]));
    assert!(facts.plaintext_at.is_none());
    assert!(!facts.baseline);
    let baselined = BackendDeclaration {
        baseline: true,
        ..purging
    };
    let with_baseline = Plan {
        log: planned("files", baselined),
        state: planned("files", purging),
        content: Some(planned("files", purging)),
        sidebands: Vec::new(),
        keys: planned("files", purging),
    };
    let facts = with_baseline.policy_facts();
    assert!(facts.baseline);
}

// --- rows that execute ---------------------------------------------------------

/// No composition given: the minimal one. The file-directory backend alone
/// takes the log, the state, the content and the keys, and the keyword
/// side-band follows its switch. It goes through the same validation as a given one.
#[test]
fn without_a_composition_the_minimal_one_takes_effect() {
    let with_keywords = plan(&Composition::minimal().with_keyword_index());
    assert_eq!(taken(&with_keywords), [Some(("files", "file")); 4]);
    let provider = with_keywords.provider(Capability::KeywordSearch).unwrap();
    assert_eq!(
        (provider.name.as_str(), provider.kind()),
        ("keywords", "tantivy")
    );
    assert!(!with_keywords.shared_across_processes());

    let without = plan(&Composition::minimal());
    assert_eq!(taken(&without), [Some(("files", "file")); 4]);
    assert!(without.provider(Capability::KeywordSearch).is_none());
    assert_eq!(without.sidebands, Vec::new());
}

/// Anything else that breaks no rule takes effect as given, and the same
/// composition gives the same plan.
#[test]
fn a_composition_that_breaks_no_rule_takes_effect_as_given() {
    let planned = plan(&valid());
    assert_eq!(
        taken(&planned),
        [
            Some(("main", "sqlite")),
            Some(("main", "sqlite")),
            Some(("files", "file")),
            Some(("main", "sqlite"))
        ]
    );
    assert_eq!(planned, plan(&valid()));
    // A log and a state other processes can see, so they may share it.
    assert!(planned.shared_across_processes());
    // A backend that is listed and takes no role is not in the plan.
    let spare = changed(|composition| composition.backends.push(backend("spare", "file")));
    assert_eq!(plan(&spare), planned);
    // A path travels with its backend.
    let placed = changed(|composition| composition.backends[0].path = Some("db/main.db".into()));
    assert_eq!(plan(&placed).log.path.as_deref(), Some("db/main.db"));
    // The log shared and the state not: not a composition to share.
    let mixed = changed(|composition| composition.roles.state = names(&["files"]));
    assert!(!plan(&mixed).shared_across_processes());
}

/// No content role: the composition takes effect without one. Media writes
/// are then refused by name; that is the writer's business, not a reason
/// to refuse the composition.
#[test]
fn a_composition_without_a_content_role_takes_effect() {
    let planned = plan(&changed(|composition| composition.roles.content.clear()));
    assert_eq!(planned.content, None);
    assert_eq!(planned.log.name, "main");
}

/// Two backends provide one side-band capability: the one listed first
/// provides it, whichever way round they are listed.
#[test]
fn of_two_providers_of_a_capability_the_first_listed_provides() {
    let two = |order: [&str; 2]| {
        changed(|composition| {
            composition.backends.push(backend("words-2", "tantivy"));
            composition.roles.sideband = names(&order);
        })
    };
    let planned = plan(&two(["words", "words-2"]));
    assert_eq!(
        planned.provider(Capability::KeywordSearch).unwrap().name,
        "words"
    );
    assert_eq!(planned.sidebands.len(), 2);
    let planned = plan(&two(["words-2", "words"]));
    assert_eq!(
        planned.provider(Capability::KeywordSearch).unwrap().name,
        "words-2"
    );
}

// --- rows that refuse ----------------------------------------------------------

/// A role names a backend the composition does not list, or a backend is of
/// a kind this program has no adapter for.
#[test]
fn an_unknown_backend_or_kind_is_refused() {
    for role in [
        Role::Log,
        Role::State,
        Role::Content,
        Role::Sideband,
        Role::Keys,
    ] {
        let composition = changed(|composition| {
            let roles = &mut composition.roles;
            let assigned = match role {
                Role::Log => &mut roles.log,
                Role::State => &mut roles.state,
                Role::Content => &mut roles.content,
                Role::Sideband => &mut roles.sideband,
                Role::Keys => &mut roles.keys,
            };
            *assigned = names(&["nowhere"]);
        });
        assert_eq!(
            refusal(&composition),
            InvalidComposition::UnknownBackend {
                role,
                name: "nowhere".to_owned()
            }
        );
    }
    // The kind is refused even when the backend takes no role.
    let composition = changed(|composition| composition.backends.push(backend("odd", "parquet")));
    assert_eq!(
        refusal(&composition),
        InvalidComposition::UnknownKind {
            name: "odd".to_owned(),
            kind: "parquet".to_owned()
        }
    );
}

/// The log has no backend, or more than one; the state and the keys likewise.
#[test]
fn the_log_the_state_and_the_keys_take_exactly_one_backend() {
    let unassigned = changed(|composition| composition.roles.log.clear());
    assert_eq!(
        refusal(&unassigned),
        InvalidComposition::Unassigned { role: Role::Log }
    );
    let unassigned = changed(|composition| composition.roles.state.clear());
    assert_eq!(
        refusal(&unassigned),
        InvalidComposition::Unassigned { role: Role::State }
    );
    // The keys too: a composition written before the key role takes no
    // effect until it names one.
    let unassigned = changed(|composition| composition.roles.keys.clear());
    assert_eq!(
        refusal(&unassigned),
        InvalidComposition::Unassigned { role: Role::Keys }
    );
    let twice = changed(|composition| composition.roles.keys = names(&["main", "files"]));
    assert_eq!(
        refusal(&twice),
        InvalidComposition::AssignedTwice {
            role: Role::Keys,
            names: names(&["main", "files"])
        }
    );
    let twice = changed(|composition| composition.roles.log = names(&["main", "files"]));
    assert_eq!(
        refusal(&twice),
        InvalidComposition::AssignedTwice {
            role: Role::Log,
            names: names(&["main", "files"])
        }
    );
    // The same backend named twice is still two assignments.
    let twice = changed(|composition| composition.roles.state = names(&["main", "main"]));
    assert_eq!(
        refusal(&twice),
        InvalidComposition::AssignedTwice {
            role: Role::State,
            names: names(&["main", "main"])
        }
    );
}

/// The content role has more than one backend: a tenant has at most one
/// content authority.
#[test]
fn the_content_takes_at_most_one_backend() {
    let twice = changed(|composition| {
        composition.backends.push(backend("files-2", "file"));
        composition.roles.content = names(&["files", "files-2"]);
    });
    assert_eq!(
        refusal(&twice),
        InvalidComposition::AssignedTwice {
            role: Role::Content,
            names: names(&["files", "files-2"])
        }
    );
}

/// A backend is given a role its kind does not take.
#[test]
fn a_role_outside_the_backends_declaration_is_refused() {
    let cases = [
        (Role::Content, "main", "sqlite"),
        (Role::Log, "words", "tantivy"),
        (Role::State, "words", "tantivy"),
        (Role::Sideband, "files", "file"),
        (Role::Keys, "words", "tantivy"),
    ];
    for (role, name, kind) in cases {
        let composition = changed(|composition| {
            let roles = &mut composition.roles;
            let assigned = match role {
                Role::Log => &mut roles.log,
                Role::State => &mut roles.state,
                Role::Content => &mut roles.content,
                Role::Sideband => &mut roles.sideband,
                Role::Keys => &mut roles.keys,
            };
            *assigned = names(&[name]);
        });
        assert_eq!(
            refusal(&composition),
            InvalidComposition::RoleNotDeclared {
                role,
                name: name.to_owned(),
                kind: kind.to_owned()
            }
        );
    }
}

/// A declaration made up for the two rows no real adapter can show.
fn declared(guarantees: &'static [Guarantee], conformance: &'static [Role]) -> BackendDeclaration {
    BackendDeclaration {
        kind: "sqlite",
        roles: &[Role::Log, Role::State],
        guarantees,
        capabilities: &[],
        shared_across_processes: true,
        conformance,
        purges: &[],
        baseline: false,
    }
}

/// A backend takes a role without declaring every guarantee the role
/// requires: one missing guarantee refuses the composition and is named.
#[test]
fn a_role_without_all_its_guarantees_is_refused() {
    let all = engram_store_sqlite::DECLARATION.guarantees;
    for role in [Role::Log, Role::State] {
        for missing in role.required() {
            let kept: Vec<Guarantee> = all
                .iter()
                .copied()
                .filter(|guarantee| guarantee != missing)
                .collect();
            let declaration = declared(kept.leak(), &[Role::Log, Role::State]);
            let adapters = [
                declaration,
                engram_store_fs::DECLARATION,
                engram_index_tantivy::DECLARATION,
            ];
            assert_eq!(
                validate(&valid(), &adapters).unwrap_err(),
                InvalidComposition::GuaranteeMissing {
                    role,
                    name: "main".to_owned(),
                    guarantee: *missing
                },
                "{role:?} without {missing:?}"
            );
        }
    }
    // The content role's guarantees are checked the same way.
    let mut files = engram_store_fs::DECLARATION;
    files.guarantees = &[];
    let adapters = [
        engram_store_sqlite::DECLARATION,
        files,
        engram_index_tantivy::DECLARATION,
    ];
    assert!(matches!(
        validate(&valid(), &adapters).unwrap_err(),
        InvalidComposition::GuaranteeMissing {
            role: Role::Content,
            ..
        }
    ));
}

/// A backend takes a role whose conformance suite its declaration does not
/// say it passes.
#[test]
fn a_role_without_its_conformance_is_refused() {
    let all = engram_store_sqlite::DECLARATION.guarantees;
    for (passed, role) in [
        (&[Role::State][..], Role::Log),
        (&[Role::Log][..], Role::State),
    ] {
        let adapters = [
            declared(all, passed),
            engram_store_fs::DECLARATION,
            engram_index_tantivy::DECLARATION,
        ];
        assert_eq!(
            validate(&valid(), &adapters).unwrap_err(),
            InvalidComposition::ConformanceMissing {
                role,
                name: "main".to_owned()
            }
        );
    }
}

/// Two backends under one name: the assignments could mean either, so the
/// composition is refused rather than read one way.
#[test]
fn two_backends_under_one_name_are_refused() {
    let composition = changed(|composition| composition.backends.push(backend("main", "file")));
    assert_eq!(
        refusal(&composition),
        InvalidComposition::DuplicateBackend {
            name: "main".to_owned()
        }
    );
}

// --- the declarations and the wire form -----------------------------------------

/// Each adapter declares the roles it takes, every guarantee those roles
/// require, and the conformance of each: the declarations the table above
/// was run against are the adapters' own.
#[test]
fn each_adapter_declares_what_its_roles_require() {
    let expected: [(&str, &[Role], bool); 3] = [
        (
            "file",
            &[Role::Log, Role::State, Role::Content, Role::Keys],
            false,
        ),
        ("sqlite", &[Role::Log, Role::State, Role::Keys], true),
        ("tantivy", &[Role::Sideband], true),
    ];
    for (declaration, (kind, roles, shared)) in adapters().iter().zip(expected) {
        assert_eq!(declaration.kind, kind);
        assert_eq!(declaration.roles, roles, "{kind}");
        assert_eq!(declaration.conformance, roles, "{kind}");
        assert_eq!(declaration.shared_across_processes, shared, "{kind}");
        for role in roles {
            for guarantee in role.required() {
                assert!(
                    declaration.guarantees.contains(guarantee),
                    "{kind} takes {role:?} without {guarantee:?}"
                );
            }
        }
    }
    assert_eq!(
        engram_index_tantivy::DECLARATION.capabilities,
        &[(Capability::KeywordSearch, Cost::Index)]
    );
    assert_eq!(engram_store_sqlite::DECLARATION.capabilities, &[]);
}

/// A composition is read from JSON as written, and a field it does not
/// know is an error, not something to ignore: a misspelt role would
/// otherwise leave a role unassigned without a word.
#[test]
fn a_composition_file_is_read_strictly() {
    let text = r#"{
        "backends": [
            {"name": "main", "kind": "sqlite", "path": "engram.db"},
            {"name": "files", "kind": "file"},
            {"name": "words", "kind": "tantivy"}
        ],
        "roles": {"log": ["main"], "state": ["main"], "content": ["files"], "sideband": ["words"], "keys": ["main"]}
    }"#;
    let read: Composition = serde_json::from_str(text).unwrap();
    let mut expected = valid();
    expected.backends[0].path = Some("engram.db".to_owned());
    assert_eq!(read, expected);
    // Roles left out are roles with no backend.
    let sparse: Composition =
        serde_json::from_str(r#"{"backends": [], "roles": {"log": ["a"]}}"#).unwrap();
    assert_eq!(sparse.roles.state, Vec::<String>::new());

    for misspelt in [
        r#"{"backends": [], "roles": {"logs": ["main"]}}"#,
        r#"{"backends": [{"name": "a", "kind": "file", "root": "x"}], "roles": {}}"#,
        r#"{"backends": [], "roles": {}, "tenants": []}"#,
    ] {
        assert!(
            serde_json::from_str::<Composition>(misspelt).is_err(),
            "{misspelt}"
        );
    }
}

/// Every refusal says which rule it is and which backend or role broke it,
/// in words an operator can act on.
#[test]
fn a_refusal_names_the_rule_and_the_backend() {
    let said = |composition: &Composition| refusal(composition).to_string();
    let twice = said(&changed(|composition| {
        composition.roles.log = names(&["main", "files"]);
    }));
    assert!(
        twice.contains("log role") && twice.contains("main, files"),
        "{twice}"
    );
    let none = said(&changed(|composition| composition.roles.state.clear()));
    assert!(
        none.contains("state role") && none.contains("exactly one"),
        "{none}"
    );
    let role = said(&changed(|composition| {
        composition.roles.content = names(&["main"]);
    }));
    assert!(
        role.contains("`main`") && role.contains("content role"),
        "{role}"
    );
    let kind = said(&changed(|composition| {
        composition.backends.push(backend("odd", "parquet"));
    }));
    assert!(
        kind.contains("`odd`") && kind.contains("`parquet`"),
        "{kind}"
    );
}
