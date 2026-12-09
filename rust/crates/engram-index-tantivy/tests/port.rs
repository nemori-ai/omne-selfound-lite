//! Keyword index port conformance.
//!
//! Every backend runs these: two tenants never see each other, a corrupt
//! directory is a named error rather than a panic, and a directory that
//! refuses writes surfaces an error the caller can report.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::os::unix::fs::PermissionsExt;

use engram_contract::{ItemId, Path, Position, TenantId, Version};
use engram_data::{IndexMark, IndexOp, KeywordIndex, KeywordQuery, PassageDoc};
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

fn tenant(name: &str) -> TenantId {
    TenantId::try_from(name).unwrap()
}

fn index_mark(watermark: u64) -> IndexMark {
    IndexMark {
        watermark: Position::from(watermark),
        fingerprint: "test".to_owned(),
    }
}

fn passage(path: &str, text: &str, start: u64, end: u64) -> PassageDoc {
    PassageDoc {
        path: Path::try_from(path).unwrap(),
        version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
        start,
        end,
        text: text.to_owned(),
        origin: engram_contract::Origin::Original,
    }
}

fn op(item: &str, path: &str, text: &str) -> IndexOp {
    IndexOp::ReplaceItem {
        item_id: ItemId::try_from(item).unwrap(),
        passages: vec![passage(
            path,
            text,
            0,
            u64::try_from(text.len()).unwrap() - 1,
        )],
    }
}

fn query(text: &str) -> KeywordQuery {
    KeywordQuery {
        text: text.to_owned(),
        all_terms: true,
        prefix: None,
        origin: None,
        offset: 0,
        limit: 10,
    }
}

#[test]
fn two_tenants_do_not_see_each_other() {
    let directory = tempfile::tempdir().unwrap();
    let index = TantivyIndex::new(directory.path());
    let a = tenant("tenant-a");
    let b = tenant("tenant-b");
    wait(index.apply(
        &a,
        &[op("i1", "a.md", "shared secret alpha")],
        &index_mark(1),
    ))
    .unwrap();
    wait(index.apply(&b, &[op("i2", "b.md", "other beta")], &index_mark(1))).unwrap();

    let found = wait(index.search(&a, &query("alpha"))).unwrap();
    assert_eq!(found.total, 1);
    assert_eq!(found.candidates[0].item_id.to_string(), "i1");
    assert_eq!(wait(index.search(&b, &query("alpha"))).unwrap().total, 0);
    assert_eq!(wait(index.mark(&a)).unwrap().unwrap().watermark.0, 1);
}

#[test]
fn a_corrupt_directory_is_a_named_error() {
    let directory = tempfile::tempdir().unwrap();
    let keywords = directory.path().join("tenant-a/index/keyword");
    std::fs::create_dir_all(&keywords).unwrap();
    std::fs::write(keywords.join("meta.json"), b"not a tantivy meta").unwrap();
    let index = TantivyIndex::new(directory.path());
    let result = wait(index.mark(&tenant("tenant-a")));
    assert!(
        matches!(result, Err(engram_data::IndexError::Corrupt(_))),
        "corrupt meta must be a named error, got {result:?}"
    );
}

#[test]
fn a_read_only_directory_is_an_error_not_a_panic() {
    let directory = tempfile::tempdir().unwrap();
    let keywords = directory.path().join("tenant-a/index/keyword");
    std::fs::create_dir_all(&keywords).unwrap();
    let mut permissions = std::fs::metadata(&keywords).unwrap().permissions();
    permissions.set_mode(0o555);
    std::fs::set_permissions(&keywords, permissions.clone()).unwrap();

    let index = TantivyIndex::new(directory.path());
    let result = wait(index.apply(
        &tenant("tenant-a"),
        &[op("i1", "a.md", "alpha")],
        &index_mark(1),
    ));
    // Restore before the tempdir drops, so cleanup can remove it.
    let mut restored = permissions;
    restored.set_mode(0o755);
    std::fs::set_permissions(&keywords, restored).unwrap();

    assert!(
        matches!(result, Err(engram_data::IndexError::Io(_))),
        "read-only must surface an error, got {result:?}"
    );
}

#[test]
fn replacing_an_item_drops_its_old_terms() {
    let directory = tempfile::tempdir().unwrap();
    let index = TantivyIndex::new(directory.path());
    let a = tenant("tenant-a");
    wait(index.apply(&a, &[op("i1", "a.md", "old alpha")], &index_mark(1))).unwrap();
    wait(index.apply(&a, &[op("i1", "a.md", "new beta")], &index_mark(2))).unwrap();
    assert_eq!(wait(index.search(&a, &query("alpha"))).unwrap().total, 0);
    assert_eq!(wait(index.search(&a, &query("beta"))).unwrap().total, 1);
    assert_eq!(wait(index.mark(&a)).unwrap().unwrap().watermark.0, 2);
}

#[test]
fn reset_leaves_an_empty_index_at_zero() {
    let directory = tempfile::tempdir().unwrap();
    let index = TantivyIndex::new(directory.path());
    let a = tenant("tenant-a");
    wait(index.apply(&a, &[op("i1", "a.md", "alpha")], &index_mark(1))).unwrap();
    wait(index.reset(&a, "other")).unwrap();
    assert_eq!(wait(index.search(&a, &query("alpha"))).unwrap().total, 0);
    let mark = wait(index.mark(&a)).unwrap().unwrap();
    assert_eq!(mark.watermark.0, 0);
    assert_eq!(mark.fingerprint, "other");
}

#[test]
fn a_query_without_terms_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let index = TantivyIndex::new(directory.path());
    let error = wait(index.search(&tenant("tenant-a"), &query("   "))).unwrap_err();
    assert!(matches!(error, engram_data::IndexError::NoTerms));
}

/// An empty passage list only drops: a deleted item leaves no passage behind,
/// the other items stay, and the mark still advances. Treating an empty list
/// as nothing to do turns this red.
#[test]
fn an_empty_passage_list_only_drops_the_item() {
    let directory = tempfile::tempdir().unwrap();
    let index = TantivyIndex::new(directory.path());
    let a = tenant("tenant-a");
    wait(index.apply(
        &a,
        &[
            op("i1", "a.md", "needle in the first"),
            op("i2", "b.md", "needle in the second"),
        ],
        &index_mark(2),
    ))
    .unwrap();
    assert_eq!(wait(index.search(&a, &query("needle"))).unwrap().total, 2);

    let drop_first = IndexOp::ReplaceItem {
        item_id: ItemId::try_from("i1").unwrap(),
        passages: Vec::new(),
    };
    wait(index.apply(&a, &[drop_first], &index_mark(3))).unwrap();

    let found = wait(index.search(&a, &query("needle"))).unwrap();
    assert_eq!(found.total, 1);
    assert_eq!(found.candidates[0].item_id.to_string(), "i2");
    assert_eq!(wait(index.search(&a, &query("first"))).unwrap().total, 0);
    assert_eq!(wait(index.mark(&a)).unwrap().unwrap().watermark.0, 3);
}
