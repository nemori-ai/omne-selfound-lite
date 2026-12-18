//! Reads narrowed to what the caller sees, against a reference.
//!
//! Guards C8 and A-6: on generated grants, boundaries and delegations over
//! one set of texts, a reader's listing (every page and its total), literal
//! search (every page and its total) and change feed hold exactly the items
//! the decision lets it read, no grant change unless it may share where
//! that reaches, and no boundary change unless it may set the boundary. A
//! total counted before narrowing, a page that skips by the unnarrowed
//! order, or a boundary that the scan ignores turns these red.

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

/// How many grant and boundary changes the reader's feed shows: a grant's
/// to whom may share where it reaches; a boundary's to whom may set or
/// remove it, judged from above it.
fn governance_shown(case: &Case) -> usize {
    let held: Vec<Grant> = case
        .reader
        .initial
        .iter()
        .chain(&case.kept)
        .cloned()
        .collect();
    let bounded = GrantSet::new(held.iter().cloned(), case.boundaries.iter().cloned());
    let from_above = GrantSet::new(held, []);
    let allows = |at: Scope, grants: &GrantSet| {
        decide(
            &case.reader.identity,
            &Wanted::Act {
                verb: Verb::Share,
                at: Target::Scope(at),
            },
            grants,
        ) == Decision::Allowed
    };
    let grants = case
        .kept
        .iter()
        .filter(|grant| allows(grant.scope.clone(), &bounded))
        .count();
    let boundaries = case
        .boundaries
        .iter()
        .filter(|boundary| {
            let at = Scope::Prefix {
                domain: boundary.domain.clone(),
                prefix: boundary.prefix.clone(),
            };
            allows(at, &from_above)
        })
        .count();
    grants + boundaries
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
        let scope = wait(ReadScope::of(view.as_ref(), &case.reader, "default")).unwrap();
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
            keyring: rig.keyring.as_ref(),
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
        let shown = governance_shown(&case);
        assert_eq!(
            told, shown,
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
    let media_only = ReadScope::initial(
        &reads(Scope::Type {
            domain: "default".to_owned(),
            name: "media".to_owned(),
        }),
        "default",
    );
    assert!(matches!(media_only.seen(ItemKind::Media), Seen::Everything));
    assert!(
        matches!(media_only.seen(ItemKind::Text), Seen::Parties(_)),
        "every media path read says nothing of where text is read"
    );
    let tenant = ReadScope::initial(&reads(Scope::Tenant), "default");
    assert!(matches!(tenant.seen(ItemKind::Text), Seen::Everything));
    assert!(tenant.sees_everything());
    assert!(!media_only.sees_everything());
}

/// A reader of `notes/` and of `task` nodes, and nothing else.
fn notes_and_tasks() -> Caller {
    let grant = |scope: Scope| Grant {
        holder: Holder::Principal("bob".to_owned()),
        scope,
        verb: Verb::Read,
    };
    Caller {
        identity: Identity {
            tenant: common::mem::tenant(),
            actor: Party {
                name: "bob".to_owned(),
                groups: BTreeSet::new(),
            },
            kind: Kind::Human,
            on_behalf_of: None,
        },
        initial: vec![
            grant(Scope::Prefix {
                domain: "default".to_owned(),
                prefix: "notes/".to_owned(),
            }),
            grant(Scope::Type {
                domain: "default".to_owned(),
                name: "task".to_owned(),
            }),
        ],
    }
}

fn at(path: &str) -> Path {
    Path::try_from(path.to_owned()).unwrap()
}

/// Each question a read puts to its scope answers as the decision does:
/// an item by its path, a node by its type, and a system type never. A
/// predicate that answers yes whatever it is asked, or that lets a type
/// through on either half of its test, turns this red.
#[test]
fn each_question_a_read_asks_its_scope_is_answered_by_the_grants() {
    let scope = ReadScope::initial(&notes_and_tasks(), "default");
    assert!(!scope.sees_everything());
    assert!(scope.sees_item(ItemKind::Text, &at("notes/a.md")));
    assert!(!scope.sees_item(ItemKind::Text, &at("other/a.md")));
    assert!(scope.sees_type("task"));
    assert!(!scope.sees_type("person"), "a type no grant names");
    assert!(!scope.sees_type("_grant"), "a system type");
    assert!(
        !ReadScope::initial(&owner(), "default").sees_type("_grant"),
        "a system type, even to the owner"
    );

    let refused = |answer: Result<(), engram_data::ReadError>| answer.unwrap_err().code.to_string();
    assert!(scope.admit_path(&at("notes/a.md")).is_ok());
    assert_eq!(refused(scope.admit_path(&at("other/a.md"))), "no_grant");
    assert!(scope.admit_item(ItemKind::Text, &at("notes/a.md")).is_ok());
    assert_eq!(
        refused(scope.admit_item(ItemKind::Media, &at("other/a.png"))),
        "no_grant"
    );
    assert!(scope.admit_type("task").is_ok());
    assert_eq!(refused(scope.admit_type("person")), "no_grant");
    assert_eq!(refused(scope.admit_type("_grant")), "type_not_found");

    // A reader of every media item may name any path: something there may
    // be read whatever it holds.
    let media = Caller {
        initial: vec![Grant {
            holder: Holder::Principal("bob".to_owned()),
            scope: Scope::Type {
                domain: "default".to_owned(),
                name: "media".to_owned(),
            },
            verb: Verb::Read,
        }],
        ..notes_and_tasks()
    };
    let media = ReadScope::initial(&media, "default");
    assert!(media.admit_path(&at("other/a.png")).is_ok());
    assert_eq!(
        refused(media.admit_item(ItemKind::Text, &at("other/a.md"))),
        "no_grant"
    );
}

/// What an identifier names is seen by its address now, and bytes are
/// given to whoever reads a current media item that holds them. Seeing
/// every identifier, matching a node to the wrong type, or giving bytes
/// that only a deleted item or an unseen one holds, turns this red.
#[test]
fn an_identifier_and_a_digest_are_seen_where_what_they_name_is_read() {
    let rig = Rig::new();
    let owner = owner();
    let declare = |name: &str| Envelope {
        kind: "type_declare".to_owned(),
        target: EnvelopeTarget::Type {
            name: name.to_owned(),
        },
        payload: serde_json::json!({"form": "type", "kind": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:type_define"),
    };
    let node_of = |type_name: &str| Envelope {
        kind: "node_put".to_owned(),
        target: EnvelopeTarget::Key {
            node_type: type_name.to_owned(),
            key: "k".to_owned(),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: serde_json::json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: attribution("owner", "tool:graph_write"),
    };
    let settled = |envelope: Envelope| match wait(rig.writer.settle(
        None,
        &Batch {
            envelopes: vec![envelope],
        },
        &owner,
    )) {
        Answer::Applied { receipt, .. } => match receipt.settled.last() {
            Some(engram_data::record::RecordedSettled::Item { item_id, .. }) => {
                Some(item_id.clone())
            }
            _ => None,
        },
        other => panic!("the owner writes anything: {other:?}"),
    };
    settled(declare("person"));
    settled(declare("task"));
    let person = settled(node_of("person")).unwrap();
    let task = settled(node_of("task")).unwrap();
    let note = common::mem::applied(rig.write("notes/a.md", "a note", None)).item_id;
    let other = common::mem::applied(rig.write("other/a.md", "elsewhere", None)).item_id;
    common::mem::applied(rig.media_write("notes/p.png", 0, None));
    common::mem::applied(rig.media_write("other/q.png", 1, None));
    common::mem::applied(rig.media_write("notes/r.png", 2, None));
    common::mem::applied(rig.delete("notes/r.png", None));

    let view = rig.view();
    let scope = ReadScope::initial(&notes_and_tasks(), "default");
    let sees = |item_id: &ItemId| wait(scope.sees(view.as_ref(), item_id)).unwrap();
    assert!(sees(&note));
    assert!(!sees(&other));
    assert!(sees(&task));
    assert!(!sees(&person), "a node of a type no grant names");
    let nothing = ItemId::try_from("item-nothing".to_owned()).unwrap();
    assert!(
        sees(&nothing),
        "an identifier that names nothing is answered as absent"
    );

    let gives = |index: usize| {
        let digest = common::mem::media_digest(index);
        wait(scope.sees_media(view.as_ref(), digest.as_str())).unwrap()
    };
    assert!(gives(0), "a media item under notes/");
    assert!(!gives(1), "only an item the reader cannot see holds them");
    assert!(!gives(2), "only a deleted item holds them");
    // A reader of the whole tenant, with no boundary anywhere, is not asked
    // which item holds the bytes: those only a deleted item held too.
    let tenant = ReadScope::initial(&owner, "default");
    for index in [1, 2] {
        let digest = common::mem::media_digest(index);
        assert!(
            wait(tenant.sees_media(view.as_ref(), digest.as_str())).unwrap(),
            "{index}"
        );
    }
}

/// A view over `inner` whose scan of the item family fails: a caller that
/// looks up who holds a digest reads the references, not every item.
struct NoItemScan(Box<dyn engram_data::ports::StateView>);

#[async_trait::async_trait]
impl engram_data::ports::StateView for NoItemScan {
    fn watermark(&self) -> engram_contract::Position {
        self.0.watermark()
    }

    async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, engram_data::ports::StateError> {
        self.0.get(key).await
    }

    async fn scan(
        &self,
        range: &engram_data::ports::KeyRange,
        direction: engram_data::ports::Direction,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, engram_data::ports::StateError> {
        let items = engram_data::keys::items();
        assert!(
            range.end <= items.start || range.start >= items.end,
            "the item family was scanned to find who holds a digest"
        );
        self.0.scan(range, direction, limit).await
    }
}

/// Who holds the bytes of a digest is read from the references to it, not
/// by scanning every item: the same answers as before, on a view where a
/// scan of the item family fails.
#[test]
fn a_digest_is_answered_from_the_references_to_it() {
    let rig = Rig::new();
    common::mem::applied(rig.media_write("notes/p.png", 0, None));
    common::mem::applied(rig.media_write("other/q.png", 1, None));
    common::mem::applied(rig.media_write("notes/r.png", 2, None));
    common::mem::applied(rig.delete("notes/r.png", None));
    let bare = rig.view();
    let view = NoItemScan(bare);
    let scope = ReadScope::initial(&notes_and_tasks(), "default");
    let gives = |index: usize| {
        let digest = common::mem::media_digest(index);
        wait(scope.sees_media(&view, digest.as_str())).unwrap()
    };
    assert!(gives(0), "a media item under notes/");
    assert!(!gives(1), "only an item the reader cannot see holds them");
    assert!(!gives(2), "only a deleted item holds them");
}

/// A reader of `notes/`, of `task` nodes and of `about` edges.
fn notes_tasks_and_about() -> Caller {
    let mut caller = notes_and_tasks();
    caller.initial.push(Grant {
        holder: Holder::Principal("bob".to_owned()),
        scope: Scope::Type {
            domain: "default".to_owned(),
            name: "about".to_owned(),
        },
        verb: Verb::Read,
    });
    caller
}

/// Two task nodes joined by an `about` and a `blocks` edge, a secret node,
/// and a text and a media item each under `notes/` and `other/`. Answers
/// the receipt of the text under `other/`.
fn tasks_secrets_and_items() -> (Rig, engram_contract::Receipt) {
    use common::graph::{accepted, declaration, edge, keyed, node, settle};

    let rig = Rig::new();
    for (name, payload) in [
        ("task", serde_json::json!({"form": "type", "kind": "node"})),
        (
            "secret",
            serde_json::json!({"form": "type", "kind": "node"}),
        ),
        (
            "about",
            serde_json::json!({"form": "type", "kind": "edge", "from": ["task"], "to": ["task"]}),
        ),
        (
            "blocks",
            serde_json::json!({"form": "type", "kind": "edge", "from": ["task"], "to": ["task"]}),
        ),
    ] {
        assert!(
            matches!(
                settle(&rig, vec![declaration(name, payload)]),
                Answer::Applied { .. }
            ),
            "{name} is declared"
        );
    }
    let empty = serde_json::json!([]);
    accepted(
        &rig,
        vec![
            node("task", "t1", empty.clone(), "n-t1"),
            node("task", "t2", empty.clone(), "n-t2"),
            node("secret", "s1", empty, "n-s1"),
            edge("about", keyed("task", "t1"), keyed("task", "t2"), "e-about"),
            edge(
                "blocks",
                keyed("task", "t2"),
                keyed("task", "t1"),
                "e-blocks",
            ),
        ],
    );
    let other = common::mem::applied(rig.write("other/a.md", "elsewhere", None));
    common::mem::applied(rig.write("notes/a.md", "a note", None));
    common::mem::applied(rig.media_write("notes/p.png", 0, None));
    common::mem::applied(rig.media_write("other/q.png", 1, None));

    (rig, other)
}

/// A read by identifier, a locate, a listing of one kind and a walk give a
/// narrow reader only what it reads: an item elsewhere is not there, an
/// edge of a type it does not read is not followed, and a walk from a node
/// it does not read finds nothing. Judging none of these, or judging an
/// edge by its type or its far end alone, turns this red.
#[test]
fn reads_by_identifier_by_kind_and_by_walk_give_a_narrow_reader_what_it_reads() {
    use engram_contract::{ByteRange, GraphWalkResult, ItemLocateResult, TextReadResult};
    use engram_data::place::item_locate;
    use engram_data::read::read_text;
    use engram_data::walk::{Walk, walk};

    let (rig, other) = tasks_secrets_and_items();
    let scope = ReadScope::initial(&notes_tasks_and_about(), "default");
    let view = rig.view();
    let source = Source {
        tenant: &common::mem::tenant(),
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: rig.keyring.as_ref(),
        scope: &scope,
    };

    let by_identifier = engram_data::Address::Item {
        item_id: other.item_id.clone(),
        version: None,
    };
    assert!(
        matches!(
            wait(read_text(&source, &by_identifier, None)).unwrap(),
            TextReadResult::NotFound { .. }
        ),
        "a text elsewhere, by identifier"
    );
    let located = wait(item_locate(
        &source,
        &other.item_id,
        &other.version,
        &ByteRange { start: 0, end: 3 },
        None,
        None,
    ))
    .unwrap();
    assert!(
        matches!(located, ItemLocateResult::NotFound { version: None, .. }),
        "a text elsewhere, located: {located:?}"
    );

    let ItemListResult::Served { items, total, .. } = wait(list_items(
        view.as_ref(),
        &scope,
        "",
        Some(ItemKind::Media),
        None,
        None,
        None,
    ))
    .unwrap() else {
        panic!("a listing is served");
    };
    let listed: Vec<String> = items.iter().map(|item| item.path.to_string()).collect();
    assert_eq!((listed, total), (vec!["notes/p.png".to_owned()], 1));

    let walked = |from: engram_contract::NodeRef| {
        wait(walk(
            view.as_ref(),
            &scope,
            Walk {
                from: &from,
                edge_types: &[],
                direction: None,
                depth: Some(3),
                limit: None,
            },
            None,
        ))
        .unwrap()
    };
    let by_id = |minted: &str| {
        engram_contract::NodeRef::ItemRef(engram_contract::ItemRef {
            id: common::mem::item_id(minted),
        })
    };
    let GraphWalkResult::Served { edges, .. } = walked(by_id("n-t1")) else {
        panic!("a walk from a task is served");
    };
    let followed: Vec<String> = edges.iter().map(|edge| edge.item_id.to_string()).collect();
    assert_eq!(followed, ["e-about"], "an edge of a type not read");
    assert!(
        matches!(walked(by_id("n-s1")), GraphWalkResult::NotFound { .. }),
        "a walk from a node of a type not read"
    );
}

/// What the keyword index hands back, in order: every text, whatever the
/// reader sees, so the review alone decides what is shown.
#[derive(Default)]
struct Candidates {
    mark: std::sync::Mutex<Option<engram_data::ports::IndexMark>>,
    given: std::sync::Mutex<Vec<engram_data::ports::Candidate>>,
}

#[async_trait::async_trait]
impl engram_data::ports::KeywordIndex for Candidates {
    fn analysis(&self) -> String {
        "fake".to_owned()
    }
    async fn mark(
        &self,
        _tenant: &engram_contract::TenantId,
    ) -> Result<Option<engram_data::ports::IndexMark>, engram_data::ports::IndexError> {
        Ok(self.mark.lock().unwrap().clone())
    }
    async fn apply(
        &self,
        _tenant: &engram_contract::TenantId,
        _ops: &[engram_data::ports::IndexOp],
        mark: &engram_data::ports::IndexMark,
    ) -> Result<(), engram_data::ports::IndexError> {
        *self.mark.lock().unwrap() = Some(mark.clone());
        Ok(())
    }
    async fn reset(
        &self,
        _tenant: &engram_contract::TenantId,
        fingerprint: &str,
    ) -> Result<(), engram_data::ports::IndexError> {
        *self.mark.lock().unwrap() = Some(engram_data::ports::IndexMark {
            watermark: engram_contract::Position::from(0u64),
            fingerprint: fingerprint.to_owned(),
            purged: engram_contract::Position::from(0u64),
        });
        Ok(())
    }
    async fn search(
        &self,
        _tenant: &engram_contract::TenantId,
        query: &engram_data::ports::KeywordQuery,
    ) -> Result<engram_data::ports::CandidatePage, engram_data::ports::IndexError> {
        let given = self.given.lock().unwrap();
        let from = usize::try_from(query.offset).unwrap().min(given.len());
        let to = from
            .saturating_add(usize::try_from(query.limit).unwrap())
            .min(given.len());
        Ok(engram_data::ports::CandidatePage {
            candidates: given[from..to].to_vec(),
            total: u64::try_from(given.len()).unwrap(),
        })
    }
    fn spans(&self, _query: &str, _passage: &str) -> Vec<(u64, u64)> {
        Vec::new()
    }
}

/// A keyword hit is shown only for a current text, at the version the
/// index matched, that the reader reads where the text is now; the pages
/// move past every candidate they looked at. Dropping the review, letting
/// a stale or a hidden candidate through on either side of a test, or a
/// cursor that does not move, turns this red.
#[test]
fn a_keyword_hit_is_a_current_text_the_reader_reads() {
    use engram_data::ports::Candidate;
    use engram_data::search::{KeywordRequest, search_keyword};
    use std::sync::Arc;

    let index = Arc::new(Candidates::default());
    let projector = Arc::new(engram_data::Projector::new(Arc::<Candidates>::clone(
        &index,
    )));
    let rig = Rig::indexed(Arc::clone(&projector));
    let shown = common::mem::applied(rig.write("notes/a.md", "tide one", None));
    let hidden = common::mem::applied(rig.write("other/a.md", "tide two", None));
    let stale = common::mem::applied(rig.write("notes/b.md", "tide three", None));
    common::mem::applied(rig.write("notes/b.md", "tide three again", Some(1)));
    let gone = common::mem::applied(rig.write("notes/c.md", "tide four", None));
    let deleted = common::mem::applied(rig.delete("notes/c.md", None));
    let media = common::mem::applied(rig.media_write("notes/p.png", 0, None));
    let also = common::mem::applied(rig.write("notes/d.md", "tide five", None));
    let candidate = |item_id: &ItemId, version: &engram_contract::Version| Candidate {
        item_id: item_id.clone(),
        version: version.clone(),
        start: 0,
        end: 3,
        score: 1.0,
    };
    *index.given.lock().unwrap() = vec![
        candidate(&shown.item_id, &shown.version),
        candidate(&hidden.item_id, &hidden.version),
        candidate(&stale.item_id, &stale.version),
        candidate(&gone.item_id, &deleted.version),
        candidate(&media.item_id, &media.version),
        candidate(&also.item_id, &also.version),
    ];

    let scope = ReadScope::initial(&notes_and_tasks(), "default");
    let view = rig.view();
    let (mut hits, mut cursor, mut pages) = (Vec::new(), None, 0);
    loop {
        pages += 1;
        assert!(pages <= 8, "the pages move on: {hits:?}");
        let query = KeywordRequest {
            text: "tide".to_owned(),
            all_terms: false,
            prefix: None,
            origin: None,
            cursor,
            limit: 1,
        };
        let SearchResult::Served {
            hits: page, next, ..
        } = wait(search_keyword(
            view.as_ref(),
            &scope,
            &projector,
            &common::mem::tenant(),
            &query,
            None,
        ))
        .unwrap()
        else {
            panic!("a keyword search is served");
        };
        hits.extend(page.iter().map(|hit| hit.path.to_string()));
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(hits, ["notes/a.md", "notes/d.md"]);
}

/// Taking a grant back is in the feed of whoever may share where it
/// reached, as the grant's deletion, after its creation. Leaving the
/// deletion out of the feed turns this red.
#[test]
fn a_revocation_is_in_the_feed_of_whoever_may_share_there() {
    use engram_contract::ChangeVerb;

    let rig = Rig::new();
    let owner = owner();
    let grant = Grant {
        holder: Holder::Principal("bob".to_owned()),
        scope: Scope::Prefix {
            domain: "default".to_owned(),
            prefix: "notes/".to_owned(),
        },
        verb: Verb::Read,
    };
    let given = Envelope {
        kind: "node_put".to_owned(),
        target: EnvelopeTarget::Key {
            node_type: GRANT_TYPE.to_owned(),
            key: grant_key(&grant),
            item_id: ItemId::try_from(rig.writer.mint_item_id()).unwrap(),
        },
        payload: grant_payload(&grant),
        based_on: None,
        attribution: attribution("owner", "tool:access_grant"),
    };
    let one = |envelope: Envelope| Batch {
        envelopes: vec![envelope],
    };
    let item_id = match wait(rig.writer.govern(None, &one(given), &owner)) {
        Answer::Applied { receipt, .. } => match receipt.settled.last() {
            Some(engram_data::record::RecordedSettled::Item { item_id, .. }) => item_id.clone(),
            other => panic!("a grant is an item: {other:?}"),
        },
        other => panic!("the owner gives any grant: {other:?}"),
    };
    let taken = Envelope {
        kind: "item_delete".to_owned(),
        target: EnvelopeTarget::Item { item_id },
        payload: serde_json::json!({"form": "delete"}),
        based_on: None,
        attribution: attribution("owner", "tool:access_grant"),
    };
    assert!(matches!(
        wait(rig.writer.govern(None, &one(taken), &owner)),
        Answer::Applied { .. }
    ));

    let scope = ReadScope::initial(&owner, "default");
    let view = rig.view();
    let source = Source {
        tenant: &common::mem::tenant(),
        view: view.as_ref(),
        log: rig.log.as_ref(),
        keyring: rig.keyring.as_ref(),
        scope: &scope,
    };
    let ChangesResult::Served { changes, .. } = wait(changes(
        &source,
        Asked {
            since: None,
            prefix: None,
            limit: Some(100),
        },
    ))
    .unwrap();
    let told: Vec<(ChangedKind, ChangeVerb)> = changes
        .iter()
        .map(|change| (change.kind, change.change))
        .collect();
    assert_eq!(
        told,
        [
            (ChangedKind::Grant, ChangeVerb::Created),
            (ChangedKind::Grant, ChangeVerb::Deleted)
        ]
    );
}
