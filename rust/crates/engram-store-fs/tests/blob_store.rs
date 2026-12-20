//! The file backend's own port: runs, upload slots and the clear legacy
//! bytes, called directly rather than through the media facade.
//!
//! Each case names what turns it red: a missing thing read as an error
//! instead of absent, a removal that leaves its file, a slot that forgets
//! its note or keeps its parts, a part written twice that replaces the
//! first, a run left unfinished that leaves its temporary file behind.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Barrier;
use std::time::{Duration, SystemTime};

use engram_contract::{Digest, TenantId};
use engram_store_fs::FileContent;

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

fn blob(name: &str) -> engram_data::ports::BlobId {
    engram_data::ports::BlobId::new(name).unwrap()
}

fn slot() -> engram_data::ports::UploadSlot {
    engram_data::ports::UploadSlot::new(&"ab".repeat(32)).unwrap()
}

fn locked(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn blobs_dir(dir: &Path) -> PathBuf {
    dir.join("tenant-a/content/blobs")
}

fn uploads_dir(dir: &Path) -> PathBuf {
    dir.join("tenant-a/content/uploads")
}

#[test]
fn a_run_reads_back_and_a_missing_one_is_absent_not_an_error() {
    use engram_data::ports::{BlobStore, ContentError};
    let dir = tempfile::tempdir().unwrap();
    let content = FileContent::new(dir.path());
    let tenant = tenant();
    let name = blob("b1");

    assert_eq!(wait(content.stored_len(&tenant, &name)).unwrap(), None);
    let missing = wait(content.read_at(&tenant, &name, 0, 10));
    assert!(matches!(missing, Err(ContentError::Missing)), "{missing:?}");

    let mut sink = wait(content.create(&tenant, &name)).unwrap();
    wait(sink.append(b"hello ")).unwrap();
    wait(sink.append(b"world")).unwrap();
    wait(sink.finish()).unwrap();
    assert_eq!(wait(content.stored_len(&tenant, &name)).unwrap(), Some(11));
    assert_eq!(
        wait(content.read_at(&tenant, &name, 0, 5)).unwrap(),
        b"hello"
    );
    assert_eq!(
        wait(content.read_at(&tenant, &name, 3, 100)).unwrap(),
        b"lo world",
        "a read past the end gives what is there"
    );

    wait(content.remove(&tenant, &name)).unwrap();
    assert_eq!(wait(content.stored_len(&tenant, &name)).unwrap(), None);
    // Removing what is not there changes nothing.
    wait(content.remove(&tenant, &name)).unwrap();
}

/// An error that is not "not found" is reported, never taken for absence:
/// a run and a directory whose permission is gone each fail by name.
#[test]
fn a_run_that_cannot_be_read_is_an_error_not_absent() {
    use engram_data::ports::{BlobStore, ContentError};
    let dir = tempfile::tempdir().unwrap();
    let content = FileContent::new(dir.path());
    let tenant = tenant();
    let name = blob("b1");
    let mut sink = wait(content.create(&tenant, &name)).unwrap();
    wait(sink.append(b"bytes")).unwrap();
    wait(sink.finish()).unwrap();

    let blobs = blobs_dir(dir.path());
    locked(&blobs, 0o000);
    let len = wait(content.stored_len(&tenant, &name));
    locked(&blobs, 0o755);
    assert!(matches!(len, Err(ContentError::Io(_))), "{len:?}");

    locked(&blobs, 0o555);
    let removed = wait(content.remove(&tenant, &name));
    locked(&blobs, 0o755);
    assert!(matches!(removed, Err(ContentError::Io(_))), "{removed:?}");
}

/// A slot keeps its note and its parts: dropping the parts keeps the note,
/// dropping the slot removes both, and asking a slot that is not there is
/// answered as empty and changes nothing.
#[test]
fn a_slot_keeps_its_note_and_drops_its_parts_and_whole_self() {
    use engram_data::ports::{BlobStore, ContentError};
    let dir = tempfile::tempdir().unwrap();
    let content = FileContent::new(dir.path());
    let tenant = tenant();
    let slot = slot();

    assert_eq!(
        wait(content.parts(&tenant, &slot)).unwrap(),
        Vec::<u64>::new()
    );
    assert_eq!(wait(content.read_part(&tenant, &slot, 0)).unwrap(), None);
    assert!(wait(content.upload_note(&tenant, &slot)).unwrap().is_none());
    wait(content.drop_parts(&tenant, &slot)).unwrap();
    wait(content.drop_upload(&tenant, &slot)).unwrap();

    wait(content.note_upload(&tenant, &slot, b"note-one")).unwrap();
    assert_eq!(
        wait(content.upload_note(&tenant, &slot))
            .unwrap()
            .as_deref(),
        Some(&b"note-one"[..])
    );
    wait(content.note_upload(&tenant, &slot, b"note-two")).unwrap();
    assert_eq!(
        wait(content.upload_note(&tenant, &slot))
            .unwrap()
            .as_deref(),
        Some(&b"note-two"[..])
    );
    assert!(wait(content.put_part(&tenant, &slot, 0, b"first")).unwrap());
    assert!(!wait(content.put_part(&tenant, &slot, 0, b"other")).unwrap());
    assert_eq!(wait(content.parts(&tenant, &slot)).unwrap(), vec![0]);
    assert_eq!(
        wait(content.read_part(&tenant, &slot, 0))
            .unwrap()
            .as_deref(),
        Some(&b"first"[..])
    );

    wait(content.drop_parts(&tenant, &slot)).unwrap();
    assert_eq!(
        wait(content.parts(&tenant, &slot)).unwrap(),
        Vec::<u64>::new()
    );
    assert_eq!(
        wait(content.upload_note(&tenant, &slot))
            .unwrap()
            .as_deref(),
        Some(&b"note-two"[..]),
        "the note stays when the parts go"
    );
    wait(content.drop_upload(&tenant, &slot)).unwrap();
    assert!(wait(content.upload_note(&tenant, &slot)).unwrap().is_none());

    // Errors other than "not there" are reported by each of the three.
    wait(content.note_upload(&tenant, &slot, b"note")).unwrap();
    wait(content.put_part(&tenant, &slot, 0, b"part")).unwrap();
    let uploads = uploads_dir(dir.path());
    locked(&uploads, 0o000);
    let parts = wait(content.parts(&tenant, &slot));
    let dropped_parts = wait(content.drop_parts(&tenant, &slot));
    let dropped = wait(content.drop_upload(&tenant, &slot));
    locked(&uploads, 0o755);
    assert!(matches!(parts, Err(ContentError::Io(_))), "{parts:?}");
    assert!(
        matches!(dropped_parts, Err(ContentError::Io(_))),
        "{dropped_parts:?}"
    );
    assert!(matches!(dropped, Err(ContentError::Io(_))), "{dropped:?}");
}

/// Two writers putting the same part at once: one keeps its bytes and is
/// answered `true`, the other is answered `false` and the first bytes stay.
/// A collision reported as an error, or taking the second bytes, turns
/// this red.
#[test]
fn two_writers_of_one_part_keep_the_first_bytes() {
    use engram_data::ports::BlobStore;
    let dir = tempfile::tempdir().unwrap();
    let content = Arc::new(FileContent::new(dir.path()));
    for round in 0..16_u64 {
        let slot = engram_data::ports::UploadSlot::new(&format!("{round:064x}")).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let results: Vec<bool> = std::thread::scope(|scope| {
            let handles: Vec<_> = [b"aaaa", b"bbbb"]
                .into_iter()
                .map(|bytes| {
                    let content = Arc::clone(&content);
                    let slot = slot.clone();
                    let barrier = Arc::clone(&barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        wait(content.put_part(&tenant(), &slot, 0, bytes)).unwrap()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        assert_eq!(
            results.iter().filter(|kept| **kept).count(),
            1,
            "{results:?}"
        );
        let held = wait(content.read_part(&tenant(), &slot, 0))
            .unwrap()
            .unwrap();
        assert!(held == b"aaaa" || held == b"bbbb", "{held:?}");
    }
}

/// A slot nobody touched since before a time is stale, and one touched at
/// that very time is not: the line is "before", not "at or before".
#[test]
fn a_slot_is_stale_only_before_the_time_it_was_touched() {
    use engram_data::ports::BlobStore;
    let dir = tempfile::tempdir().unwrap();
    let content = FileContent::new(dir.path());
    let tenant = tenant();
    let slot = slot();
    wait(content.note_upload(&tenant, &slot, b"note")).unwrap();

    let slot_dir = uploads_dir(dir.path()).join(slot.as_str());
    let mut last = std::fs::metadata(&slot_dir).unwrap().modified().unwrap();
    for entry in std::fs::read_dir(&slot_dir).unwrap() {
        let modified = entry.unwrap().metadata().unwrap().modified().unwrap();
        last = last.max(modified);
    }
    assert_eq!(wait(content.untouched(&tenant, last)).unwrap(), Vec::new());
    let after = last + Duration::from_nanos(1);
    assert_eq!(wait(content.untouched(&tenant, after)).unwrap(), vec![slot]);
    assert_eq!(
        wait(content.untouched(&tenant, SystemTime::UNIX_EPOCH)).unwrap(),
        Vec::new()
    );
}

/// A run left unfinished is removed with its temporary file: nothing of it
/// is left in the directory of runs.
#[test]
fn an_unfinished_run_leaves_no_file_behind() {
    use engram_data::ports::BlobStore;
    let dir = tempfile::tempdir().unwrap();
    let content = FileContent::new(dir.path());
    let tenant = tenant();
    let name = blob("b1");
    {
        let mut sink = wait(content.create(&tenant, &name)).unwrap();
        wait(sink.append(b"part of a run")).unwrap();
    }
    assert_eq!(wait(content.stored_len(&tenant, &name)).unwrap(), None);
    let left: Vec<_> = std::fs::read_dir(blobs_dir(dir.path()))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The clear bytes an earlier program kept: found when there, absent when
/// not, an error when they cannot be read, and a digest that is not
/// `sha256:` and 64 hex characters is refused by name.
#[test]
fn legacy_bytes_are_found_read_and_checked() {
    use engram_data::ports::{BlobStore, ContentError};
    let dir = tempfile::tempdir().unwrap();
    let content = FileContent::new(dir.path());
    let tenant = tenant();
    let bytes = b"the clear bytes of an earlier program";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();

    assert_eq!(wait(content.legacy_len(&tenant, &digest)).unwrap(), None);
    let missing = wait(content.legacy_read(&tenant, &digest, 0, 10));
    assert!(matches!(missing, Err(ContentError::Missing)), "{missing:?}");

    let legacy = dir.path().join("tenant-a/content/sha256");
    std::fs::create_dir_all(&legacy).unwrap();
    let file = legacy.join(&hex);
    std::fs::write(&file, bytes).unwrap();
    let size = u64::try_from(bytes.len()).unwrap();
    assert_eq!(
        wait(content.legacy_len(&tenant, &digest)).unwrap(),
        Some(size)
    );
    assert_eq!(
        wait(content.legacy_read(&tenant, &digest, 4, 8)).unwrap(),
        &bytes[4..12]
    );

    let bad = Digest::try_from(format!("sha256:{}", "g".repeat(64))).unwrap();
    let bad_len = wait(content.legacy_len(&tenant, &bad));
    assert!(
        matches!(bad_len, Err(ContentError::Corrupt(_))),
        "{bad_len:?}"
    );
    let bad_read = wait(content.legacy_read(&tenant, &bad, 0, 1));
    assert!(
        matches!(bad_read, Err(ContentError::Corrupt(_))),
        "{bad_read:?}"
    );

    // A file that cannot be read is an error, not missing bytes.
    locked(&file, 0o000);
    let unread = wait(content.legacy_read(&tenant, &digest, 0, 4));
    locked(&file, 0o644);
    assert!(matches!(unread, Err(ContentError::Io(_))), "{unread:?}");
    locked(&legacy, 0o000);
    let unlooked = wait(content.legacy_len(&tenant, &digest));
    locked(&legacy, 0o755);
    assert!(matches!(unlooked, Err(ContentError::Io(_))), "{unlooked:?}");
}

/// A blobs directory that is there and cannot be read is an error when
/// listing runs, not an empty set of runs: treating an unreadable directory
/// as empty would hide every stored run from a sweep.
#[test]
fn listing_an_unreadable_blobs_dir_is_an_error() {
    use engram_data::ports::{BlobStore, ContentError};
    let dir = tempfile::tempdir().unwrap();
    let content = FileContent::new(dir.path());
    let tenant = tenant();
    let blobs = blobs_dir(dir.path());
    std::fs::create_dir_all(&blobs).unwrap();
    locked(&blobs, 0o000);
    let listed = wait(content.list_blobs(&tenant));
    locked(&blobs, 0o755);
    assert!(matches!(listed, Err(ContentError::Io(_))), "{listed:?}");
}
