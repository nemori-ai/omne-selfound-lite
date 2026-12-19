//! The self-description, cell by cell of totalization table seven.
//!
//! Guards F-2 (what `describe` says is what happens: the keyword state is the
//! answer `project::readiness` gives a keyword search, and the tool list is
//! the one the face hands in) and F-7 (it speaks only of its own source).
//! A keyword judgment written a second time inside `describe`, a tool list of
//! its own, or a position read from anywhere but the source turns these red.
//!
//! The keyword index is a fake for the reason the projector tests give: a
//! real backend cannot be made to fail on demand.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use std::sync::{Arc, Mutex};

use common::mem::{MemLog, Rig, applied, tenant, wait};
use engram_contract::{
    AccessPath, AccessPathName, AccessPathStatus, CallerInfo, CallerVerb, CopyStatusRole,
    DescribeResult, ErasureInfo, KeyStatus, Position, ServiceInfo, ServiceLimits, TenantId,
    ToolSummary,
};
use engram_data::ReadError;
use engram_data::composition::{Composition, Plan, validate};
use engram_data::describe::{TOOLS_NOTE, Wiring, describe};
use engram_data::ports::{
    CandidatePage, IndexError, IndexMark, IndexOp, KeywordIndex, KeywordQuery, StateStore, Write,
};
use engram_data::project::{Projector, Readiness, readiness};

const CONTENT: &str = "http://127.0.0.1:9";

#[derive(Default)]
struct FakeIndex {
    mark: Mutex<Option<IndexMark>>,
    failing: Mutex<bool>,
    /// How many applies took effect.
    applied: Mutex<u64>,
}

impl FakeIndex {
    fn caught_up_to(&self, watermark: u64) {
        // This fake clears its own files of every erasure it indexes, so
        // its purge stands where its watermark does.
        *self.mark.lock().unwrap() = Some(IndexMark {
            watermark: Position::from(watermark),
            fingerprint: "passages-v2:fake".to_owned(),
            purged: Position::from(watermark),
        });
    }
}

#[async_trait::async_trait]
impl KeywordIndex for FakeIndex {
    fn analysis(&self) -> String {
        "fake".to_owned()
    }
    async fn mark(&self, _tenant: &TenantId) -> Result<Option<IndexMark>, IndexError> {
        Ok(self.mark.lock().unwrap().clone())
    }
    async fn apply(
        &self,
        _tenant: &TenantId,
        _ops: &[IndexOp],
        mark: &IndexMark,
    ) -> Result<(), IndexError> {
        if *self.failing.lock().unwrap() {
            return Err(IndexError::Io("injected".to_owned()));
        }
        *self.mark.lock().unwrap() = Some(mark.clone());
        *self.applied.lock().unwrap() += 1;
        Ok(())
    }
    async fn reset(&self, _tenant: &TenantId, fingerprint: &str) -> Result<(), IndexError> {
        *self.mark.lock().unwrap() = Some(IndexMark {
            watermark: Position::from(0u64),
            fingerprint: fingerprint.to_owned(),
            purged: Position::from(0u64),
        });
        Ok(())
    }
    async fn search(
        &self,
        _tenant: &TenantId,
        _query: &KeywordQuery,
    ) -> Result<CandidatePage, IndexError> {
        Ok(CandidatePage {
            candidates: Vec::new(),
            total: 0,
        })
    }
    fn spans(&self, _query: &str, _passage: &str) -> Vec<(u64, u64)> {
        Vec::new()
    }
}

fn service() -> ServiceInfo {
    ServiceInfo {
        name: "engram".to_owned(),
        version: "0.0.0-test".to_owned(),
        contract: "engram/v1".to_owned(),
    }
}

fn limits() -> ServiceLimits {
    ServiceLimits {
        text_body_bytes: 11,
        media_bytes: 22,
        media_put_bytes: Some(23),
        part_bytes: std::num::NonZeroU64::new(24),
        upload_seconds: Some(25),
        range_bytes: 33,
        sources_per_item: 44,
        list_limit: 55,
        search_limit: 66,
        group_batches: std::num::NonZeroU64::new(77).unwrap(),
        graph_elements: std::num::NonZeroU64::new(81).unwrap(),
        node_key_bytes: std::num::NonZeroU64::new(82).unwrap(),
        type_fields: std::num::NonZeroU64::new(83).unwrap(),
        walk_depth: std::num::NonZeroU64::new(84).unwrap(),
        walk_edges: std::num::NonZeroU64::new(85).unwrap(),
        version_records: std::num::NonZeroU64::new(86).unwrap(),
        edit_window: std::num::NonZeroU64::new(87).unwrap(),
        edits_per_call: std::num::NonZeroU64::new(88).unwrap(),
        changes_limit: std::num::NonZeroU64::new(89).unwrap(),
        changes_wait_ms: 90,
        locate_versions: std::num::NonZeroU64::new(91).unwrap(),
    }
}

/// What a composition under test has beyond a log and a state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Parts {
    /// Content, and the keyword side-band.
    All,
    /// Neither content nor a side-band.
    Bare,
}

/// The plan a process with these parts was assembled from: the minimal
/// composition with or without its content role and keyword side-band.
fn plan_of(parts: Parts) -> Plan {
    let mut composition = Composition::minimal();
    if parts != Parts::Bare {
        composition = composition.with_keyword_index();
    }
    if parts == Parts::Bare {
        composition.roles.content.clear();
    }
    let adapters = [
        engram_store_fs::DECLARATION,
        engram_store_sqlite::DECLARATION,
        engram_index_tantivy::DECLARATION,
    ];
    validate(&composition, &adapters).unwrap()
}

fn caller() -> CallerInfo {
    CallerInfo {
        tenant: tenant(),
        subject: "agent-a".to_owned(),
        verbs: vec![CallerVerb::Read],
        kind: None,
        groups: Vec::new(),
        on_behalf_of: None,
        reads: Vec::new(),
    }
}

fn tools() -> Vec<ToolSummary> {
    ["text_write", "describe"]
        .into_iter()
        .map(|name| ToolSummary {
            name: name.to_owned(),
            summary: format!("what {name} does."),
        })
        .collect()
}

/// A store with `writes` committed texts.
fn rig(writes: usize) -> Rig {
    let rig = Rig::new();
    for n in 0..writes {
        applied(rig.write(&format!("notes/{n}.md"), "alpha beta", None));
    }
    rig
}

fn ask(
    rig: &Rig,
    keyword: Option<&Projector>,
    content_base: Option<&str>,
    at_least: Option<&Position>,
) -> Result<DescribeResult, ReadError> {
    let reader = rig.reader();
    let source = reader.source();
    let plan = plan_of(Parts::All);
    said_on(
        &source,
        &plan,
        keyword,
        content_base,
        Standing::Writer,
        at_least,
    )
}

/// Whether the describing process holds the tenant's lease.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    Writer,
    NotWriter,
}

/// The description of a process assembled from `plan`.
fn said_on(
    source: &engram_data::Source<'_>,
    plan: &Plan,
    keyword: Option<&Projector>,
    content_base: Option<&str>,
    standing: Standing,
    at_least: Option<&Position>,
) -> Result<DescribeResult, ReadError> {
    let service = service();
    let limits = limits();
    let keys = KeyStatus {
        master: "mk-test".to_owned(),
        rotated_unix: Some(1_700_000_000),
        period_days: std::num::NonZeroU64::new(30).expect("thirty is not zero"),
        rotation_due: false,
        not_permanent_erasures: 0,
    };
    // This log keeps no copy of the texts, so describe reports none.
    let log = MemLog::default();
    let wiring = Wiring {
        service: &service,
        limits: &limits,
        plan,
        keyword,
        log: &log,
        keys: &keys,
        content_base,
        writer: standing == Standing::Writer,
    };
    wait(describe(source, &caller(), &wiring, &tools(), at_least))
}

fn paths(result: DescribeResult) -> Vec<AccessPath> {
    match result {
        DescribeResult::Served { access_paths, .. } => access_paths,
        other @ DescribeResult::NotCaughtUp { .. } => panic!("expected served, got {other:?}"),
    }
}

fn path_of(result: DescribeResult, name: AccessPathName) -> AccessPath {
    paths(result)
        .into_iter()
        .find(|path| path.name == name)
        .unwrap()
}

fn keyword_of(rig: &Rig, projector: &Projector) -> AccessPath {
    path_of(
        ask(rig, Some(projector), Some(CONTENT), None).unwrap(),
        AccessPathName::KeywordSearch,
    )
}

/// Three failed advances in a row: the projector's degraded line.
fn strike(projector: &Projector, index: &FakeIndex, log: &MemLog, times: usize) {
    *index.failing.lock().unwrap() = true;
    let head = Position::from(u64::try_from(log.len()).unwrap());
    for _ in 0..times {
        assert!(
            wait(projector.after_commit(&tenant(), log, &log.keyring(), &head)).is_some(),
            "a failed advance is a warning"
        );
    }
    *index.failing.lock().unwrap() = false;
}

// --- the shape: fifteen paths, and what is handed in comes back unchanged ----

#[test]
fn the_fifteen_access_paths_come_in_the_contract_order() {
    let names: Vec<_> = paths(ask(&rig(0), None, Some(CONTENT), None).unwrap())
        .into_iter()
        .map(|path| path.name)
        .collect();
    assert_eq!(
        names,
        [
            AccessPathName::ByPath,
            AccessPathName::ByVersion,
            AccessPathName::History,
            AccessPathName::ByPrefix,
            AccessPathName::LiteralSearch,
            AccessPathName::KeywordSearch,
            AccessPathName::SemanticSearch,
            AccessPathName::Lineage,
            AccessPathName::MediaRange,
            AccessPathName::ByKey,
            AccessPathName::ByType,
            AccessPathName::Adjacency,
            AccessPathName::Types,
            AccessPathName::Changes,
            AccessPathName::RangeLocation,
            AccessPathName::Grants,
            AccessPathName::Domains,
            AccessPathName::Model,
        ]
    );
}

#[test]
fn the_caller_tools_limits_and_service_are_the_ones_handed_in() {
    let store = rig(2);
    let DescribeResult::Served {
        service: got_service,
        caller: got_caller,
        position,
        tools: got_tools,
        tools_note,
        limits: got_limits,
        ..
    } = ask(&store, None, Some(CONTENT), None).unwrap()
    else {
        panic!("expected served");
    };
    assert_eq!(
        serde_json::to_value(got_service).unwrap(),
        serde_json::to_value(service()).unwrap()
    );
    assert_eq!(
        serde_json::to_value(got_caller).unwrap(),
        serde_json::to_value(caller()).unwrap()
    );
    assert_eq!(
        serde_json::to_value(got_tools).unwrap(),
        serde_json::to_value(tools()).unwrap()
    );
    assert_eq!(
        serde_json::to_value(got_limits).unwrap(),
        serde_json::to_value(limits()).unwrap()
    );
    assert_eq!(position.0, 2, "the position is the source's own watermark");
    assert_eq!(tools_note, TOOLS_NOTE, "the note is a constant");
}

// --- table seven: the reads of committed state ----------------------------

#[test]
fn the_reads_of_committed_state_are_ready_on_an_empty_and_a_written_store() {
    let always = [
        AccessPathName::ByPath,
        AccessPathName::ByVersion,
        AccessPathName::History,
        AccessPathName::ByPrefix,
        AccessPathName::LiteralSearch,
        AccessPathName::Lineage,
    ];
    for writes in [0, 3] {
        for path in paths(ask(&rig(writes), None, None, None).unwrap()) {
            if always.contains(&path.name) {
                assert_eq!(
                    path.status,
                    AccessPathStatus::Ready,
                    "{:?} after {writes}",
                    path.name
                );
                assert!(path.watermark.is_none() && path.head.is_none() && path.note.is_none());
            }
        }
    }
}

#[test]
fn media_range_is_ready_exactly_when_a_content_endpoint_is_served() {
    let store = rig(1);
    let served = path_of(
        ask(&store, None, Some(CONTENT), None).unwrap(),
        AccessPathName::MediaRange,
    );
    assert_eq!(served.status, AccessPathStatus::Ready);
    let absent = path_of(
        ask(&store, None, None, None).unwrap(),
        AccessPathName::MediaRange,
    );
    assert_eq!(absent.status, AccessPathStatus::Unsupported);
    assert!(absent.note.is_some(), "an unsupported path says why");
}

#[test]
fn semantic_search_is_unsupported() {
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    for keyword in [None, Some(&projector)] {
        let path = path_of(
            ask(&rig(1), keyword, Some(CONTENT), None).unwrap(),
            AccessPathName::SemanticSearch,
        );
        assert_eq!(path.status, AccessPathStatus::Unsupported);
        assert!(path.note.is_some());
    }
}

// --- table seven: keyword search -------------------------------------------

#[test]
fn keyword_search_without_an_index_is_unsupported() {
    let path = path_of(
        ask(&rig(1), None, Some(CONTENT), None).unwrap(),
        AccessPathName::KeywordSearch,
    );
    assert_eq!(path.status, AccessPathStatus::Unsupported);
    assert!(
        path.note.as_deref().unwrap().contains("literal"),
        "it points at what works"
    );
}

#[test]
fn keyword_search_caught_up_to_the_head_is_ready() {
    let store = rig(2);
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    index.caught_up_to(2);
    let path = keyword_of(&store, &projector);
    assert_eq!(path.status, AccessPathStatus::Ready);
    assert!(path.watermark.is_none() && path.head.is_none());
}

#[test]
fn keyword_search_behind_the_head_is_stale_with_its_watermark_and_the_head() {
    let store = rig(3);
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    index.caught_up_to(1);
    let path = keyword_of(&store, &projector);
    assert_eq!(path.status, AccessPathStatus::Stale);
    assert_eq!(path.watermark.map(|p| p.0), Some(1));
    assert_eq!(path.head.map(|p| p.0), Some(3));

    // An index with no mark yet has caught up to nothing.
    let fresh = Projector::new(Arc::new(FakeIndex::default()));
    let path = keyword_of(&store, &fresh);
    assert_eq!(path.status, AccessPathStatus::Stale);
    assert_eq!(path.watermark.map(|p| p.0), Some(0));
}

#[test]
fn keyword_search_with_a_standing_strike_is_stale_below_the_line() {
    let store = rig(1);
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    // Two failed advances, then the index catches up by other means: the
    // strikes still stand, so a search would be told stale.
    strike(&projector, &index, &store.log, 2);
    index.caught_up_to(1);
    assert_eq!(
        keyword_of(&store, &projector).status,
        AccessPathStatus::Stale
    );
}

#[test]
fn keyword_search_past_the_failure_line_is_degraded() {
    let store = rig(1);
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    strike(&projector, &index, &store.log, 3);
    let path = keyword_of(&store, &projector);
    assert_eq!(path.status, AccessPathStatus::Degraded);
    assert!(path.note.is_some(), "a degraded path says why");
}

#[test]
fn the_keyword_status_is_the_answer_readiness_gives_a_search() {
    let store = rig(2);
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let mut seen = Vec::new();
    let mut check = |label: &str| {
        let decided = wait(readiness(&projector, &store.view().watermark(), &tenant()));
        let expected = match decided {
            Ok(Readiness::Ready) => AccessPathStatus::Ready,
            Ok(Readiness::Stale) => AccessPathStatus::Stale,
            Err(_) => AccessPathStatus::Degraded,
        };
        let said = keyword_of(&store, &projector).status;
        assert_eq!(said, expected, "{label}");
        seen.push(said);
    };
    check("no mark");
    index.caught_up_to(2);
    check("caught up");
    index.caught_up_to(1);
    check("behind");
    strike(&projector, &index, &store.log, 3);
    check("degraded");
    seen.sort_by_key(ToString::to_string);
    seen.dedup();
    assert_eq!(
        seen.len(),
        3,
        "every answer readiness can give was met: {seen:?}"
    );
}

// --- the position gate -------------------------------------------------------

#[test]
fn a_view_not_reached_yet_is_not_caught_up() {
    let store = rig(2);
    match ask(&store, None, Some(CONTENT), Some(&Position::from(5u64))).unwrap() {
        DescribeResult::NotCaughtUp {
            requested,
            watermark,
        } => {
            assert_eq!((requested.0, watermark.0), (5, 2));
        }
        other @ DescribeResult::Served { .. } => panic!("expected not_caught_up, got {other:?}"),
    }
    assert!(matches!(
        ask(&store, None, Some(CONTENT), Some(&Position::from(2u64))).unwrap(),
        DescribeResult::Served { .. }
    ));
}

/// The writer advances the keyword side-band once per group, to the group's
/// last position, after the group is durable. An index that does not
/// advance does not undo the group: every receipt of it carries the warning
/// and the records stay. Leaving the side-band out of the commit, or
/// advancing it once per batch, turns this red.
#[test]
fn the_writer_advances_the_side_band_once_per_group() {
    let index = Arc::new(FakeIndex::default());
    let rig = Rig::indexed(Arc::new(Projector::new(Arc::<FakeIndex>::clone(&index))));
    let group = |names: [&str; 3]| {
        rig.together(
            names
                .iter()
                .map(|name| (None, rig.text(name, "body", None)))
                .collect(),
        )
    };
    let warnings = |answers: &[engram_contract::SubmitResult]| -> Vec<Vec<String>> {
        answers
            .iter()
            .map(|answer| match answer {
                engram_contract::SubmitResult::Applied { receipt } => receipt
                    .warnings
                    .iter()
                    .map(|warning| warning.code.to_string())
                    .collect(),
                other => panic!("expected applied, got {other:?}"),
            })
            .collect()
    };

    let landed = group(["a.md", "b.md", "c.md"]);
    assert_eq!(warnings(&landed), vec![Vec::<String>::new(); 3]);
    assert_eq!(
        *index.applied.lock().unwrap(),
        1,
        "one advance for the group"
    );
    let mark = index.mark.lock().unwrap().clone().unwrap();
    assert_eq!(mark.watermark.0, 3, "through the group's last position");

    *index.failing.lock().unwrap() = true;
    let behind = group(["d.md", "e.md", "f.md"]);
    assert_eq!(
        warnings(&behind),
        vec![vec!["index_behind".to_owned()]; 3],
        "the group stands and says the index is behind"
    );
    assert_eq!(rig.log.len(), 6);
    assert_eq!(rig.view().watermark().0, 6);
}

// --- who serves what -----------------------------------------------------------

/// Who serves each path under the composition the next test gives: the
/// state backend `now`, the log backend `ledger`, the content backend
/// `bytes`, the first keyword backend `words`, and nobody.
const SERVED_BY: [(AccessPathName, Option<&str>); 18] = [
    (AccessPathName::ByPath, Some("now")),
    (AccessPathName::ByVersion, Some("ledger")),
    (AccessPathName::History, Some("now")),
    (AccessPathName::ByPrefix, Some("now")),
    (AccessPathName::LiteralSearch, Some("now")),
    (AccessPathName::KeywordSearch, Some("words")),
    (AccessPathName::SemanticSearch, None),
    (AccessPathName::Lineage, Some("now")),
    (AccessPathName::MediaRange, Some("bytes")),
    // The reads of structure are served from current state.
    (AccessPathName::ByKey, Some("now")),
    (AccessPathName::ByType, Some("now")),
    (AccessPathName::Adjacency, Some("now")),
    (AccessPathName::Types, Some("now")),
    (AccessPathName::Changes, Some("ledger")),
    (AccessPathName::RangeLocation, Some("now")),
    // The grants in force are kept in current state.
    (AccessPathName::Grants, Some("now")),
    // So are the domains and the definition each one has.
    (AccessPathName::Domains, Some("now")),
    (AccessPathName::Model, Some("now")),
];

/// Each access path names the backend of the plan that serves it: the state
/// for what is read from current state, the log for past versions, the
/// content role for media, the keyword provider for keyword search; a path
/// nothing serves names nobody. The composition is given role by role, and
/// the description says whether this process is the tenant's writer. A
/// description that works its providers out for itself, apart from the
/// plan, turns this red.
#[test]
fn every_path_names_the_backend_of_the_plan_that_serves_it() {
    let composition: Composition = serde_json::from_str(
        r#"{
            "backends": [
                {"name": "ledger", "kind": "sqlite"},
                {"name": "now", "kind": "file"},
                {"name": "bytes", "kind": "file"},
                {"name": "spare-words", "kind": "tantivy"},
                {"name": "words", "kind": "tantivy"}
            ],
            "roles": {
                "log": ["ledger"], "state": ["now"], "content": ["bytes"],
                "sideband": ["words", "spare-words"], "keys": ["ledger"]
            }
        }"#,
    )
    .unwrap();
    let adapters = [
        engram_store_fs::DECLARATION,
        engram_store_sqlite::DECLARATION,
        engram_index_tantivy::DECLARATION,
    ];
    let plan = validate(&composition, &adapters).unwrap();
    let store = rig(1);
    let index = Arc::new(FakeIndex::default());
    index.caught_up_to(1);
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let reader = store.reader();

    let DescribeResult::Served {
        access_paths,
        composition,
        writer,
        ..
    } = said_on(
        &reader.source(),
        &plan,
        Some(&projector),
        Some(CONTENT),
        Standing::Writer,
        None,
    )
    .unwrap()
    else {
        panic!("expected served");
    };
    let providers: Vec<(AccessPathName, Option<&str>)> = access_paths
        .iter()
        .map(|path| (path.name, path.provider.as_deref()))
        .collect();
    assert_eq!(providers, SERVED_BY);
    let named =
        |backend: &engram_contract::BackendInfo| (backend.name.clone(), backend.kind.clone());
    assert_eq!(
        named(&composition.log),
        ("ledger".to_owned(), "sqlite".to_owned())
    );
    assert_eq!(
        named(&composition.state),
        ("now".to_owned(), "file".to_owned())
    );
    assert_eq!(
        composition.content.as_ref().map(named),
        Some(("bytes".to_owned(), "file".to_owned()))
    );
    assert_eq!(
        composition.sidebands.iter().map(named).collect::<Vec<_>>(),
        [
            ("words".to_owned(), "tantivy".to_owned()),
            ("spare-words".to_owned(), "tantivy".to_owned())
        ]
    );
    assert_eq!(
        named(&composition.keys),
        ("ledger".to_owned(), "sqlite".to_owned()),
        "the description says who keeps the keys"
    );
    assert!(writer);

    // The same store, described by a process that is not the writer.
    let DescribeResult::Served { writer, .. } = said_on(
        &reader.source(),
        &plan,
        Some(&projector),
        Some(CONTENT),
        Standing::NotWriter,
        None,
    )
    .unwrap() else {
        panic!("expected served");
    };
    assert!(!writer);
}

/// A plan without a content role, or without a keyword provider, says so:
/// the path is unsupported, names nobody, and the composition leaves the
/// role out. A content endpoint that happens to be up does not make media
/// readable when no backend holds the bytes.
#[test]
fn a_role_the_plan_leaves_out_serves_nothing() {
    let store = rig(1);
    let reader = store.reader();
    let plan = plan_of(Parts::Bare);
    let DescribeResult::Served {
        access_paths,
        composition,
        ..
    } = said_on(
        &reader.source(),
        &plan,
        None,
        Some(CONTENT),
        Standing::Writer,
        None,
    )
    .unwrap()
    else {
        panic!("expected served");
    };
    for name in [AccessPathName::MediaRange, AccessPathName::KeywordSearch] {
        let path = access_paths.iter().find(|path| path.name == name).unwrap();
        assert_eq!(path.status, AccessPathStatus::Unsupported, "{name:?}");
        assert_eq!(path.provider, None, "{name:?}");
        assert!(path.note.is_some(), "{name:?} says why");
    }
    assert!(composition.content.is_none());
    assert!(composition.sidebands.is_empty());
    assert_eq!(composition.log.name, "files");
}

/// The limits are the ones handed in, the new one among them.
#[test]
fn the_group_limit_is_reported() {
    let DescribeResult::Served { limits, .. } = ask(&rig(0), None, Some(CONTENT), None).unwrap()
    else {
        panic!("expected served");
    };
    assert_eq!(limits.group_batches.get(), 77);
}

/// Where erasure stands, as the description serves it.
fn erasure_of(store: &Rig, keyword: Option<&Projector>) -> ErasureInfo {
    let reader = store.reader();
    let plan = plan_of(Parts::All);
    let result = said_on(
        &reader.source(),
        &plan,
        keyword,
        Some(CONTENT),
        Standing::Writer,
        None,
    )
    .unwrap();
    let DescribeResult::Served { erasure, .. } = result else {
        panic!("expected served");
    };
    erasure
}

/// A copy behind the last erasure is not done; one that reached it is. The
/// position comes from current state, the one place the fold writes it.
#[test]
fn a_copy_behind_the_last_erasure_is_not_done_until_it_reaches_it() {
    let store = rig(2);
    wait(store.states.apply(
        &tenant(),
        Position::from(3u64),
        Position::from(5u64),
        &[Write::Put(
            engram_data::keys::last_erasure(),
            serde_json::to_vec(&Position::from(5u64)).unwrap(),
        )],
    ))
    .unwrap();
    let index = Arc::new(FakeIndex::default());
    let projector = Projector::new(Arc::<FakeIndex>::clone(&index));
    let copy = |described: &ErasureInfo, role: CopyStatusRole| {
        described
            .copies
            .iter()
            .find(|copy| copy.role == role)
            .cloned()
            .expect("every copy the plan has is reported")
    };

    index.caught_up_to(3);
    let behind = erasure_of(&store, Some(&projector));
    assert_eq!(behind.last.as_ref().map(|at| at.0), Some(5));
    assert!(copy(&behind, CopyStatusRole::State).done);
    assert!(!copy(&behind, CopyStatusRole::Sideband).done);
    assert!(copy(&behind, CopyStatusRole::Content).done);

    index.caught_up_to(5);
    let reached = erasure_of(&store, Some(&projector));
    assert!(copy(&reached, CopyStatusRole::Sideband).done);
}

fn earliest_of(result: DescribeResult) -> Position {
    match result {
        DescribeResult::Served { earliest, .. } => earliest,
        other @ DescribeResult::NotCaughtUp { .. } => panic!("expected served, got {other:?}"),
    }
}

/// Before any reclaim history is read from the first position; after one,
/// from the position after the last one its baseline replaced, as the state
/// keeps it. A description that reads it from anywhere else, or adds one to
/// the wrong side, turns this red.
#[test]
fn the_earliest_readable_position_is_one_until_a_reclaim_and_after_its_reach_then() {
    let store = rig(2);
    assert_eq!(
        earliest_of(ask(&store, None, Some(CONTENT), None).unwrap()).0,
        1
    );
    store.states.insert(
        engram_data::keys::earliest(),
        serde_json::to_vec(&Position::from(7)).unwrap(),
    );
    assert_eq!(
        earliest_of(ask(&store, None, Some(CONTENT), None).unwrap()).0,
        8
    );
}
