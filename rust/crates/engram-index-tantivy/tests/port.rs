//! The Tantivy index takes the keyword role: it runs that role's conformance
//! suite, and two cases about its own directory: a corrupt one is a named
//! error rather than a panic, and one that refuses writes surfaces an error
//! the caller can report.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::os::unix::fs::PermissionsExt;

use engram_contract::{ItemId, Path, Position, TenantId, Version};
use engram_data::{IndexMark, IndexOp, KeywordIndex, PassageDoc};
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

/// An index in a directory of its own, for one conformance case.
fn fresh() -> (TantivyIndex, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    (TantivyIndex::new(directory.path()), directory)
}

engram_conformance::keyword_port!(tests; fresh());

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
