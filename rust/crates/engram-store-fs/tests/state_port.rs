//! The file backend's current state: the port's conformance cases, and the
//! checkpoint.
//!
//! Property guarded: the checkpoint in `state.json` is a cache of the table
//! in memory and never the authority. One this program wrote brings the
//! table back; one it cannot use is dropped, and the state starts at
//! watermark 0 for the log to be folded into again. It is not rewritten by
//! every apply.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::path::{Path as FsPath, PathBuf};
use std::time::{Duration, Instant};

use engram_contract::{Position, TenantId};
use engram_data::ports::{Applied, Direction, KeyRange, StateStore, Write};
use engram_store_fs::FileState;
use tempfile::TempDir;

use engram_conformance::wait;

/// A file backend in a directory of its own, removed when the test ends.
struct Fresh {
    dir: TempDir,
    states: FileState,
}

impl Fresh {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let states = FileState::new(dir.path());
        Self { dir, states }
    }

    /// The same directory through a new handle, as a restarted process.
    fn reopened(&self) -> FileState {
        FileState::new(self.dir.path())
    }

    fn checkpoint_file(&self) -> PathBuf {
        self.dir.path().join(TENANT).join("state.json")
    }
}

/// A file state in a directory of its own, for one conformance case.
fn fresh() -> (FileState, TempDir) {
    let fresh = Fresh::new();
    (fresh.states, fresh.dir)
}

engram_conformance::state_port!(tests; fresh());

const TENANT: &str = "tenant-a";

fn tenant() -> TenantId {
    TenantId::try_from(TENANT).unwrap()
}

fn put(key: &[u8], value: &[u8]) -> Write {
    Write::Put(key.to_vec(), value.to_vec())
}

fn apply(states: &FileState, position: u64, writes: &[Write]) {
    let applied = wait(states.apply(
        &tenant(),
        Position::from(position),
        Position::from(position),
        writes,
    ));
    assert!(matches!(applied, Ok(Applied::Now)), "{applied:?}");
}

/// A state read back whole: its watermark and every entry in key order.
type Held = (u64, Vec<(Vec<u8>, Vec<u8>)>);

/// The watermark and every entry, as a reader sees them.
fn whole(states: &FileState) -> Held {
    wait(whole_of(states))
}

async fn whole_of(states: &FileState) -> Held {
    let view = states.view(&tenant()).await.unwrap();
    let everything = KeyRange {
        start: Vec::new(),
        end: vec![u8::MAX; 4],
    };
    let entries = view
        .scan(&everything, Direction::Ascending, 1024)
        .await
        .unwrap();
    (view.watermark().0, entries)
}

/// The watermark the checkpoint on disk was written at.
fn saved_watermark(file: &FsPath) -> u64 {
    let checkpoint: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    checkpoint["watermark"].as_u64().unwrap()
}

/// A state with two keys under binary names and an empty value, at
/// watermark 2, with its checkpoint written.
fn checkpointed() -> (Fresh, Held) {
    let fresh = Fresh::new();
    apply(&fresh.states, 1, &[put(b"n\x00id", b"{\"kind\":\"text\"}")]);
    apply(&fresh.states, 2, &[put(b"o\x00a\x00b\xff", b"")]);
    wait(fresh.states.checkpoint(&tenant())).unwrap();
    let held = whole(&fresh.states);
    assert_eq!(held.0, 2, "two applies took effect");
    (fresh, held)
}

/// A checkpoint this program wrote brings the whole table back, keys and
/// values byte for byte, at the watermark it was written at. Starting empty
/// whatever the file holds, or dropping the watermark, turns this red.
#[test]
fn a_checkpoint_brings_the_state_back_at_its_watermark() {
    let (fresh, held) = checkpointed();
    assert_eq!(saved_watermark(&fresh.checkpoint_file()), 2);
    assert_eq!(whole(&fresh.reopened()), held);
}

/// A start asks for a checkpoint once its state has caught up. When the one
/// on disk already stands at that watermark it is left alone, and when the
/// state has moved on it is written. Rewriting the whole table at every
/// start, or never, turns this red.
#[test]
fn a_checkpoint_already_at_the_watermark_is_not_written_again() {
    let (fresh, _) = checkpointed();
    let file = fresh.checkpoint_file();
    let modified = || std::fs::metadata(&file).unwrap().modified().unwrap();
    let first = modified();
    std::thread::sleep(Duration::from_millis(20));

    let restarted = fresh.reopened();
    wait(restarted.checkpoint(&tenant())).unwrap();
    assert_eq!(modified(), first);

    apply(&restarted, 3, &[put(b"n\x00later", b"{}")]);
    wait(restarted.checkpoint(&tenant())).unwrap();
    assert_eq!(saved_watermark(&file), 3);
    assert!(modified() > first, "the newer state was written");
}

/// A checkpoint is named by its format number, and one with another number
/// is dropped whole: the state starts empty at watermark 0. Reading the
/// entries of a format this program does not know turns this red.
#[test]
fn a_checkpoint_in_another_format_is_dropped() {
    let (fresh, _) = checkpointed();
    let file = fresh.checkpoint_file();
    let mut checkpoint: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(checkpoint["format"], 4);
    for other in [3, 5] {
        checkpoint["format"] = other.into();
        std::fs::write(&file, serde_json::to_vec(&checkpoint).unwrap()).unwrap();
        assert_eq!(whole(&fresh.reopened()), (0, Vec::new()), "format {other}");
    }
}

/// A checkpoint that does not parse is dropped whole, never used in part: a
/// file cut short, one that is not JSON, and one whose entry is not
/// hexadecimal all leave the state empty at watermark 0.
#[test]
fn a_checkpoint_that_does_not_parse_is_dropped() {
    let (fresh, _) = checkpointed();
    let file = fresh.checkpoint_file();
    let intact = std::fs::read(&file).unwrap();

    let mut odd: serde_json::Value = serde_json::from_slice(&intact).unwrap();
    odd["entries"][1][0] = "6g".into();
    let damaged = [
        intact[..intact.len() / 2].to_vec(),
        b"not a checkpoint".to_vec(),
        Vec::new(),
        serde_json::to_vec(&odd).unwrap(),
    ];
    for bytes in damaged {
        std::fs::write(&file, &bytes).unwrap();
        assert_eq!(
            whole(&fresh.reopened()),
            (0, Vec::new()),
            "{}",
            String::from_utf8_lossy(&bytes)
        );
    }
}

/// A reset removes the checkpoint with the table, so a restart after it
/// starts empty too. Leaving the file behind turns this red.
#[test]
fn a_reset_removes_the_checkpoint() {
    let (fresh, _) = checkpointed();
    wait(fresh.states.reset(&tenant())).unwrap();
    assert!(!fresh.checkpoint_file().exists());
    assert_eq!(whole(&fresh.reopened()), (0, Vec::new()));
}

/// A reset with nothing saved has nothing to remove, and says so by
/// succeeding. Treating the missing file as a failure turns this red.
#[test]
fn a_reset_with_nothing_saved_succeeds() {
    let fresh = Fresh::new();
    assert!(!fresh.checkpoint_file().exists());
    wait(fresh.states.reset(&tenant())).unwrap();
    assert_eq!(whole(&fresh.states), (0, Vec::new()));
}

/// A checkpoint that cannot be removed fails the reset: an old checkpoint
/// left beside an empty table would come back at the next start. Reading
/// "cannot remove" as "was not there" turns this red.
#[cfg(unix)]
#[test]
fn a_checkpoint_that_cannot_be_removed_fails_the_reset() {
    use std::os::unix::fs::PermissionsExt;

    let (fresh, _) = checkpointed();
    let file = fresh.checkpoint_file();
    let folder = file.parent().unwrap().to_path_buf();
    let before = std::fs::metadata(&folder).unwrap().permissions();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
    let reset = wait(fresh.states.reset(&tenant()));
    std::fs::set_permissions(&folder, before).unwrap();
    assert!(reset.is_err(), "the checkpoint is still there: {reset:?}");
    assert!(file.exists());
}

/// An apply does not rewrite the checkpoint: the first one of a process
/// leaves one behind in the background, and the applies right after it leave
/// the file as it is until one is asked for. Saving the table on every
/// apply, which is what made a commit cost grow with the store, turns this
/// red.
#[test]
fn an_apply_does_not_rewrite_the_checkpoint() {
    let fresh = Fresh::new();
    let file = fresh.checkpoint_file();
    // One runtime for the whole test: the background write needs it alive.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let apply = |position: u64, value: &[u8]| {
        let applied = runtime.block_on(fresh.states.apply(
            &tenant(),
            Position::from(position),
            Position::from(position),
            &[put(b"a", value)],
        ));
        assert!(matches!(applied, Ok(Applied::Now)), "{applied:?}");
    };

    apply(1, b"1");
    let waited = Instant::now();
    while !file.exists() {
        assert!(
            waited.elapsed() < Duration::from_secs(10),
            "the first apply leaves a checkpoint behind"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(saved_watermark(&file), 1);
    let written = std::fs::read(&file).unwrap();

    for position in 2..=20 {
        apply(position, b"again");
    }
    // Long enough for a background write to land, had one been started.
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(std::fs::read(&file).unwrap(), written);
    // The table moved on all the same, and a restart from this checkpoint
    // is one the log makes up for.
    assert_eq!(runtime.block_on(whole_of(&fresh.states)).0, 20);
    assert_eq!(
        whole(&fresh.reopened()),
        (1, vec![(b"a".to_vec(), b"1".to_vec())])
    );

    runtime
        .block_on(fresh.states.checkpoint(&tenant()))
        .unwrap();
    assert_eq!(saved_watermark(&file), 20);
}
