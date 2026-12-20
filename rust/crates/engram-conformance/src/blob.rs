//! The content backend port's conformance cases: what any store of sealed
//! runs and upload slots must do, whatever it is built on.
//!
//! Property guarded: runs are written whole and read back by offset, a
//! missing run is named as missing rather than answered with nothing, a
//! slot keeps its note and its parts until asked to drop them, and a
//! part written twice keeps the first bytes.
//!
//! Each case is a function over the port and gets a backend of its own,
//! holding nothing.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]
#![expect(
    clippy::missing_assert_message,
    reason = "each case is one test: its name and the two values shown say what failed"
)]

use std::time::{Duration, SystemTime};

use engram_contract::TenantId;
use engram_data::ports::{BlobId, BlobStore, ContentError, UploadSlot};

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn blob(name: &str) -> BlobId {
    BlobId::new(name).unwrap()
}

fn slot(name: u64) -> UploadSlot {
    UploadSlot::new(&format!("{name:064x}")).unwrap()
}

/// A run written in pieces reads back what was written, at any offset and
/// length, and a run that is not there is absent, not an error; removing
/// it removes it, and removing what is not there changes nothing.
pub async fn a_run_reads_back_and_a_missing_one_is_absent(blobs: &dyn BlobStore) {
    let tenant = tenant();
    let name = blob("b1");
    assert_eq!(blobs.stored_len(&tenant, &name).await.unwrap(), None);
    let missing = blobs.read_at(&tenant, &name, 0, 10).await;
    assert!(matches!(missing, Err(ContentError::Missing)), "{missing:?}");

    let mut sink = blobs.create(&tenant, &name).await.unwrap();
    sink.append(b"hello ").await.unwrap();
    sink.append(b"world").await.unwrap();
    sink.finish().await.unwrap();
    assert_eq!(blobs.stored_len(&tenant, &name).await.unwrap(), Some(11));
    assert_eq!(blobs.read_at(&tenant, &name, 0, 5).await.unwrap(), b"hello");
    assert_eq!(
        blobs.read_at(&tenant, &name, 3, 100).await.unwrap(),
        b"lo world"
    );

    blobs.remove(&tenant, &name).await.unwrap();
    assert_eq!(blobs.stored_len(&tenant, &name).await.unwrap(), None);
    blobs.remove(&tenant, &name).await.unwrap();
}

/// Listing a tenant's runs returns each finished run with its write time,
/// in name order, and stops returning one once it is removed.
pub async fn listing_runs_names_each_finished_run_until_removed(blobs: &dyn BlobStore) {
    let tenant = tenant();
    assert_eq!(blobs.list_blobs(&tenant).await.unwrap(), Vec::new());

    let first = blob("b1");
    let second = blob("b2");
    for (name, bytes) in [(&second, b"two".as_slice()), (&first, b"one".as_slice())] {
        let mut sink = blobs.create(&tenant, name).await.unwrap();
        sink.append(bytes).await.unwrap();
        sink.finish().await.unwrap();
    }
    // An unfinished sink is not listed.
    let unfinished = blob("b3");
    let mut open = blobs.create(&tenant, &unfinished).await.unwrap();
    open.append(b"part").await.unwrap();

    let listed = blobs.list_blobs(&tenant).await.unwrap();
    let names: Vec<&str> = listed.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(names, vec!["b1", "b2"]);
    drop(open);

    blobs.remove(&tenant, &first).await.unwrap();
    let listed = blobs.list_blobs(&tenant).await.unwrap();
    let names: Vec<&str> = listed.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(names, vec!["b2"]);
}

/// A slot keeps its note and its parts: the note is replaced when kept
/// again, a part is kept once and only its own bytes are answered as kept,
/// dropping the parts keeps the note, dropping the slot removes both, and
/// asking about a slot that is not there is answered as empty.
pub async fn a_slot_keeps_its_note_and_drops_its_parts_and_whole_self(blobs: &dyn BlobStore) {
    let tenant = tenant();
    let slot = slot(1);
    assert_eq!(
        blobs.parts(&tenant, &slot).await.unwrap(),
        Vec::<u64>::new()
    );
    assert_eq!(blobs.read_part(&tenant, &slot, 0).await.unwrap(), None);
    assert!(blobs.upload_note(&tenant, &slot).await.unwrap().is_none());
    blobs.drop_parts(&tenant, &slot).await.unwrap();
    blobs.drop_upload(&tenant, &slot).await.unwrap();

    blobs
        .note_upload(&tenant, &slot, b"note-one")
        .await
        .unwrap();
    assert_eq!(
        blobs.upload_note(&tenant, &slot).await.unwrap().as_deref(),
        Some(&b"note-one"[..])
    );
    blobs
        .note_upload(&tenant, &slot, b"note-two")
        .await
        .unwrap();
    assert_eq!(
        blobs.upload_note(&tenant, &slot).await.unwrap().as_deref(),
        Some(&b"note-two"[..])
    );
    assert!(blobs.put_part(&tenant, &slot, 0, b"first").await.unwrap());
    assert!(!blobs.put_part(&tenant, &slot, 0, b"other").await.unwrap());
    assert_eq!(blobs.parts(&tenant, &slot).await.unwrap(), vec![0]);
    assert_eq!(
        blobs.read_part(&tenant, &slot, 0).await.unwrap().as_deref(),
        Some(&b"first"[..])
    );

    blobs.drop_parts(&tenant, &slot).await.unwrap();
    assert_eq!(
        blobs.parts(&tenant, &slot).await.unwrap(),
        Vec::<u64>::new()
    );
    assert_eq!(
        blobs.upload_note(&tenant, &slot).await.unwrap().as_deref(),
        Some(&b"note-two"[..])
    );
    blobs.drop_upload(&tenant, &slot).await.unwrap();
    assert!(blobs.upload_note(&tenant, &slot).await.unwrap().is_none());
}

/// A slot is stale only when nobody touched it since before a time: before
/// everything it is not stale, from before long ago it is, and a slot that
/// was dropped is no longer named.
pub async fn a_slot_is_stale_only_before_it_was_touched(blobs: &dyn BlobStore) {
    let tenant = tenant();
    let slot = slot(2);
    blobs.note_upload(&tenant, &slot, b"note").await.unwrap();
    assert_eq!(
        blobs
            .untouched(&tenant, SystemTime::UNIX_EPOCH)
            .await
            .unwrap(),
        Vec::new()
    );
    let later = SystemTime::now() + Duration::from_secs(3600);
    assert_eq!(
        blobs.untouched(&tenant, later).await.unwrap(),
        vec![slot.clone()]
    );
    blobs.drop_upload(&tenant, &slot).await.unwrap();
    assert_eq!(blobs.untouched(&tenant, later).await.unwrap(), Vec::new());
}
