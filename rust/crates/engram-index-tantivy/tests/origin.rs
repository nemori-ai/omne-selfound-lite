//! Keyword index port conformance for the origin filter.
//!
//! Property guarded: P-8 (a search filtered by origin returns only that
//! origin, and `total` counts the same filter, so the three totals agree),
//! and the upgrade path: a directory built under the previous field table is
//! rebuilt by `reset` rather than failing on the field it lacks. Moving the
//! filter out of the index query, or letting a passage keep its old origin
//! when its item is replaced, turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::path::Path as FsPath;

use engram_contract::{ItemId, Origin, Path, Position, TenantId, Version};
use engram_data::{IndexMark, IndexOp, KeywordIndex, KeywordQuery, PassageDoc, Seen};
use engram_index_tantivy::TantivyIndex;

/// Run a future to its end on this thread. The tests stay synchronous; only
/// the ports are awaited.
fn wait<F: Future>(future: F) -> F::Output {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime builds");
    }
    RUNTIME.with(|runtime| runtime.block_on(future))
}

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn mark(watermark: u64) -> IndexMark {
    IndexMark {
        watermark: Position::from(watermark),
        fingerprint: "test".to_owned(),
        purged: Position::from(0u64),
    }
}

fn op(item: &str, text: &str, origin: Origin) -> IndexOp {
    IndexOp::ReplaceItem {
        item_id: ItemId::try_from(item).unwrap(),
        passages: vec![PassageDoc {
            domain: "default".to_owned(),
            path: Path::try_from(format!("notes/{item}.md")).unwrap(),
            version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
            start: 0,
            end: u64::try_from(text.len()).unwrap() - 1,
            text: text.to_owned(),
            origin,
            written_at: Position::from(1u64),
            effect_index: 0,
        }],
    }
}

fn query(text: &str, origin: Option<Origin>, limit: u64) -> KeywordQuery {
    KeywordQuery {
        domain: "default".to_owned(),
        text: text.to_owned(),
        all_terms: true,
        prefix: None,
        seen: Seen::Everything,
        origin,
        offset: 0,
        limit,
    }
}

fn totals(index: &TantivyIndex, text: &str, limit: u64) -> [u64; 3] {
    [None, Some(Origin::Original), Some(Origin::Derived)].map(|origin| {
        wait(index.search(&tenant(), &query(text, origin, limit)))
            .unwrap()
            .total
    })
}

fn ids(index: &TantivyIndex, text: &str, origin: Option<Origin>) -> Vec<String> {
    let mut found: Vec<String> = wait(index.search(&tenant(), &query(text, origin, 100)))
        .unwrap()
        .candidates
        .into_iter()
        .map(|candidate| String::from(candidate.item_id))
        .collect();
    found.sort();
    found
}

/// Three original and two derived passages share a word.
fn mixed(directory: &FsPath) -> TantivyIndex {
    let index = TantivyIndex::new(directory);
    let ops = [
        op("o1", "the harbor at dawn", Origin::Original),
        op("o2", "harbor lights", Origin::Original),
        op("o3", "a harbor wall", Origin::Original),
        op("d1", "summary of the harbor", Origin::Derived),
        op("d2", "harbor transcript", Origin::Derived),
        op("o4", "no match here", Origin::Original),
    ];
    wait(index.apply(&tenant(), &ops, &mark(6))).unwrap();
    index
}

/// A tenant directory holding the keyword index the third run's program
/// built, under the previous field table.
fn previous_table_index(directory: &FsPath) -> TantivyIndex {
    let old = FsPath::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/e2e/fixtures/third-slice-data/data/tenant-a/index/keyword");
    let target = directory.join("tenant-a/index/keyword");
    std::fs::create_dir_all(&target).unwrap();
    for entry in std::fs::read_dir(&old).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), target.join(entry.file_name())).unwrap();
    }
    TantivyIndex::new(directory)
}

#[test]
fn each_origin_returns_only_itself_and_the_totals_add_up() {
    let directory = tempfile::tempdir().unwrap();
    let index = mixed(directory.path());
    assert_eq!(totals(&index, "harbor", 100), [5, 3, 2]);
    assert_eq!(
        ids(&index, "harbor", Some(Origin::Original)),
        ["o1", "o2", "o3"]
    );
    assert_eq!(ids(&index, "harbor", Some(Origin::Derived)), ["d1", "d2"]);
}

#[test]
fn a_filtered_total_counts_every_match_not_just_the_page() {
    let directory = tempfile::tempdir().unwrap();
    let index = mixed(directory.path());
    assert_eq!(totals(&index, "harbor", 1), [5, 3, 2]);
    let page = wait(index.search(&tenant(), &query("harbor", Some(Origin::Derived), 1))).unwrap();
    assert_eq!((page.candidates.len(), page.total), (1, 2));
}

#[test]
fn a_replaced_item_moves_to_the_origin_of_its_new_passages() {
    let directory = tempfile::tempdir().unwrap();
    let index = mixed(directory.path());
    wait(index.apply(
        &tenant(),
        &[op("d1", "summary of the harbor", Origin::Original)],
        &mark(7),
    ))
    .unwrap();
    assert_eq!(totals(&index, "harbor", 100), [5, 4, 1]);
    assert_eq!(ids(&index, "harbor", Some(Origin::Derived)), ["d2"]);
}

#[test]
fn an_index_built_under_the_previous_field_table_is_rebuilt_by_reset() {
    let directory = tempfile::tempdir().unwrap();
    let index = previous_table_index(directory.path());
    let found = wait(index.mark(&tenant())).unwrap().unwrap();
    assert!(
        found.fingerprint.starts_with("passages-v1"),
        "{}",
        found.fingerprint
    );

    wait(index.reset(&tenant(), "passages-v2:test")).unwrap();
    assert_eq!(wait(index.mark(&tenant())).unwrap().unwrap().watermark.0, 0);
    wait(index.apply(
        &tenant(),
        &[op("d1", "harbor transcript", Origin::Derived)],
        &mark(1),
    ))
    .unwrap();
    assert_eq!(totals(&index, "harbor", 10), [1, 0, 1]);
}

#[test]
fn a_reset_before_any_other_use_starts_an_empty_index() {
    let directory = tempfile::tempdir().unwrap();
    let index = TantivyIndex::new(directory.path());
    wait(index.reset(&tenant(), "passages-v2:test")).unwrap();
    let found = wait(index.mark(&tenant())).unwrap().unwrap();
    assert_eq!(
        (found.watermark.0, found.fingerprint.as_str()),
        (0, "passages-v2:test")
    );
}

/// An index of the previous field table whose directory cannot be removed
/// is an error, never the old directory quietly reopened under the new
/// fingerprint.
#[test]
fn a_reset_that_cannot_remove_the_old_directory_is_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let index = previous_table_index(directory.path());
    let parent = directory.path().join("tenant-a/index");
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
    let outcome = wait(index.reset(&tenant(), "passages-v2:test"));
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(outcome.is_err(), "{outcome:?}");
}

/// The upgrade path, repeated: an index under the previous field table is
/// opened, then made again. Removing a directory that a dropped handle's
/// threads still write into fails now and then; this catches it.
#[test]
fn rebuilding_an_index_of_the_previous_field_table_succeeds_every_time() {
    let mut failures = Vec::new();
    for attempt in 0..100 {
        let directory = tempfile::tempdir().unwrap();
        let index = previous_table_index(directory.path());
        assert!(wait(index.mark(&tenant())).unwrap().is_some());
        if let Err(error) = wait(index.reset(&tenant(), "passages-v2:test")) {
            failures.push((attempt, format!("{error:?}")));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of 100 rebuilds failed: {:?}",
        failures.len(),
        &failures[..failures.len().min(3)]
    );
}

/// Startup asks for the mark (which opens the directory) and then resets it
/// when there is no usable mark. That sequence must succeed every time: a
/// failed reset leaves the process serving an empty index.
#[test]
fn opening_then_resetting_a_fresh_directory_succeeds_every_time() {
    let mut failures = Vec::new();
    for attempt in 0..200 {
        let directory = tempfile::tempdir().unwrap();
        let index = TantivyIndex::new(directory.path());
        assert!(wait(index.mark(&tenant())).unwrap().is_none());
        if let Err(error) = wait(index.reset(&tenant(), "passages-v2:test")) {
            failures.push((attempt, format!("{error:?}")));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of 200 resets failed: {:?}",
        failures.len(),
        &failures[..failures.len().min(3)]
    );
}
