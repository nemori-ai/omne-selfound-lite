//! Reads narrowed to what the caller sees, against a reference.
//!
//! Guards C8 and A-6: on generated grants, boundaries and delegations over
//! one set of texts, a reader's listing (every page and its total), literal
//! search (every page and its total) and change feed hold exactly the items
//! the decision lets it read, and no grant or boundary change unless it may
//! share where that reaches. A total counted before narrowing, a page that
//! skips by the unnarrowed order, or a boundary that the scan ignores turns
//! these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

mod common;

use std::collections::BTreeSet;

use common::mem::{Rig, attribution, wait};
use engram_access::{
    Address, Boundary, Decision, Grant, GrantSet, Holder, Identity, Kind, Party, Scope, Target,
    Verb, Wanted, decide,
};
use engram_contract::{ChangedKind, ChangesResult, ItemId, ItemListResult, Path, SearchResult};
use engram_data::authorize::{Caller, boundary_key, boundary_payload, grant_key, grant_payload};
use engram_data::changes::{Asked, changes};
use engram_data::scope::ReadScope;
use engram_data::search::{LiteralQuery, search_literal};
use engram_data::{Answer, ItemKind, Seen, Source, list_items};
use engram_kernel::{BOUNDARY_TYPE, Batch, Envelope, GRANT_TYPE, Target as EnvelopeTarget};

const CASES: usize = 150;
const PATHS: [&str; 8] = [
    "a.md",
    "projects/x.md",
    "projects/alpha/y.md",
    "projects/alpha/secret/z.md",
    "projects/alphabet.md",
    "notes/n.md",
    "notes/deep/m.md",
    "zeta.md",
];
const PREFIXES: [&str; 6] = [
    "",
    "projects/",
    "projects/alpha/",
    "projects/alpha/secret/",
    "projects/alpha",
    "notes/",
];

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

fn scope(rng: &mut Lcg) -> Scope {
    match rng.below(6) {
        0 => Scope::Tenant,
        1 => Scope::Domain("default".to_owned()),
        2 => Scope::Type {
            domain: "default".to_owned(),
            name: "text".to_owned(),
        },
        _ => Scope::Prefix {
            domain: "default".to_owned(),
            prefix: (*rng.pick(&PREFIXES)).to_owned(),
        },
    }
}

/// A reader, the grants the deployment gives it, the grants kept for it in
/// the store, and the boundaries there.
struct Case {
    reader: Caller,
    kept: Vec<Grant>,
    boundaries: Vec<Boundary>,
}

fn case(rng: &mut Lcg) -> Case {
    let acts_for = rng.below(3) == 0;
    let actor = Party {
        name: "bob".to_owned(),
        groups: if rng.below(2) == 0 {
            BTreeSet::from(["team".to_owned()])
        } else {
            BTreeSet::new()
        },
    };
    let holder = |rng: &mut Lcg, acts_for: bool| match rng.below(if acts_for { 3 } else { 2 }) {
        0 => Holder::Principal("bob".to_owned()),
        1 => Holder::Group("team".to_owned()),
        _ => Holder::Principal("lin".to_owned()),
    };
    let grants = |rng: &mut Lcg, count: usize| -> Vec<Grant> {
        (0..count)
            .map(|_| Grant {
                holder: holder(rng, acts_for),
                scope: scope(rng),
                verb: if rng.below(5) == 0 {
                    Verb::Share
                } else {
                    Verb::Read
                },
            })
            .collect()
    };
    let count = rng.below(3);
    let initial = grants(rng, count);
    // One node keeps one grant: the same grant twice is kept once.
    let count = rng.below(4);
    let kept: Vec<Grant> = grants(rng, count)
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let boundaries = (0..rng.below(3))
        .map(|_| Boundary {
            domain: "default".to_owned(),
            prefix: (*rng.pick(&PREFIXES[1..])).to_owned(),
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Case {
        reader: Caller {
            identity: Identity {
                tenant: common::mem::tenant(),
                actor,
                kind: if acts_for { Kind::Agent } else { Kind::Human },
                on_behalf_of: acts_for.then(|| Party {
                    name: "lin".to_owned(),
                    groups: BTreeSet::new(),
                }),
            },
            initial,
        },
        kept,
        boundaries,
    }
}

fn owner() -> Caller {
    Caller::owner(common::mem::tenant())
}

fn keep(rig: &Rig, type_name: &str, key: String, payload: serde_json::Value) {
    let envelope = Envelope {
        kind: "node_put".to_owned(),
        target: EnvelopeTarget::Key {
            node_type: type_name.to_owned(),
            key,
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload,
        based_on: None,
        attribution: attribution("owner", "tool:access_grant"),
    };
    let batch = Batch {
        envelopes: vec![envelope],
    };
    match wait(rig.writer.govern(None, &batch, &owner())) {
        Answer::Applied { .. } | Answer::Unchanged { .. } => {}
        other => panic!("the owner keeps any grant: {other:?}"),
    }
}

/// The store a case reads: every path written, then the grants and the
/// boundaries kept.
fn store(case: &Case) -> Rig {
    let rig = Rig::new();
    for at in PATHS {
        common::mem::applied(rig.write(at, &format!("tide at {at}"), None));
    }
    for grant in &case.kept {
        keep(&rig, GRANT_TYPE, grant_key(grant), grant_payload(grant));
    }
    for boundary in &case.boundaries {
        keep(
            &rig,
            BOUNDARY_TYPE,
            boundary_key(boundary),
            boundary_payload(boundary),
        );
    }
    rig
}

/// The paths the reference decision lets the reader read.
fn readable(case: &Case) -> BTreeSet<String> {
    let grants = GrantSet::new(
        case.reader.initial.iter().chain(&case.kept).cloned(),
        case.boundaries.iter().cloned(),
    );
    PATHS
        .iter()
        .filter(|at| {
            let wanted = Wanted::Act {
                verb: Verb::Read,
                at: Target::Address(Address {
                    domain: "default".to_owned(),
                    type_name: "text".to_owned(),
                    path: Some((**at).to_owned()),
                }),
            };
            decide(&case.reader.identity, &wanted, &grants) == Decision::Allowed
        })
        .map(|at| (*at).to_owned())
        .collect()
}

/// Every page of a listing under `prefix`, two items a page, and the
/// total each page reported.
fn listed(rig: &Rig, scope: &ReadScope, prefix: &str) -> (Vec<String>, BTreeSet<u64>) {
    let view = rig.view();
    let (mut paths, mut totals, mut cursor) = (Vec::new(), BTreeSet::new(), None::<Path>);
    loop {
        let page = wait(list_items(
            view.as_ref(),
            scope,
            prefix,
            None,
            cursor.as_ref(),
            Some(2),
            None,
        ))
        .unwrap();
        let ItemListResult::Served {
            items, total, next, ..
        } = page
        else {
            panic!("a listing is served");
        };
        totals.insert(total);
        paths.extend(items.iter().map(|item| item.path.to_string()));
        match next {
            Some(next) => cursor = Some(next),
            None => return (paths, totals),
        }
    }
}

/// Every page of a literal search, two hits a page, and the totals.
fn searched(rig: &Rig, scope: &ReadScope) -> (Vec<String>, BTreeSet<u64>) {
    let view = rig.view();
    let (mut paths, mut totals, mut cursor) = (Vec::new(), BTreeSet::new(), None);
    loop {
        let query = LiteralQuery {
            text: "tide".to_owned(),
            prefix: None,
            origin: None,
            cursor,
            limit: 2,
        };
        let SearchResult::Served {
            hits, total, next, ..
        } = wait(search_literal(view.as_ref(), scope, &query, None)).unwrap()
        else {
            panic!("a literal search is served");
        };
        totals.insert(total);
        paths.extend(hits.iter().map(|hit| hit.path.to_string()));
        match next {
            Some(next) => cursor = Some(next),
            None => return (paths, totals),
        }
    }
}

#[test]
fn a_reader_lists_searches_and_follows_only_what_it_may_read() {
    let mut rng = Lcg(41);
    let (mut some, mut none, mut all) = (0, 0, 0);
    for _ in 0..CASES {
        let case = case(&mut rng);
        let rig = store(&case);
        let expected = readable(&case);
        match expected.len() {
            0 => none += 1,
            n if n == PATHS.len() => all += 1,
            _ => some += 1,
        }
        let view = rig.view();
        let scope = wait(ReadScope::of(view.as_ref(), &case.reader)).unwrap();
        drop(view);

        for prefix in PREFIXES {
            let (paths, totals) = listed(&rig, &scope, prefix);
            let wanted: Vec<String> = expected
                .iter()
                .filter(|at| at.starts_with(prefix))
                .cloned()
                .collect();
            assert_eq!(paths, wanted, "listing {prefix:?}");
            assert_eq!(
                totals,
                BTreeSet::from([u64::try_from(wanted.len()).unwrap()]),
                "listing {prefix:?} counts only what is read"
            );
        }

        let (hits, totals) = searched(&rig, &scope);
        let wanted: Vec<String> = expected.iter().cloned().collect();
        assert_eq!(hits, wanted, "literal search");
        assert_eq!(
            totals,
            BTreeSet::from([u64::try_from(wanted.len()).unwrap()])
        );

        let view = rig.view();
        let source = Source {
            tenant: &common::mem::tenant(),
            view: view.as_ref(),
            log: rig.log.as_ref(),
            scope: &scope,
        };
        let asked = Asked {
            since: None,
            prefix: None,
            limit: Some(100),
        };
        let ChangesResult::Served {
            changes,
            next,
            head,
            ..
        } = wait(changes(&source, asked)).unwrap();
        assert_eq!(next.0, head.0, "the feed moves past what it does not show");
        let texts: BTreeSet<String> = changes
            .iter()
            .filter(|change| change.kind == ChangedKind::Text)
            .filter_map(|change| change.path.as_ref().map(|path| path.as_str().to_owned()))
            .collect();
        assert_eq!(texts, expected, "the feed's texts");
        let told = changes
            .iter()
            .filter(|change| matches!(change.kind, ChangedKind::Grant | ChangedKind::Boundary))
            .count();
        let may_share = GrantSet::new(
            case.reader.initial.iter().chain(&case.kept).cloned(),
            case.boundaries.iter().cloned(),
        );
        let shared = case
            .kept
            .iter()
            .map(|grant| grant.scope.clone())
            .chain(case.boundaries.iter().map(|boundary| Scope::Prefix {
                domain: boundary.domain.clone(),
                prefix: boundary.prefix.clone(),
            }))
            .filter(|at| {
                decide(
                    &case.reader.identity,
                    &Wanted::Act {
                        verb: Verb::Share,
                        at: Target::Scope(at.clone()),
                    },
                    &may_share,
                ) == Decision::Allowed
            })
            .count();
        assert_eq!(
            told, shared,
            "grant and boundary changes go to whom may share"
        );
    }
    assert!(
        some > 20 && none > 5 && all > 5,
        "{some} partial, {none} empty, {all} whole"
    );
}

#[test]
fn a_keyword_search_filters_each_kind_by_where_that_kind_is_read() {
    let party = |name: &str| Party {
        name: name.to_owned(),
        groups: BTreeSet::new(),
    };
    let reads = |scope: Scope| Caller {
        identity: Identity {
            tenant: common::mem::tenant(),
            actor: party("bob"),
            kind: Kind::Human,
            on_behalf_of: None,
        },
        initial: vec![Grant {
            holder: Holder::Principal("bob".to_owned()),
            scope,
            verb: Verb::Read,
        }],
    };
    let media_only = ReadScope::initial(&reads(Scope::Type {
        domain: "default".to_owned(),
        name: "media".to_owned(),
    }));
    assert!(matches!(media_only.seen(ItemKind::Media), Seen::Everything));
    assert!(
        matches!(media_only.seen(ItemKind::Text), Seen::Parties(_)),
        "every media path read says nothing of where text is read"
    );
    let tenant = ReadScope::initial(&reads(Scope::Tenant));
    assert!(matches!(tenant.seen(ItemKind::Text), Seen::Everything));
    assert!(tenant.sees_everything());
    assert!(!media_only.sees_everything());
}
