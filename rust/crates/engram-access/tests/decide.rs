//! The decision against a reference written from the rules, on generated
//! grant sets, identities and requests.
//!
//! Guards: A-3 (acting for another is allowed only what both are allowed),
//! A-7 (a grant reaches only what its scope covers), A-8 (the operator gate)
//! and the boundary rule. The reference enumerates, for each grant, which
//! targets it reaches by walking a path's ancestors one by one, so it shares
//! no code with the decision. Dropping the boundary check, checking only the
//! actor, or matching a prefix against the type turns these tests red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

use std::collections::BTreeSet;

use engram_access::{
    Address, Boundary, Decision, Grant, GrantSet, Holder, Identity, Kind, Missing, Party, Reach,
    Scope, Target, Verb, Wanted, Whose, areas, decide, holds_anywhere, reach, reads_in,
    within_areas,
};
use engram_contract::TenantId;

/// A small linear congruential generator: the same seed gives the same cases.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next()).unwrap() % bound
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

const DOMAINS: [&str; 2] = ["default", "research"];
const TYPES: [&str; 3] = ["text", "media", "task"];
const PRINCIPALS: [&str; 3] = ["ann", "bob", "cal"];
const GROUPS: [&str; 2] = ["team", "ops"];
const PATHS: [&str; 7] = [
    "a.md",
    "projects/x.md",
    "projects/alpha/y.md",
    "projects/alpha/secret/z.md",
    "projects/alphabet.md",
    "notes/n.md",
    "notes/deep/m.md",
];
const PREFIXES: [&str; 6] = [
    "",
    "projects/",
    "projects/alpha/",
    "projects/alpha/secret/",
    "projects/alpha",
    "notes/",
];

fn verb(rng: &mut Lcg) -> Verb {
    *rng.pick(&Verb::ALL)
}

fn scope(rng: &mut Lcg) -> Scope {
    let domain = rng.pick(&DOMAINS).to_string();
    match rng.below(4) {
        0 => Scope::Tenant,
        1 => Scope::Domain(domain),
        2 => Scope::Prefix {
            domain,
            prefix: rng.pick(&PREFIXES).to_string(),
        },
        _ => Scope::Type {
            domain,
            name: rng.pick(&TYPES).to_string(),
        },
    }
}

fn holder(rng: &mut Lcg) -> Holder {
    if rng.below(3) == 0 {
        Holder::Group(rng.pick(&GROUPS).to_string())
    } else {
        Holder::Principal(rng.pick(&PRINCIPALS).to_string())
    }
}

fn party(rng: &mut Lcg) -> Party {
    let groups = GROUPS
        .iter()
        .filter(|_| rng.below(2) == 0)
        .map(ToString::to_string)
        .collect();
    Party {
        name: rng.pick(&PRINCIPALS).to_string(),
        groups,
    }
}

fn grant_set(rng: &mut Lcg) -> (Vec<Grant>, Vec<Boundary>) {
    let grants = (0..rng.below(8))
        .map(|_| Grant {
            holder: holder(rng),
            scope: scope(rng),
            verb: verb(rng),
        })
        .collect();
    let boundaries = (0..rng.below(3))
        .map(|_| Boundary {
            domain: rng.pick(&DOMAINS).to_string(),
            prefix: rng.pick(&PREFIXES[1..]).to_string(),
        })
        .collect();
    (grants, boundaries)
}

fn target(rng: &mut Lcg) -> Target {
    let domain = rng.pick(&DOMAINS).to_string();
    if rng.below(3) == 0 {
        return Target::Scope(scope(rng));
    }
    let type_name = rng.pick(&TYPES).to_string();
    let path = (type_name != "task").then(|| rng.pick(&PATHS).to_string());
    Target::Address(Address {
        domain,
        type_name,
        path,
    })
}

/// Every ancestor prefix of a path, from the empty one to the path itself:
/// "a/b.md" gives "", "a", "a/", "a/b", ... one character at a time, so a
/// string prefix of any length is among them.
fn ancestors(path: &str) -> Vec<&str> {
    (0..=path.len())
        .filter(|end| path.is_char_boundary(*end))
        .map(|end| &path[..end])
        .collect()
}

/// Whether a boundary in `domain` lies on the way down from `from` to `path`:
/// the boundary is an ancestor of the path and `from` is not under it.
fn walls(boundaries: &[Boundary], domain: &str, path: &str, from: Option<&str>) -> bool {
    ancestors(path).into_iter().any(|ancestor| {
        boundaries.iter().any(|boundary| {
            boundary.domain == domain
                && boundary.prefix == ancestor
                && from.is_none_or(|from| !ancestors(from).contains(&ancestor))
        })
    })
}

/// The reference: does a grant of `scope` reach `target`?
fn reference_reaches(boundaries: &[Boundary], scope: &Scope, target: &Target) -> bool {
    match target {
        Target::Address(Address {
            domain,
            type_name,
            path,
        }) => match (scope, path) {
            (Scope::Tenant, None) => true,
            (Scope::Domain(d), None) => d == domain,
            (Scope::Type { domain: d, name }, None) => d == domain && name == type_name,
            (Scope::Prefix { .. }, None) => false,
            (Scope::Tenant, Some(path)) => !walls(boundaries, domain, path, None),
            (Scope::Domain(d), Some(path)) => d == domain && !walls(boundaries, domain, path, None),
            (Scope::Type { domain: d, name }, Some(path)) => {
                d == domain && name == type_name && !walls(boundaries, domain, path, None)
            }
            (Scope::Prefix { domain: d, prefix }, Some(path)) => {
                d == domain
                    && ancestors(path).contains(&prefix.as_str())
                    && !walls(boundaries, domain, path, Some(prefix))
            }
        },
        Target::Scope(wanted) => match wanted {
            Scope::Tenant => *scope == Scope::Tenant,
            Scope::Domain(domain) => {
                *scope == Scope::Tenant || *scope == Scope::Domain(domain.clone())
            }
            Scope::Type { domain, .. } => {
                *scope == Scope::Tenant
                    || *scope == Scope::Domain(domain.clone())
                    || scope == wanted
            }
            Scope::Prefix {
                domain,
                prefix: wanted_prefix,
            } => match scope {
                Scope::Tenant => !walls(boundaries, domain, wanted_prefix, None),
                Scope::Domain(d) => d == domain && !walls(boundaries, domain, wanted_prefix, None),
                Scope::Prefix { domain: d, prefix } => {
                    d == domain
                        && ancestors(wanted_prefix).contains(&prefix.as_str())
                        && !walls(boundaries, domain, wanted_prefix, Some(prefix))
                }
                Scope::Type { .. } => false,
            },
        },
    }
}

fn reference_allows(
    grants: &[Grant],
    boundaries: &[Boundary],
    party: &Party,
    verb: Verb,
    at: &Target,
) -> bool {
    let mut holders = vec![Holder::Principal(party.name.clone())];
    holders.extend(party.groups.iter().cloned().map(Holder::Group));
    grants
        .iter()
        .filter(|grant| grant.verb == verb && holders.contains(&grant.holder))
        .any(|grant| reference_reaches(boundaries, &grant.scope, at))
}

fn reference(
    identity: &Identity,
    wanted: &Wanted,
    grants: &[Grant],
    boundaries: &[Boundary],
) -> Decision {
    match wanted {
        Wanted::Operate => {
            if matches!(identity.kind, Kind::Service | Kind::Operator) {
                Decision::Allowed
            } else {
                Decision::Refused(Missing::OperatorKind)
            }
        }
        Wanted::Act { verb, at } => {
            if !reference_allows(grants, boundaries, &identity.actor, *verb, at) {
                Decision::Refused(Missing::Grant {
                    whose: Whose::Actor,
                    verb: *verb,
                    at: at.clone(),
                })
            } else if let Some(represented) = &identity.on_behalf_of
                && !reference_allows(grants, boundaries, represented, *verb, at)
            {
                Decision::Refused(Missing::Grant {
                    whose: Whose::Represented,
                    verb: *verb,
                    at: at.clone(),
                })
            } else {
                Decision::Allowed
            }
        }
    }
}

fn identity(rng: &mut Lcg) -> Identity {
    let kind = *rng.pick(&[Kind::Human, Kind::Agent, Kind::Service, Kind::Operator]);
    let on_behalf_of = (rng.below(2) == 0).then(|| party(rng));
    Identity {
        tenant: TenantId::try_from("t").unwrap(),
        actor: party(rng),
        kind,
        on_behalf_of,
    }
}

const CASES: u64 = 20_000;

#[test]
fn the_decision_agrees_with_the_reference_on_generated_cases() {
    let mut rng = Lcg(7);
    let mut seen = BTreeSet::new();
    for case in 0..CASES {
        let (grants, boundaries) = grant_set(&mut rng);
        let who = identity(&mut rng);
        let wanted = if rng.below(20) == 0 {
            Wanted::Operate
        } else {
            Wanted::Act {
                verb: verb(&mut rng),
                at: target(&mut rng),
            }
        };
        let set = GrantSet::new(grants.clone(), boundaries.clone());
        let got = decide(&who, &wanted, &set);
        let expected = reference(&who, &wanted, &grants, &boundaries);
        assert_eq!(
            got, expected,
            "case {case}: {who:?} wants {wanted:?} under {grants:?} with {boundaries:?}"
        );
        seen.insert(match &got {
            Decision::Allowed => "allowed",
            Decision::Refused(Missing::OperatorKind) => "operator",
            Decision::Refused(Missing::Grant {
                whose: Whose::Actor,
                ..
            }) => "actor",
            Decision::Refused(Missing::Grant {
                whose: Whose::Represented,
                ..
            }) => "represented",
        });
    }
    // The generator reached every answer, so agreement is not vacuous.
    assert_eq!(seen.len(), 4, "answers seen: {seen:?}");
}

#[test]
fn a_read_that_is_allowed_lies_within_the_reach() {
    let mut rng = Lcg(11);
    let mut inside = 0;
    for _ in 0..CASES {
        let (grants, boundaries) = grant_set(&mut rng);
        let who = identity(&mut rng);
        let set = GrantSet::new(grants, boundaries);
        let domain = *rng.pick(&DOMAINS);
        let reached = reach(&who, Verb::Read, domain, &["text", "media"], &set);
        for path in PATHS {
            for type_name in ["text", "media"] {
                let at = Target::Address(Address {
                    domain: domain.to_owned(),
                    type_name: type_name.to_owned(),
                    path: Some(path.to_owned()),
                });
                if decide(
                    &who,
                    &Wanted::Act {
                        verb: Verb::Read,
                        at,
                    },
                    &set,
                ) == Decision::Allowed
                {
                    inside += 1;
                    let covered = match &reached {
                        Reach::All => true,
                        Reach::Prefixes(prefixes) => prefixes
                            .iter()
                            .any(|prefix| path.starts_with(prefix.as_str())),
                    };
                    assert!(covered, "{path} is readable but outside {reached:?}");
                }
            }
        }
    }
    assert!(inside > 1_000, "only {inside} readable paths were checked");
}

#[test]
fn a_reach_narrowed_to_a_request_scans_each_path_once() {
    let reach = Reach::Prefixes(vec!["notes/".into(), "projects/alpha/".into()]);
    assert_eq!(
        reach.within("projects/"),
        vec!["projects/alpha/".to_owned()]
    );
    assert_eq!(
        reach.within("projects/alpha/secret/"),
        vec!["projects/alpha/secret/".to_owned()]
    );
    assert_eq!(reach.within("other/"), Vec::<String>::new());
    assert_eq!(
        reach.within(""),
        vec!["notes/".to_owned(), "projects/alpha/".to_owned()]
    );
    assert_eq!(Reach::All.within("projects/"), vec!["projects/".to_owned()]);
}

fn person(name: &str, groups: &[&str]) -> Party {
    Party {
        name: name.into(),
        groups: groups.iter().map(ToString::to_string).collect(),
    }
}

fn text_at(path: &str) -> Target {
    Target::Address(Address {
        domain: "default".into(),
        type_name: "text".into(),
        path: Some(path.into()),
    })
}

fn grant(holder: Holder, scope: Scope, verb: Verb) -> Grant {
    Grant {
        holder,
        scope,
        verb,
    }
}

fn prefix(prefix: &str) -> Scope {
    Scope::Prefix {
        domain: "default".into(),
        prefix: prefix.into(),
    }
}

#[test]
fn an_agent_acting_for_a_person_is_refused_where_either_falls_short() {
    let grants = GrantSet::new(
        [
            grant(
                Holder::Principal("agent".into()),
                Scope::Tenant,
                Verb::Write,
            ),
            grant(
                Holder::Principal("lin".into()),
                prefix("notes/"),
                Verb::Write,
            ),
        ],
        [],
    );
    let agent = Identity {
        tenant: TenantId::try_from("t").unwrap(),
        actor: person("agent", &[]),
        kind: Kind::Agent,
        on_behalf_of: Some(person("lin", &[])),
    };
    let write = |path: &str| Wanted::Act {
        verb: Verb::Write,
        at: text_at(path),
    };
    assert_eq!(
        decide(&agent, &write("notes/x.md"), &grants),
        Decision::Allowed
    );
    assert_eq!(
        decide(&agent, &write("plans/y.md"), &grants),
        Decision::Refused(Missing::Grant {
            whose: Whose::Represented,
            verb: Verb::Write,
            at: text_at("plans/y.md")
        })
    );
}

#[test]
fn a_boundary_stops_grants_from_above_and_lets_those_below_through() {
    let grants = GrantSet::new(
        [
            grant(Holder::Group("team".into()), Scope::Tenant, Verb::Read),
            grant(
                Holder::Principal("ann".into()),
                prefix("projects/secret/"),
                Verb::Read,
            ),
        ],
        [Boundary {
            domain: "default".into(),
            prefix: "projects/secret/".into(),
        }],
    );
    let reader = |name: &str| Identity {
        tenant: TenantId::try_from("t").unwrap(),
        actor: person(name, &["team"]),
        kind: Kind::Human,
        on_behalf_of: None,
    };
    let read = |path: &str| Wanted::Act {
        verb: Verb::Read,
        at: text_at(path),
    };
    assert_eq!(
        decide(&reader("bob"), &read("projects/open.md"), &grants),
        Decision::Allowed
    );
    assert!(matches!(
        decide(&reader("bob"), &read("projects/secret/plan.md"), &grants),
        Decision::Refused(_)
    ));
    assert_eq!(
        decide(&reader("ann"), &read("projects/secret/plan.md"), &grants),
        Decision::Allowed
    );
    // Without its boundaries the set keeps every grant: the tenant-wide read
    // reaches under the prefix again, and nothing else is given.
    let above = grants.without_boundaries();
    assert_eq!(
        decide(&reader("bob"), &read("projects/secret/plan.md"), &above),
        Decision::Allowed
    );
    let outsider = Identity {
        actor: person("eve", &[]),
        ..reader("eve")
    };
    assert!(matches!(
        decide(&outsider, &read("projects/open.md"), &above),
        Decision::Refused(_)
    ));
}

#[test]
fn only_service_and_operator_identities_pass_the_operator_gate() {
    for (kind, allowed) in [
        (Kind::Human, false),
        (Kind::Agent, false),
        (Kind::Service, true),
        (Kind::Operator, true),
    ] {
        let who = Identity {
            tenant: TenantId::try_from("t").unwrap(),
            actor: person("x", &[]),
            kind,
            on_behalf_of: None,
        };
        assert_eq!(
            decide(&who, &Wanted::Operate, &GrantSet::default()) == Decision::Allowed,
            allowed,
            "{kind:?}"
        );
    }
}

#[test]
fn a_reach_is_no_wider_than_the_grants_in_its_domain() {
    let reader = Identity {
        tenant: TenantId::try_from("t").unwrap(),
        actor: person("ann", &[]),
        kind: Kind::Human,
        on_behalf_of: None,
    };
    let elsewhere = GrantSet::new(
        [
            grant(
                Holder::Principal("ann".into()),
                Scope::Domain("research".into()),
                Verb::Read,
            ),
            grant(
                Holder::Principal("ann".into()),
                Scope::Prefix {
                    domain: "research".into(),
                    prefix: "notes/".into(),
                },
                Verb::Read,
            ),
            grant(
                Holder::Principal("ann".into()),
                Scope::Type {
                    domain: "research".into(),
                    name: "text".into(),
                },
                Verb::Read,
            ),
        ],
        [],
    );
    assert_eq!(
        reach(&reader, Verb::Read, "default", &["text"], &elsewhere),
        Reach::Prefixes(Vec::new())
    );
    let here = GrantSet::new(
        [grant(
            Holder::Principal("ann".into()),
            prefix("notes/"),
            Verb::Read,
        )],
        [],
    );
    assert_eq!(
        reach(&reader, Verb::Read, "default", &["text"], &here),
        Reach::Prefixes(vec!["notes/".into()])
    );
    // A node type's items have no paths: its grant reaches none.
    let nodes = GrantSet::new(
        [grant(
            Holder::Principal("ann".into()),
            Scope::Type {
                domain: "default".into(),
                name: "task".into(),
            },
            Verb::Read,
        )],
        [],
    );
    assert_eq!(
        reach(&reader, Verb::Read, "default", &["text", "media"], &nodes),
        Reach::Prefixes(Vec::new())
    );
}

#[test]
fn kinds_and_verbs_carry_the_names_the_wire_uses() {
    let kinds: Vec<&str> = [Kind::Human, Kind::Agent, Kind::Service, Kind::Operator]
        .map(Kind::as_str)
        .to_vec();
    assert_eq!(kinds, ["human", "agent", "service", "operator"]);
    let verbs: Vec<&str> = Verb::ALL.map(Verb::as_str).to_vec();
    assert_eq!(verbs, ["read", "write", "define", "erase", "share"]);
}

#[test]
fn the_areas_of_a_read_are_exactly_what_the_decision_allows() {
    let mut rng = Lcg(29);
    let (mut allowed, mut refused) = (0, 0);
    for _ in 0..CASES {
        let (grants, boundaries) = grant_set(&mut rng);
        let who = identity(&mut rng);
        let set = GrantSet::new(grants, boundaries);
        let domain = *rng.pick(&DOMAINS);
        for type_name in ["text", "media"] {
            let reached = areas(&who, Verb::Read, domain, type_name, &set);
            for path in PATHS {
                let at = Target::Address(Address {
                    domain: domain.to_owned(),
                    type_name: type_name.to_owned(),
                    path: Some(path.to_owned()),
                });
                let decided = decide(
                    &who,
                    &Wanted::Act {
                        verb: Verb::Read,
                        at,
                    },
                    &set,
                ) == Decision::Allowed;
                assert_eq!(
                    within_areas(&reached, path),
                    decided,
                    "{path} ({type_name}) in {domain}: areas {reached:?}"
                );
                if decided {
                    allowed += 1;
                } else {
                    refused += 1;
                }
            }
        }
    }
    assert!(
        allowed > 1_000 && refused > 1_000,
        "{allowed} allowed, {refused} refused"
    );
}

/// What lies at or below a scope, boundaries aside: the tenant covers all,
/// a domain what is in it, a prefix the longer prefixes of its domain, a
/// type itself. Each wrong arm, or one that ignores the domain, turns this
/// red.
#[test]
fn a_scope_covers_what_lies_at_or_below_it() {
    let domain = |name: &str| Scope::Domain(name.to_owned());
    let at = |domain: &str, prefix: &str| Scope::Prefix {
        domain: domain.to_owned(),
        prefix: prefix.to_owned(),
    };
    let of = |domain: &str, name: &str| Scope::Type {
        domain: domain.to_owned(),
        name: name.to_owned(),
    };
    let table = [
        (Scope::Tenant, Scope::Tenant, true),
        (Scope::Tenant, at("b", "x/"), true),
        (domain("a"), domain("a"), true),
        (domain("a"), domain("b"), false),
        (domain("a"), at("a", "x/"), true),
        (domain("a"), at("b", "x/"), false),
        (domain("a"), of("a", "task"), true),
        (domain("a"), of("b", "task"), false),
        (domain("a"), Scope::Tenant, false),
        (at("a", "x/"), at("a", "x/y/"), true),
        (at("a", "x/"), at("a", "x/"), true),
        (at("a", "x/y/"), at("a", "x/"), false),
        (at("a", "x/"), at("b", "x/y/"), false),
        (at("a", "x/"), of("a", "task"), false),
        (at("a", "x/"), domain("a"), false),
        (of("a", "task"), of("a", "task"), true),
        (of("a", "task"), of("a", "note"), false),
        (of("a", "task"), of("b", "task"), false),
        (of("a", "task"), at("a", "x/"), false),
    ];
    for (outer, inner, expected) in table {
        assert_eq!(outer.covers(&inner), expected, "{outer:?} covers {inner:?}");
    }
}

#[test]
fn a_party_reads_in_a_domain_when_some_read_grant_reaches_into_it() {
    let bob = person("bob", &["team"]);
    let who = |on_behalf_of: Option<Party>| Identity {
        tenant: TenantId::try_from("t").unwrap(),
        actor: bob.clone(),
        kind: if on_behalf_of.is_some() {
            Kind::Agent
        } else {
            Kind::Human
        },
        on_behalf_of,
    };
    let to_bob = |scope: Scope, verb: Verb| grant(Holder::Principal("bob".into()), scope, verb);
    let research = |name: &str| Scope::Type {
        domain: "research".into(),
        name: name.into(),
    };
    let cases = [
        (vec![to_bob(Scope::Tenant, Verb::Read)], true, true),
        (
            vec![to_bob(Scope::Domain("research".into()), Verb::Read)],
            true,
            false,
        ),
        (
            vec![to_bob(
                Scope::Prefix {
                    domain: "research".into(),
                    prefix: "a/".into(),
                },
                Verb::Read,
            )],
            true,
            false,
        ),
        (vec![to_bob(research("task"), Verb::Read)], true, false),
        (
            vec![to_bob(Scope::Domain("research".into()), Verb::Write)],
            false,
            false,
        ),
        (
            vec![grant(
                Holder::Group("team".into()),
                Scope::Domain("research".into()),
                Verb::Read,
            )],
            true,
            false,
        ),
        (vec![], false, false),
    ];
    for (held, in_research, in_default) in cases {
        let grants = GrantSet::new(held.clone(), []);
        assert_eq!(
            reads_in(&who(None), "research", &grants),
            in_research,
            "{held:?}"
        );
        assert_eq!(
            reads_in(&who(None), "default", &grants),
            in_default,
            "{held:?}"
        );
    }
    // Acting for someone, both must read there.
    let grants = GrantSet::new([to_bob(Scope::Tenant, Verb::Read)], []);
    assert!(!reads_in(
        &who(Some(person("ren", &[]))),
        "research",
        &grants
    ));
    let grants = GrantSet::new(
        [
            to_bob(Scope::Tenant, Verb::Read),
            grant(
                Holder::Principal("ren".into()),
                research("task"),
                Verb::Read,
            ),
        ],
        [],
    );
    assert!(reads_in(
        &who(Some(person("ren", &[]))),
        "research",
        &grants
    ));
}

/// Whether an identity may do a verb to some item of a type anywhere: a
/// grant over the tenant, a domain or a prefix reaches every type; one over
/// a type only that type; every party it acts as must hold one.
#[test]
fn a_party_holds_a_verb_on_a_type_somewhere_when_a_grant_reaches_it() {
    let bob = person("bob", &["team"]);
    let who = |on_behalf_of: Option<Party>| Identity {
        tenant: TenantId::try_from("t").unwrap(),
        actor: bob.clone(),
        kind: if on_behalf_of.is_some() {
            Kind::Agent
        } else {
            Kind::Human
        },
        on_behalf_of,
    };
    let to = |holder: &str, scope: Scope, verb: Verb| {
        grant(Holder::Principal(holder.into()), scope, verb)
    };
    let typed = |name: &str| Scope::Type {
        domain: "research".into(),
        name: name.into(),
    };
    let cases = [
        (vec![to("bob", Scope::Tenant, Verb::Write)], true),
        (
            vec![to("bob", Scope::Domain("research".into()), Verb::Write)],
            true,
        ),
        (vec![to("bob", prefix("notes/"), Verb::Write)], true),
        (vec![to("bob", typed("media"), Verb::Write)], true),
        (vec![to("bob", typed("text"), Verb::Write)], false),
        (vec![to("bob", Scope::Tenant, Verb::Read)], false),
        (vec![to("ren", Scope::Tenant, Verb::Write)], false),
        (
            vec![grant(
                Holder::Group("team".into()),
                typed("media"),
                Verb::Write,
            )],
            true,
        ),
        (vec![], false),
    ];
    for (held, holds) in cases {
        let grants = GrantSet::new(held.clone(), []);
        assert_eq!(
            holds_anywhere(&who(None), Verb::Write, "media", &grants),
            holds,
            "{held:?}"
        );
    }
    // Acting for someone, both must hold it.
    let ren = || Some(person("ren", &[]));
    let only_bob = GrantSet::new([to("bob", Scope::Tenant, Verb::Write)], []);
    assert!(!holds_anywhere(
        &who(ren()),
        Verb::Write,
        "media",
        &only_bob
    ));
    let both = GrantSet::new(
        [
            to("bob", Scope::Tenant, Verb::Write),
            to("ren", typed("media"), Verb::Write),
        ],
        [],
    );
    assert!(holds_anywhere(&who(ren()), Verb::Write, "media", &both));
}

/// A grant set says whether any boundary is in force, and taking the
/// boundaries away leaves it with none.
#[test]
fn a_grant_set_says_whether_a_boundary_is_in_force() {
    let grants = [grant(
        Holder::Principal("bob".into()),
        Scope::Tenant,
        Verb::Read,
    )];
    assert!(!GrantSet::new(grants.clone(), []).has_boundaries());
    let walled = GrantSet::new(
        grants,
        [Boundary {
            domain: "default".into(),
            prefix: "secret/".into(),
        }],
    );
    assert!(walled.has_boundaries());
    assert!(!walled.without_boundaries().has_boundaries());
}
