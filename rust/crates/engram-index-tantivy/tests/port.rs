//! The Tantivy index takes the keyword role: it runs that role's conformance
//! suite, and three cases about its own directory: a corrupt one is a named
//! error rather than a panic, one that refuses writes surfaces an error the
//! caller can report, and one that two processes have open is changed by
//! whichever of them is the writer and read by both.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::os::unix::fs::PermissionsExt;

use engram_contract::{ItemId, Path, Position, TenantId, Version};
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

fn tenant(name: &str) -> TenantId {
    TenantId::try_from(name).unwrap()
}

fn index_mark(watermark: u64) -> IndexMark {
    IndexMark {
        watermark: Position::from(watermark),
        fingerprint: "test".to_owned(),
        purged: Position::from(0u64),
    }
}

fn passage(path: &str, text: &str, start: u64, end: u64) -> PassageDoc {
    PassageDoc {
        domain: "default".to_owned(),
        path: Path::try_from(path).unwrap(),
        version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
        start,
        end,
        text: text.to_owned(),
        origin: engram_contract::Origin::Original,
        written_at: Position::from(1u64),
        effect_index: 0,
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

/// How many passages match `word`, as this handle sees the index.
fn matches(index: &TantivyIndex, word: &str) -> u64 {
    let query = KeywordQuery {
        domain: "default".to_owned(),
        text: word.to_owned(),
        all_terms: true,
        prefix: None,
        seen: Seen::Everything,
        origin: None,
        offset: 0,
        limit: 10,
    };
    wait(index.search(&tenant("tenant-a"), &query))
        .unwrap()
        .total
}

/// Two handles on one directory, as two processes have. Either changes the
/// index when it is the one to do so: the directory's writer lock is not
/// kept between changes, so the handle that changed it last does not stand
/// in the other's way. And each sees what the other committed, at its next
/// search and in the mark. Keeping the writer for the life of a handle, or
/// searching the commit a handle loaded when it was opened, turns this red.
#[test]
fn two_handles_on_one_directory_take_turns_and_see_each_other() {
    let directory = tempfile::tempdir().unwrap();
    let tenant = tenant("tenant-a");
    let first = TantivyIndex::new(directory.path());
    let second = TantivyIndex::new(directory.path());

    wait(first.apply(&tenant, &[op("i1", "a.md", "alpha")], &index_mark(1))).unwrap();
    assert_eq!(matches(&first, "alpha"), 1);
    assert_eq!(
        matches(&second, "alpha"),
        1,
        "the second opens what is there"
    );

    // The first changes the index after the second has loaded it.
    wait(first.apply(&tenant, &[op("i2", "b.md", "bravo")], &index_mark(2))).unwrap();
    assert_eq!(
        matches(&second, "bravo"),
        1,
        "a search loads the new commit"
    );
    assert_eq!(wait(second.mark(&tenant)).unwrap().unwrap().watermark.0, 2);

    // The second becomes the one that changes it, with the first still open.
    wait(second.apply(&tenant, &[op("i3", "c.md", "charlie")], &index_mark(3))).unwrap();
    wait(second.apply(&tenant, &[op("i1", "a.md", "delta")], &index_mark(4))).unwrap();
    assert_eq!(matches(&first, "charlie"), 1);
    assert_eq!(matches(&first, "alpha"), 0, "the replaced passage is gone");
    assert_eq!(matches(&first, "delta"), 1);
    assert_eq!(wait(first.mark(&tenant)).unwrap().unwrap().watermark.0, 4);

    // And back again.
    wait(first.apply(&tenant, &[op("i4", "d.md", "echo")], &index_mark(5))).unwrap();
    assert_eq!(matches(&second, "echo"), 1);
}

/// Commits do not pile segments up: a writer is opened for each change and
/// let go after it, and the merges its commit started are finished first.
/// Dropping the writer with its merges unfinished turns this red.
#[test]
fn many_small_changes_do_not_leave_a_segment_each() {
    let directory = tempfile::tempdir().unwrap();
    let tenant = tenant("tenant-a");
    let index = TantivyIndex::new(directory.path());
    for number in 1..=40_u64 {
        let item = format!("i{number}");
        let path = format!("{number}.md");
        wait(index.apply(&tenant, &[op(&item, &path, "alpha")], &index_mark(number))).unwrap();
    }
    assert_eq!(matches(&index, "alpha"), 40);
    let segments = std::fs::read_dir(directory.path().join("tenant-a/index/keyword"))
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|extension| extension == "idx")
        })
        .count();
    assert!(segments <= 12, "40 commits left {segments} segments");
}

/// The spans of a hit are where the query's terms stand in the passage, as
/// closed byte ranges, each once and in order. A term that is not in the
/// query marks nothing.
#[test]
fn spans_are_the_closed_byte_ranges_of_the_querys_terms() {
    let directory = tempfile::tempdir().unwrap();
    let index = TantivyIndex::new(directory.path());
    let passage = "alpha beta alpha";
    assert_eq!(index.spans("alpha", passage), [(0, 4), (11, 15)]);
    assert_eq!(index.spans("beta", passage), [(6, 9)]);
    assert_eq!(
        index.spans("beta alpha", passage),
        [(0, 4), (6, 9), (11, 15)]
    );
    assert_eq!(index.spans("gamma", passage), Vec::<(u64, u64)>::new());
}

/// Where a string is under `root`, as the files that hold it.
fn found_under(root: &std::path::Path, needle: &[u8]) -> Vec<std::path::PathBuf> {
    let mut hits = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if std::fs::read(&path)
                .is_ok_and(|bytes| bytes.windows(needle.len()).any(|run| run == needle))
            {
                hits.push(path);
            }
        }
    }
    hits
}

/// An erasure leaves nothing of the item in the index's own files. A
/// deletion alone would leave the term and the stored path in the segments
/// it was written to; this is what finds that.
#[test]
fn an_erasure_clears_the_indexs_own_files_and_records_where_it_reached() {
    let (index, directory) = fresh();
    let a = tenant("tenant-a");
    let needle = "purge-needle-7d2a";
    let path = format!("notes/{needle}.md");
    wait(index.apply(&a, &[op("gone", &path, needle)], &index_mark(1))).unwrap();
    // The scan can find the string in the index before the erasure, so a
    // scan that finds nothing afterwards means something.
    assert_ne!(
        found_under(directory.path(), needle.as_bytes()),
        Vec::<std::path::PathBuf>::new()
    );
    assert_ne!(
        found_under(directory.path(), path.as_bytes()),
        Vec::<std::path::PathBuf>::new()
    );

    wait(index.apply(
        &a,
        &[IndexOp::EraseItem {
            item_id: ItemId::try_from("gone").unwrap(),
        }],
        &index_mark(2),
    ))
    .unwrap();

    assert_eq!(
        found_under(directory.path(), needle.as_bytes()),
        Vec::<std::path::PathBuf>::new()
    );
    assert_eq!(
        found_under(directory.path(), path.as_bytes()),
        Vec::<std::path::PathBuf>::new()
    );
    let mark = wait(index.mark(&a)).unwrap().unwrap();
    assert_eq!(mark.purged.0, 2);
    let query = KeywordQuery {
        domain: "default".to_owned(),
        text: needle.to_owned(),
        all_terms: true,
        prefix: None,
        seen: Seen::Everything,
        origin: None,
        offset: 0,
        limit: 10,
    };
    assert_eq!(wait(index.search(&a, &query)).unwrap().total, 0);
}

/// A commit that is not an erasure does not take back how far erasures were
/// cleared: the mark it carries says nothing of the purge, and the backend
/// keeps the one it attained.
#[test]
fn a_later_commit_keeps_how_far_erasures_were_cleared() {
    let (index, _directory) = fresh();
    let a = tenant("tenant-a");
    let gone = ItemId::try_from("gone").unwrap();
    wait(index.apply(&a, &[op("gone", "notes/gone.md", "gone")], &index_mark(1))).unwrap();
    wait(index.apply(&a, &[IndexOp::EraseItem { item_id: gone }], &index_mark(2))).unwrap();
    wait(index.apply(&a, &[op("kept", "notes/kept.md", "kept")], &index_mark(3))).unwrap();
    assert_eq!(wait(index.mark(&a)).unwrap().unwrap().purged.0, 2);
}
