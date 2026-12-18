//! The file backend's copy of the texts as files.
//!
//! Properties guarded:
//!
//! - The copy is what the log gives and nothing else decides it: after any
//!   run of writes, moves and deletes, `files/` holds the body of every
//!   text item at its path, and nothing for media or for what was deleted.
//!   Removed and built again from the log, it is the same files.
//! - A path that cannot safely be a file name is not written anywhere, and
//!   is listed with the reason. Where it is safe is decided from the path
//!   alone.
//! - A file changed from outside is reported by the check and is not
//!   written over until a rebuild is asked for.
//!
//! Everything runs on a real temporary directory, through the real commit
//! path. Each test names what turns it red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::collections::BTreeMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use engram_conformance::writes::{MutationKind, Payload, Typed};
use engram_contract::{ItemId, Path, Position, SubmitResult, TenantId, Version};
use engram_data::media::Media;
use engram_data::ports::{ContentStore, UploadLimits};
use engram_data::record::sha256_hex;
use engram_data::seal::read_opened;
use engram_data::{Stores, UuidIds, Writer, WriterLimits, catch_up};
use engram_kernel::{ActiveModel, Attribution, Batch, Envelope, Limits};
use engram_store_fs::{
    Case, Drift, FileContent, FileKeys, FileLog, FileState, Mirror, Skipped, Unplaced, folded,
    placement,
};
use tempfile::TempDir;

/// Run a future to its end on this thread.
fn wait<F: Future>(future: F) -> F::Output {
    thread_local! {
        static RUNTIME: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread runtime builds");
    }
    RUNTIME.with(|runtime| runtime.block_on(future))
}

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

/// A tenant served the way a process serves it, over a directory.
struct Served {
    dir: TempDir,
    log: Arc<FileLog>,
    states: Arc<FileState>,
    writer: Writer,
}

/// The keyring of the files under `root`: their key role and the tests'
/// one master key, as every writer here takes it.
fn keyring_at(root: &FsPath) -> Arc<engram_data::keyring::Keyring> {
    engram_conformance::master::keyring(Arc::new(FileKeys::new(root)))
}

/// The content face a writer at `root` takes: sealed runs over the files.
fn content_at(root: &FsPath) -> Arc<dyn ContentStore> {
    Arc::new(Media::new(
        Arc::new(FileContent::new(root)),
        keyring_at(root),
        Arc::new(FileState::new(root)),
        UploadLimits::default(),
    ))
}

fn serve(root: &FsPath) -> (Arc<FileLog>, Arc<FileState>, Writer) {
    let log = Arc::new(FileLog::new(root));
    let states = Arc::new(FileState::new(root));
    let model = ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1 << 16,
            media_bytes: 1 << 16,
            sources_per_item: 16,
        },
        policy: engram_kernel::policy::Policy::default(),
        covenant: engram_kernel::constraint::Covenant::default(),
    };
    let writer = wait(async {
        let writer = Writer::start(
            tenant(),
            Stores {
                log: Arc::<FileLog>::clone(&log),
                states: Arc::<FileState>::clone(&states),
                content: Some(content_at(root)),
                projector: None,
                keyring: engram_conformance::master::keyring(Arc::new(FileKeys::new(root))),
            },
            model,
            Arc::new(UuidIds),
            WriterLimits::default(),
        )
        .await
        .unwrap();
        catch_up(&tenant(), log.as_ref(), states.as_ref(), &keyring_at(root))
            .await
            .unwrap();
        writer
    });
    (log, states, writer)
}

fn served() -> Served {
    let dir = tempfile::tempdir().unwrap();
    let (log, states, writer) = serve(dir.path());
    Served {
        dir,
        log,
        states,
        writer,
    }
}

impl Served {
    fn submit(&self, kind: MutationKind, at: &str, payload: Payload, based_on: Option<u64>) {
        let envelope = Envelope::from(Typed {
            kind,
            item_id: ItemId::try_from(self.writer.mint_item_id()).unwrap(),
            path: Path::try_from(at).unwrap(),
            payload,
            based_on: based_on.map(|v| Version::from(std::num::NonZeroU64::new(v).unwrap())),
            attribution: Attribution {
                initiated_by: "agent-a".to_owned(),
                intent: "mirror test".to_owned(),
                occurred_at: "unix:1".to_owned(),
                parent_tx: None,
            },
        });
        let batch = Batch {
            envelopes: vec![envelope],
        };
        let answer = wait(self.writer.submit(None, &batch, &owner()));
        assert!(
            matches!(answer, SubmitResult::Applied { .. }),
            "{at}: {answer:?}"
        );
    }

    fn write(&self, at: &str, body: &str, based_on: Option<u64>) {
        let payload = Payload::Text {
            body: body.to_owned(),
            derivation: None,
        };
        self.submit(MutationKind::TextPut, at, payload, based_on);
    }

    fn append(&self, at: &str, addition: &str) {
        let payload = Payload::TextAppend {
            addition: addition.to_owned(),
            derivation: None,
        };
        self.submit(MutationKind::TextAppend, at, payload, None);
    }

    fn move_to(&self, from: &str, to: &str) {
        let payload = Payload::Move {
            to: Path::try_from(to).unwrap(),
        };
        self.submit(MutationKind::ItemMove, from, payload, None);
    }

    fn delete(&self, at: &str) {
        self.submit(MutationKind::ItemDelete, at, Payload::Delete, None);
    }

    /// Register media whose bytes are stored first, as a caller does.
    fn media(&self, at: &str, bytes: &[u8]) {
        let digest =
            engram_contract::Digest::try_from(format!("sha256:{}", sha256_hex(bytes))).unwrap();
        let content = content_at(self.dir.path());
        wait(content.put(&tenant(), &digest, bytes)).unwrap();
        let payload = Payload::Media {
            media_type: "application/octet-stream".to_owned(),
            size: u64::try_from(bytes.len()).unwrap(),
            digest,
            title: None,
        };
        self.submit(MutationKind::MediaPut, at, payload, None);
    }

    fn tenant_dir(&self) -> PathBuf {
        self.dir.path().join("tenant-a")
    }

    fn files(&self) -> BTreeMap<String, String> {
        files_under(&self.tenant_dir().join("files"))
    }

    fn skipped(&self) -> Vec<(String, Unplaced)> {
        let list = self.tenant_dir().join("files.skipped.json");
        let Ok(bytes) = std::fs::read(list) else {
            return Vec::new();
        };
        let skipped: Vec<Skipped> = serde_json::from_slice(&bytes).unwrap();
        skipped.into_iter().map(|one| (one.path, one.why)).collect()
    }

    fn check(&self) -> Drift {
        wait(self.log.check_files(&tenant())).unwrap().0
    }
}

/// Every file under `root`, by its path from there, with its text.
fn files_under(root: &FsPath) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(root.join(&directory)).unwrap() {
            let entry = entry.unwrap();
            let inside = directory.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                pending.push(inside);
            } else {
                let text = std::fs::read_to_string(entry.path()).unwrap();
                found.insert(inside.to_string_lossy().into_owned(), text);
            }
        }
    }
    found
}

fn texts(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(path, body)| ((*path).to_owned(), (*body).to_owned()))
        .collect()
}

// --- where a path goes ---------------------------------------------------------

/// Where a text goes is decided from its path alone: an ordinary path goes
/// to the same path under `files/`; one that would leave that directory,
/// start at the root, or have a component no file can be named is given no
/// place, with the reason. Joining the path to the directory as it comes
/// turns this red.
#[test]
fn a_path_is_given_a_place_only_when_it_is_safe_as_a_file_name() {
    for (path, place) in [
        ("a.md", "a.md"),
        ("notes/2026/plan.md", "notes/2026/plan.md"),
        ("...", "..."),
        ("a/..b/c", "a/..b/c"),
        ("目录/笔记.md", "目录/笔记.md"),
        ("with space/and\\backslash", "with space/and\\backslash"),
    ] {
        assert_eq!(placement(path), Ok(PathBuf::from(place)), "{path}");
    }
    let long = "x".repeat(256);
    for (path, why) in [
        ("../outside.md", Unplaced::ParentComponent),
        ("notes/../../outside.md", Unplaced::ParentComponent),
        ("notes/..", Unplaced::ParentComponent),
        ("/etc/passwd", Unplaced::Absolute),
        ("/", Unplaced::Absolute),
        ("notes//a.md", Unplaced::EmptyComponent),
        ("notes/", Unplaced::EmptyComponent),
        ("./a.md", Unplaced::EmptyComponent),
        ("notes/./a.md", Unplaced::EmptyComponent),
        ("notes/a\0b.md", Unplaced::ControlCharacter),
        ("notes/line\nbreak.md", Unplaced::ControlCharacter),
        (long.as_str(), Unplaced::NameTooLong),
    ] {
        assert_eq!(placement(path), Err(why), "{path:?}");
    }
    // 255 bytes is a file name; the bound is on a component, not the path.
    let longest = "x".repeat(255);
    assert!(placement(&longest).is_ok());
    assert!(placement(&format!("{longest}/{longest}")).is_ok());
    // Two paths are one name only where the file system says so.
    assert_eq!(
        folded("Notes/A.md", Case::Folded),
        folded("notes/a.md", Case::Folded)
    );
    assert_ne!(
        folded("Notes/A.md", Case::Told),
        folded("notes/a.md", Case::Told)
    );
}

// --- the copy follows the log --------------------------------------------------

/// Texts appear as files at their paths with their bodies, and the files
/// follow every kind of change: a rewrite and an append replace the body, a
/// move takes the file along and leaves no empty directory, a delete takes
/// it away, a path that was freed is used again. Media is not copied.
/// Writing only on creation, or leaving the old file of a moved item, turns
/// this red.
#[test]
fn the_files_follow_writes_moves_and_deletes() {
    let served = served();
    served.write("notes/a.md", "alpha", None);
    served.write("notes/deep/down/b.md", "bravo", None);
    served.write("empty.md", "", None);
    served.media("pictures/c.bin", b"not a text");
    assert_eq!(
        served.files(),
        texts(&[
            ("empty.md", ""),
            ("notes/a.md", "alpha"),
            ("notes/deep/down/b.md", "bravo")
        ])
    );

    served.write("notes/a.md", "alpha, rewritten", Some(1));
    served.append("notes/a.md", " and added to");
    served.move_to("notes/deep/down/b.md", "moved/b.md");
    served.delete("empty.md");
    assert_eq!(
        served.files(),
        texts(&[
            ("moved/b.md", "bravo"),
            ("notes/a.md", "alpha, rewritten and added to")
        ])
    );
    assert!(
        !served.tenant_dir().join("files/notes/deep").exists(),
        "a directory a move left empty goes with it"
    );

    // A freed path is another item's now; a moved media item brings no file.
    served.write("empty.md", "another item here", None);
    served.move_to("pictures/c.bin", "moved/c.bin");
    assert_eq!(served.files().get("empty.md").unwrap(), "another item here");
    assert_eq!(served.files().len(), 3);
    assert!(served.check().is_none(), "{:?}", served.check());
    assert_eq!(served.skipped(), Vec::new());
}

/// The copy can be thrown away. Removed while the process is down, it is
/// folded again when the tenant is next served; rebuilt by name, it comes
/// back the same; and one that fell behind the log catches up from where it
/// stood. A copy that is only ever written at commit time turns this red.
#[test]
fn a_removed_copy_is_built_again_from_the_log() {
    let served = served();
    served.write("notes/a.md", "alpha", None);
    served.write("notes/b.md", "bravo", None);
    served.move_to("notes/b.md", "kept/b.md");
    served.write("gone.md", "deleted later", None);
    served.delete("gone.md");
    let before = served.files();
    assert_eq!(before.len(), 2);
    wait(served.writer.shutdown());

    // Removed while nobody serves the tenant: the next start folds it again.
    let tenant_dir = served.tenant_dir();
    std::fs::remove_dir_all(tenant_dir.join("files")).unwrap();
    std::fs::remove_dir_all(tenant_dir.join("files.meta")).unwrap();
    let (log, _states, writer) = serve(served.dir.path());
    assert_eq!(files_under(&tenant_dir.join("files")), before);

    // Rebuilt by name while it is served: the same files again.
    std::fs::write(tenant_dir.join("files/notes/a.md"), "edited by hand").unwrap();
    std::fs::write(tenant_dir.join("files/stray.txt"), "put here by hand").unwrap();
    let (through, skipped) = wait(log.rebuild_files(&tenant())).unwrap();
    assert_eq!((through.0, skipped), (5, Vec::new()));
    assert_eq!(files_under(&tenant_dir.join("files")), before);
    wait(writer.shutdown());

    // Fallen behind: the watermark is put back two records and the files of
    // those records are as they were then. The next start catches up.
    std::fs::write(tenant_dir.join("files.meta/mark"), "3").unwrap();
    std::fs::write(tenant_dir.join("files/gone.md"), "deleted later").unwrap();
    let (log, _states, writer) = serve(served.dir.path());
    assert_eq!(files_under(&tenant_dir.join("files")), before);
    wait(writer.shutdown());

    // A watermark past the log is a copy of some other history: start over.
    std::fs::write(tenant_dir.join("files.meta/mark"), "99").unwrap();
    std::fs::write(tenant_dir.join("files/stray.txt"), "from another history").unwrap();
    let (_log, _states, _writer) = serve(served.dir.path());
    assert_eq!(files_under(&tenant_dir.join("files")), before);
    drop(log);
}

// --- what is not copied --------------------------------------------------------

/// A text whose path cannot be a file name is committed like any other and
/// is not written anywhere on disk outside the log: it is in the skipped
/// list with the reason, and nothing appears above `files/`. Once the item
/// moves to a path that can be a file name it is copied and leaves the
/// list. Writing the file wherever the path points turns this red.
#[test]
fn a_path_that_cannot_be_a_file_name_is_listed_and_not_written() {
    let served = served();
    served.write("../escaped.md", "must stay inside", None);
    served.write("/tmp/engram-absolute.md", "must stay inside", None);
    served.write("notes//double.md", "no empty names", None);
    served.write("fine.md", "an ordinary one", None);
    assert_eq!(served.files(), texts(&[("fine.md", "an ordinary one")]));
    assert_eq!(
        served.skipped(),
        [
            ("../escaped.md".to_owned(), Unplaced::ParentComponent),
            ("/tmp/engram-absolute.md".to_owned(), Unplaced::Absolute),
            ("notes//double.md".to_owned(), Unplaced::EmptyComponent),
        ]
    );
    assert!(!served.tenant_dir().join("escaped.md").exists());
    assert!(!served.dir.path().join("escaped.md").exists());
    assert!(served.check().is_none(), "what is skipped is not drift");

    served.move_to("../escaped.md", "inside/now.md");
    served.delete("notes//double.md");
    assert_eq!(
        served.files().get("inside/now.md").unwrap(),
        "must stay inside"
    );
    assert_eq!(
        served.skipped(),
        [("/tmp/engram-absolute.md".to_owned(), Unplaced::Absolute)]
    );
}

/// Two items whose paths cannot both be files: one is a file where the
/// other needs a directory. The first keeps its file; the second is listed
/// as obstructed, whichever of the two came first. Replacing the file with
/// a directory, or the directory with a file, turns this red.
#[test]
fn a_path_through_another_items_file_is_listed_as_obstructed() {
    let served = served();
    served.write("a", "a file named a", None);
    served.write("a/b.md", "needs a to be a directory", None);
    served.write("c/d.md", "makes c a directory", None);
    served.write("c", "needs c to be a file", None);
    assert_eq!(
        served.files(),
        texts(&[("a", "a file named a"), ("c/d.md", "makes c a directory")])
    );
    assert_eq!(
        served.skipped(),
        [
            ("a/b.md".to_owned(), Unplaced::Obstructed),
            ("c".to_owned(), Unplaced::Obstructed),
        ]
    );
}

/// Where the file system cannot tell upper from lower case, a second item
/// whose path differs from another's only in case would land on the other's
/// file. It is listed as colliding and the first item's file is untouched;
/// when the first is deleted, its file goes and the second is still listed
/// until it is written again. The rule is applied here whatever the file
/// system under the test is. Writing the second over the first turns this
/// red.
#[test]
fn paths_that_differ_only_in_case_do_not_share_a_file() {
    let served = served();
    served.write("Notes/Plan.md", "the first", None);
    served.write("notes/plan.md", "the second", None);
    served.write("notes/other.md", "no collision", None);
    served.delete("Notes/Plan.md");
    served.write("notes/plan.md", "the second, again", Some(1));
    let records: Vec<_> = wait(read_opened(
        served.log.as_ref(),
        &tenant(),
        Position::from(1),
        100,
        &keyring_at(served.dir.path()),
    ))
    .unwrap()
    .into_iter()
    .map(|opened| opened.record)
    .collect();
    assert_eq!(records.len(), 5);

    let base = tempfile::tempdir().unwrap();
    let mirror = Mirror::open_as(base.path(), Case::Folded).unwrap();
    let digests =
        |mirror: &Mirror| -> Vec<String> { mirror.listing().unwrap().into_values().collect() };
    let collisions = |mirror: &Mirror| -> Vec<(String, Unplaced)> {
        let skipped = mirror.skipped().unwrap();
        skipped.into_iter().map(|one| (one.path, one.why)).collect()
    };
    // A version the log keeps as a patch is read back through the records.
    let earlier = |at: u64| {
        let found = records.iter().find(|record| record.position == at);
        found
            .cloned()
            .ok_or_else(|| std::io::Error::other(format!("no record at {at}")))
    };
    for record in &records[..3] {
        mirror.apply(record, &earlier).unwrap();
    }
    assert_eq!(
        digests(&mirror).len(),
        2,
        "the first item's file and the one that collides with nothing"
    );
    assert!(digests(&mirror).contains(&sha256_hex(b"the first")));
    assert_eq!(
        collisions(&mirror),
        [(
            "notes/plan.md".to_owned(),
            Unplaced::CaseCollision {
                with: "Notes/Plan.md".to_owned()
            }
        )]
    );
    mirror.apply(&records[3], &earlier).unwrap();
    assert_eq!(digests(&mirror), [sha256_hex(b"no collision")]);
    assert_eq!(
        collisions(&mirror).len(),
        1,
        "listed until it is written again"
    );
    mirror.apply(&records[4], &earlier).unwrap();
    assert!(digests(&mirror).contains(&sha256_hex(b"the second, again")));
    assert_eq!(collisions(&mirror), Vec::new());
    assert_eq!(mirror.mark(), 5);
}

// --- files changed from outside --------------------------------------------------

/// A check says how the copy differs from the log and changes nothing: a
/// file edited by hand is changed, one removed is missing, one put there is
/// unexpected. Reading the item is not asked of the copy, so it is not
/// tested here. A check that mends what it finds turns this red.
#[test]
fn a_check_reports_what_differs_and_changes_nothing() {
    let served = served();
    served.write("notes/a.md", "alpha", None);
    served.write("notes/b.md", "bravo", None);
    served.write("notes/c.md", "charlie", None);
    assert_eq!(
        served.check(),
        Drift {
            through: 3,
            ..Drift::default()
        }
    );

    let files = served.tenant_dir().join("files");
    std::fs::write(files.join("notes/a.md"), "edited by hand").unwrap();
    std::fs::remove_file(files.join("notes/b.md")).unwrap();
    std::fs::write(files.join("notes/extra.txt"), "put here by hand").unwrap();
    let found = Drift {
        through: 3,
        changed: vec!["notes/a.md".to_owned()],
        missing: vec!["notes/b.md".to_owned()],
        unexpected: vec!["notes/extra.txt".to_owned()],
    };
    assert_eq!(served.check(), found);
    assert_eq!(served.check(), found, "a check mends nothing");
    assert!(!found.is_none());
    let left: Vec<String> = std::fs::read_dir(served.tenant_dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("files.check"))
        .collect();
    assert_eq!(
        left,
        Vec::<String>::new(),
        "the check cleans up after itself"
    );
}

/// A file changed from outside is not written over by the item's next
/// write, nor removed by its move or delete: it stays as the person left
/// it, and the item is listed as changed outside. A rebuild, asked for by
/// name, puts the log's text back. Overwriting on the next write turns this
/// red.
#[test]
fn a_file_changed_from_outside_is_left_alone_until_a_rebuild() {
    let served = served();
    served.write("notes/a.md", "alpha", None);
    served.write("notes/b.md", "bravo", None);
    served.write("notes/c.md", "charlie", None);
    let files = served.tenant_dir().join("files");
    for name in ["a", "b", "c"] {
        std::fs::write(files.join(format!("notes/{name}.md")), "edited by hand").unwrap();
    }

    served.write("notes/a.md", "alpha, version two", Some(1));
    served.move_to("notes/b.md", "moved/b.md");
    served.delete("notes/c.md");
    let now = served.files();
    for name in ["a", "b", "c"] {
        assert_eq!(
            now.get(&format!("notes/{name}.md")).unwrap(),
            "edited by hand"
        );
    }
    assert_eq!(
        now.get("moved/b.md").unwrap(),
        "bravo",
        "the moved item's own file"
    );
    assert_eq!(
        served.skipped(),
        [("notes/a.md".to_owned(), Unplaced::ChangedOutside)]
    );
    let drift = served.check();
    assert_eq!(drift.changed, ["notes/a.md"]);
    assert_eq!(drift.unexpected, ["notes/b.md", "notes/c.md"]);

    // Put back as it was written, the file is the copy's again.
    std::fs::write(files.join("notes/a.md"), "alpha").unwrap();
    served.write("notes/a.md", "alpha, version three", Some(2));
    assert_eq!(
        served.files().get("notes/a.md").unwrap(),
        "alpha, version three"
    );
    assert_eq!(served.skipped(), Vec::new());

    // Serving the tenant again is not a rebuild: the edited files a person
    // left stay as they are across a restart.
    wait(served.writer.shutdown());
    let (log, _states, writer) = serve(served.dir.path());
    let after_restart = served.files();
    assert_eq!(after_restart.get("notes/b.md").unwrap(), "edited by hand");
    assert_eq!(after_restart.get("notes/c.md").unwrap(), "edited by hand");
    wait(writer.shutdown());
    drop(log);

    let (through, skipped) = wait(served.log.rebuild_files(&tenant())).unwrap();
    assert_eq!((through.0, skipped), (7, Vec::new()));
    assert_eq!(
        served.files(),
        texts(&[
            ("moved/b.md", "bravo"),
            ("notes/a.md", "alpha, version three")
        ])
    );
    assert!(served.check().is_none());
}

/// A file that stands where a new item's text would go, and that the copy
/// did not write, is not the copy's to replace: the item is listed and the
/// file stays. Taking any file at the path for one's own turns this red.
#[test]
fn a_file_the_copy_did_not_write_is_not_replaced() {
    let served = served();
    served.write("notes/a.md", "alpha", None);
    let files = served.tenant_dir().join("files");
    std::fs::write(files.join("notes/new.md"), "somebody's own notes").unwrap();
    served.write("notes/new.md", "the item's text", None);
    assert_eq!(
        served.files().get("notes/new.md").unwrap(),
        "somebody's own notes"
    );
    assert_eq!(
        served.skipped(),
        [("notes/new.md".to_owned(), Unplaced::ChangedOutside)]
    );
}

// --- what the copy knows about itself ---------------------------------------------

/// Whether names that differ only in case are one file is asked of the
/// file system the copy is on, and a copy opened under a stated rule keeps
/// that rule. What the copy cannot read of its own notes is an error, not
/// an empty copy: taking an unreadable watermark for none would fold the
/// log over files that are already there.
#[test]
fn the_copy_asks_the_file_system_and_does_not_guess_what_it_cannot_read() {
    use std::os::unix::fs::PermissionsExt;
    let base = tempfile::tempdir().unwrap();
    std::fs::write(base.path().join("ProbeForTheTest"), b"").unwrap();
    let asked = if base.path().join("probeforthetest").exists() {
        Case::Folded
    } else {
        Case::Told
    };
    assert_eq!(Mirror::open(base.path()).unwrap().case(), asked);
    for case in [Case::Told, Case::Folded] {
        assert_eq!(Mirror::open_as(base.path(), case).unwrap().case(), case);
    }

    let mark = base.path().join("files.meta/mark");
    std::fs::write(&mark, "7").unwrap();
    assert_eq!(Mirror::open_as(base.path(), Case::Told).unwrap().mark(), 7);
    std::fs::set_permissions(&mark, std::fs::Permissions::from_mode(0o000)).unwrap();
    let opened = Mirror::open_as(base.path(), Case::Told);
    std::fs::set_permissions(&mark, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        opened.is_err(),
        "an unreadable watermark is not watermark zero"
    );
}

/// A copy differs from the log when any one kind of difference is found.
#[test]
fn one_kind_of_difference_is_a_difference() {
    let one = |change: fn(&mut Drift)| {
        let mut drift = Drift::default();
        change(&mut drift);
        drift
    };
    assert!(Drift::default().is_none());
    assert!(!one(|drift| drift.changed.push("a".to_owned())).is_none());
    assert!(!one(|drift| drift.missing.push("a".to_owned())).is_none());
    assert!(!one(|drift| drift.unexpected.push("a".to_owned())).is_none());
}

/// The copy is not on the commit path: a write whose copy cannot be made
/// is committed all the same, and the copy catches up at the next write
/// that can be copied, with every text it missed. Failing the write, or
/// leaving out what was missed, turns this red.
#[test]
fn a_copy_that_cannot_be_written_does_not_fail_the_write_and_catches_up() {
    use std::os::unix::fs::PermissionsExt;
    let served = served();
    served.write("notes/a.md", "alpha", None);
    let files = served.tenant_dir().join("files");
    let locked = |mode: u32| {
        std::fs::set_permissions(&files, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    locked(0o555);
    served.write("b.md", "bravo, while the copy could not be written", None);
    served.write("c.md", "charlie, likewise", None);
    locked(0o755);
    assert_eq!(served.files(), texts(&[("notes/a.md", "alpha")]));

    served.write("d.md", "delta", None);
    assert_eq!(
        served.files(),
        texts(&[
            ("b.md", "bravo, while the copy could not be written"),
            ("c.md", "charlie, likewise"),
            ("d.md", "delta"),
            ("notes/a.md", "alpha"),
        ])
    );
    assert!(served.check().is_none());
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}

// --- a copy for each domain -----------------------------------------------------

/// Create the domain `name`, as `domain_create` does.
fn create_domain(served: &Served, name: &str) {
    let envelope = Envelope {
        kind: "node_put".to_owned(),
        target: engram_kernel::Target::Key {
            node_type: engram_kernel::DOMAIN_TYPE.to_owned(),
            key: name.to_owned(),
            item_id: ItemId::try_from(served.writer.mint_item_id()).unwrap(),
        },
        payload: serde_json::json!({"form": "node", "fields": []}),
        based_on: None,
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "mirror test".to_owned(),
            occurred_at: "unix:1".to_owned(),
            parent_tx: None,
        },
    };
    let answer = wait(served.writer.govern(
        None,
        &Batch {
            envelopes: vec![envelope],
        },
        &owner(),
    ));
    assert!(
        matches!(answer, engram_data::Answer::Applied { .. }),
        "{answer:?}"
    );
}

/// Write the text at `at` in `domain`.
fn write_in(served: &Served, domain: &str, at: &str, body: &str) {
    let envelope = Envelope::from(Typed {
        kind: MutationKind::TextPut,
        item_id: ItemId::try_from(served.writer.mint_item_id()).unwrap(),
        path: Path::try_from(at).unwrap(),
        payload: Payload::Text {
            body: body.to_owned(),
            derivation: None,
        },
        based_on: None,
        attribution: Attribution {
            initiated_by: "agent-a".to_owned(),
            intent: "mirror test".to_owned(),
            occurred_at: "unix:1".to_owned(),
            parent_tx: None,
        },
    });
    let answer = wait(served.writer.settle_in(
        domain,
        None,
        &Batch {
            envelopes: vec![envelope],
        },
        &owner(),
    ));
    assert!(
        matches!(answer, engram_data::Answer::Applied { .. }),
        "{at}: {answer:?}"
    );
}

/// A domain other than the default keeps its copy under
/// `domains/<name>/`, from its first write on: the same path in two
/// domains is two files. What a check finds there, and a path it skips,
/// are named with the domain. The system domain keeps no texts and gets no
/// copy.
#[test]
fn each_domain_keeps_its_own_copy_and_names_what_it_reports() {
    let served = served();
    create_domain(&served, "research");
    served.write("notes/a.md", "in the default domain", None);
    write_in(&served, "research", "notes/a.md", "in research");
    write_in(&served, "research", "../escaped.md", "must stay inside");
    assert_eq!(
        served.files(),
        texts(&[("notes/a.md", "in the default domain")])
    );
    let research = served.tenant_dir().join("domains").join("research");
    assert_eq!(
        files_under(&research.join("files")),
        texts(&[("notes/a.md", "in research")])
    );
    let copies: Vec<String> = std::fs::read_dir(served.tenant_dir().join("domains"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(copies, ["research"], "the system domain has no copy");

    std::fs::write(research.join("files/notes/a.md"), "edited by hand").unwrap();
    let (drift, skipped) = wait(served.log.check_files(&tenant())).unwrap();
    assert_eq!(drift.changed, ["research:notes/a.md"]);
    assert_eq!(
        skipped.into_iter().map(|one| one.path).collect::<Vec<_>>(),
        ["research:../escaped.md"]
    );
}

// --- erasure -------------------------------------------------------------------

impl Served {
    /// Declare on-request retention, which an erasure needs, as `model_change`
    /// does.
    fn allow_erasure(&self) {
        use engram_data::authorize::Caller;
        use engram_data::model::{Apply, Changed, Draft, Governing, LIFETIME_SECONDS};
        let tenant_id = tenant();
        let keyring = keyring_at(self.dir.path());
        let governing = Governing {
            tenant: &tenant_id,
            writer: &self.writer,
            states: self.states.as_ref(),
            log: self.log.as_ref(),
            keyring: &keyring,
            domain: "default",
            caller: &Caller::owner(tenant_id.clone()),
            attribution: Attribution {
                initiated_by: "owner".to_owned(),
                intent: "tool:model_change".to_owned(),
                occurred_at: "unix:1".to_owned(),
                parent_tx: None,
            },
            now: 1_000_000,
            facts: engram_kernel::policy::Facts::default(),
        };
        let mut policy = serde_json::Map::new();
        policy.insert(
            "rules".to_owned(),
            serde_json::json!([{"layer": "domain", "retention": {"kind": "on_request"}}]),
        );
        let draft = Draft {
            types: Vec::new(),
            constraints: Vec::new(),
            policy,
        };
        let changeset =
            match wait(governing.propose(None, draft, LIFETIME_SECONDS, Apply::OnActivation))
                .expect("the declaration is accepted")
            {
                Changed::Proposed { changeset, .. } => changeset,
                other => panic!("an unexpected proposal answer: {other:?}"),
            };
        wait(governing.activate(&changeset)).expect("the changeset activates");
    }

    /// Erase the text at `at`, as `item_erase` asks.
    fn erase(&self, at: &str) {
        let envelope = Envelope {
            kind: "item_erase".to_owned(),
            target: engram_kernel::Target::Path {
                path: Path::try_from(at).unwrap(),
                item_id: ItemId::try_from(self.writer.mint_item_id()).unwrap(),
            },
            payload: serde_json::json!({"form": "erase"}),
            based_on: None,
            attribution: Attribution {
                initiated_by: "agent-a".to_owned(),
                intent: "mirror test".to_owned(),
                occurred_at: "unix:1".to_owned(),
                parent_tx: None,
            },
        };
        let answer = wait(self.writer.submit(
            None,
            &Batch {
                envelopes: vec![envelope],
            },
            &owner(),
        ));
        assert!(
            matches!(answer, SubmitResult::Applied { .. }),
            "{at}: {answer:?}"
        );
    }
}

/// An erasure takes the item's file away wherever it stands, and its metadata
/// with it: a file that was changed from outside, one the copy never wrote
/// over, and a stale note of one skipped as changed are all gone. Deleting
/// the item, which keeps its tombstone, still leaves a file changed from
/// outside alone. Skipping the file of an erased item, or erasing only what
/// the copy last wrote, turns this red.
#[test]
fn an_erasure_takes_away_a_file_changed_from_outside() {
    let served = served();
    served.allow_erasure();
    served.write("notes/a.md", "alpha", None);
    served.write("notes/b.md", "bravo", None);
    served.write("notes/c.md", "charlie", None);
    served.write("notes/d.md", "delta", None);
    let files = served.tenant_dir().join("files");
    for name in ["a", "b", "c", "d"] {
        std::fs::write(files.join(format!("notes/{name}.md")), "edited by hand").unwrap();
    }
    // c is skipped as changed outside, then its file goes back to what the
    // copy wrote, so the note is stale; d is skipped and stays edited.
    served.write("notes/c.md", "charlie, version two", Some(1));
    std::fs::write(files.join("notes/c.md"), "charlie").unwrap();
    served.write("notes/c.md", "charlie, version three", Some(2));
    let stale = served.files();
    assert_eq!(stale.get("notes/c.md").unwrap(), "charlie, version three");
    assert_eq!(served.skipped(), Vec::new());
    std::fs::write(files.join("notes/c.md"), "edited by hand").unwrap();

    for name in ["a", "b", "c", "d"] {
        served.erase(&format!("notes/{name}.md"));
    }
    assert_eq!(
        served.files(),
        texts(&[]),
        "nothing of an erased item stays in the copy"
    );
    assert!(
        !served.tenant_dir().join("files.meta/items").exists()
            || std::fs::read_dir(served.tenant_dir().join("files.meta/items"))
                .unwrap()
                .next()
                .is_none(),
        "no item is noted in the metadata"
    );
    assert!(served.skipped().is_empty(), "no erased item stays skipped");

    // An ordinary delete is not an erasure: the tombstone keeps the item and
    // a file changed from outside stays as it is.
    served.write("notes/e.md", "echo", None);
    std::fs::write(files.join("notes/e.md"), "edited by hand").unwrap();
    served.delete("notes/e.md");
    assert_eq!(
        served.files().get("notes/e.md").unwrap(),
        "edited by hand",
        "a delete leaves a file someone else changed"
    );
}
