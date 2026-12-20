//! The content role behind the data plane: the media facade over the file
//! backend runs the digest-level conformance suite, and a few cases about
//! the files it keeps.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_conformance::wait;
use engram_contract::{Digest, ItemId, Position, TenantId};
use std::path::{Path, PathBuf};
use std::time::Duration;

use engram_data::backup::{CheckError, Run, check_run};
use engram_data::chunks::{CHUNK_BYTES, HEADER_BYTES, TAG_BYTES};
use engram_data::keyring::{Keyring, KeyringError};
use engram_data::keys;
use engram_data::media::{Media, blobs_by_digest};
use engram_data::ports::{
    Begun, BlobId, ContentError, ContentStore, KeySubject, StateStore, UploadId, UploadLimits,
    Write,
};
use engram_store_fs::{FileContent, FileKeys, FileState};
use tempfile::TempDir;

fn limits(part_bytes: u64) -> UploadLimits {
    UploadLimits {
        part_bytes,
        total_bytes: 4096,
        kept_for: Duration::from_secs(3600),
    }
}

/// A media facade in a directory of its own, for one case. Its parts are
/// small, so a case that sends three of them sends a few dozen bytes.
fn facade(dir: &Path, limits: UploadLimits) -> Media {
    Media::new(
        std::sync::Arc::new(FileContent::new(dir)),
        engram_conformance::master::keyring(std::sync::Arc::new(FileKeys::new(dir))),
        std::sync::Arc::new(FileState::new(dir)),
        limits,
    )
}

fn fresh() -> (Media, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let media = facade(dir.path(), limits(16));
    (media, dir)
}

engram_conformance::content_port!(tests; fresh());

/// A media facade and the keyring it uses, so a case can look at the keys.
fn shared(dir: &Path, limits: UploadLimits) -> (Media, std::sync::Arc<Keyring>) {
    let keyring = engram_conformance::master::keyring(std::sync::Arc::new(FileKeys::new(dir)));
    let media = Media::new(
        std::sync::Arc::new(FileContent::new(dir)),
        std::sync::Arc::clone(&keyring),
        std::sync::Arc::new(FileState::new(dir)),
        limits,
    );
    (media, keyring)
}

/// Reading about a digest no write has touched creates nothing: without a
/// tenant key, no upload note can exist, so every read answers an absence.
#[test]
fn a_read_does_not_make_the_tenant_key() {
    let dir = tempfile::tempdir().unwrap();
    let (content, keyring) = shared(dir.path(), limits(16));
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let digest = Digest::try_from(format!("sha256:{}", "0".repeat(64))).unwrap();
    assert_eq!(wait(content.size(&tenant, &digest)).unwrap(), None);
    assert!(!wait(content.has(&tenant, &digest, 0)).unwrap());
    let read = wait(content.read_range(&tenant, &digest, 0, 0));
    assert!(matches!(read, Err(ContentError::Missing)), "{read:?}");
    let verified = wait(content.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Missing)),
        "{verified:?}"
    );
    let made = wait(keyring.content_key(&tenant, &KeySubject::Tenant));
    assert!(matches!(made, Err(KeyringError::Missing(_))), "{made:?}");
}

/// A completed upload whose run key was destroyed by an erasure reads as
/// absent, not as an I/O failure from a live upload note.
#[test]
fn a_destroyed_run_key_reads_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let (content, keyring) = shared(dir.path(), limits(16));
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"a run whose key is erased";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    wait(content.put(&tenant, &digest, bytes)).unwrap();
    let file = blob_file(dir.path());
    let blob = BlobId::new(file.file_name().unwrap().to_str().unwrap()).unwrap();
    wait(keyring.destroy(&tenant, &[KeySubject::Blob(blob)], Position::from(9u64))).unwrap();
    assert_eq!(wait(content.size(&tenant, &digest)).unwrap(), None);
    assert!(!wait(content.has(&tenant, &digest, 39)).unwrap());
    let read = wait(content.read_range(&tenant, &digest, 0, 3));
    assert!(matches!(read, Err(ContentError::Missing)), "{read:?}");
    let verified = wait(content.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Missing)),
        "{verified:?}"
    );
}

/// The one stored run of a tenant's content directory.
fn blob_file(dir: &Path) -> PathBuf {
    let mut names = std::fs::read_dir(dir.join("tenant-a/content/blobs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names.len(), 1, "one run: {names:?}");
    names.pop().unwrap()
}

/// Bytes changed on disk after they were stored are named as corrupt by
/// `verify` and by a read of the chunk they lie in, and a `put` of the
/// right bytes over them does not pass them off as stored. Trusting the
/// file name turns this red.
#[test]
fn bytes_changed_on_disk_are_named_as_corrupt() {
    let (content, dir) = fresh();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"the bytes as they were stored";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    wait(content.put(&tenant, &digest, bytes)).unwrap();

    let file = blob_file(dir.path());
    let mut stored = std::fs::read(&file).unwrap();
    let last = stored.len() - 1;
    stored[last] ^= 1;
    std::fs::write(&file, &stored).unwrap();
    let verified = wait(content.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Corrupt(_))),
        "{verified:?}"
    );
    let range = wait(content.read_range(&tenant, &digest, 0, 10));
    assert!(matches!(range, Err(ContentError::Corrupt(_))), "{range:?}");
    let again = wait(content.put(&tenant, &digest, bytes));
    assert!(matches!(again, Err(ContentError::Corrupt(_))), "{again:?}");
}

/// An upload id is a name this data plane made, and only such a name
/// reaches the disk. Any other string, whatever it looks like, names no
/// upload: nothing is read, written or removed for it. Using the id as a
/// path without checking it turns this red.
#[test]
fn an_id_this_store_did_not_make_names_no_upload() {
    let (content, dir) = fresh();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"sixteen bytes!!!sixteen bytes!!!and a tail";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let size = u64::try_from(bytes.len()).unwrap();
    let Begun::InProgress(upload) = wait(content.begin_upload(&tenant, &digest, size)).unwrap()
    else {
        panic!("nothing was stored yet");
    };
    assert_eq!(upload.id.as_str(), format!("{hex}-{size}"));
    // Something in the content directory that a careless join reaches.
    let outside = dir.path().join("tenant-a/content/keep");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("note"), br#"{"part_bytes":16}"#).unwrap();

    let upper = hex.to_uppercase();
    let strangers = [
        "../keep".to_owned(),
        "..".to_owned(),
        String::new(),
        hex.clone(),
        format!("{hex}-"),
        format!("{hex}-0{size}"),
        format!("{hex}-{size}x"),
        format!("{upper}-{size}"),
        format!("{}-{size}", &hex[1..]),
        format!("{hex}/-{size}"),
    ];
    for name in strangers {
        let id = UploadId::new(name.clone());
        let asked = wait(content.upload(&tenant, &id));
        assert!(
            matches!(asked, Err(ContentError::UploadNotFound)),
            "{name:?}: {asked:?}"
        );
        let part = wait(content.put_part(&tenant, &id, 0, &bytes[..16]));
        assert!(
            matches!(part, Err(ContentError::UploadNotFound)),
            "{name:?}: {part:?}"
        );
        let completed = wait(content.complete_upload(&tenant, &id));
        assert!(
            matches!(completed, Err(ContentError::UploadNotFound)),
            "{name:?}: {completed:?}"
        );
        assert!(wait(content.abort_upload(&tenant, &id)).is_ok(), "{name:?}");
    }
    assert!(outside.join("note").is_file(), "left alone");
    assert_eq!(wait(content.upload(&tenant, &upload.id)).unwrap(), upload);
}

/// A slot's note that does not open is named as corrupt rather than taken
/// for an upload or for no upload. Reading it as JSON without checking the
/// seal turns this red.
#[test]
fn an_upload_whose_note_does_not_open_is_named_as_corrupt() {
    let (content, dir) = fresh();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"some bytes to send in parts, more than one part";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let size = u64::try_from(bytes.len()).unwrap();
    let Begun::InProgress(upload) = wait(content.begin_upload(&tenant, &digest, size)).unwrap()
    else {
        panic!("nothing was stored yet");
    };
    let mut notes: Vec<PathBuf> = std::fs::read_dir(dir.path().join("tenant-a/content/uploads"))
        .unwrap()
        .map(|entry| entry.unwrap().path().join("note"))
        .collect();
    notes.sort();
    assert_eq!(notes.len(), 1);
    let mut note = std::fs::read(&notes[0]).unwrap();
    let last = note.len() - 1;
    note[last] ^= 1;
    std::fs::write(&notes[0], &note).unwrap();
    let asked = wait(content.upload(&tenant, &upload.id));
    assert!(matches!(asked, Err(ContentError::Corrupt(_))), "{asked:?}");
    let again = wait(content.begin_upload(&tenant, &digest, size));
    assert!(matches!(again, Err(ContentError::Corrupt(_))), "{again:?}");
}

/// An upload keeps the cut it was begun with: a store reopened with
/// another part size goes on with the parts as they were declared.
/// Cutting a resumed upload by the current bound turns this red.
#[test]
fn a_resumed_upload_keeps_its_part_size() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes: Vec<u8> = (0..40_u8).collect();
    let hex = engram_data::record::sha256_hex(&bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();

    let first = facade(dir.path(), limits(16));
    let Begun::InProgress(upload) = wait(first.begin_upload(&tenant, &digest, 40)).unwrap() else {
        panic!("nothing was stored yet");
    };
    wait(first.put_part(&tenant, &upload.id, 0, &bytes[..16])).unwrap();

    let reopened = facade(dir.path(), limits(32));
    let Begun::InProgress(resumed) = wait(reopened.begin_upload(&tenant, &digest, 40)).unwrap()
    else {
        panic!("the upload was in progress");
    };
    assert_eq!((resumed.part_bytes, resumed.received), (16, vec![0]));
    wait(reopened.put_part(&tenant, &resumed.id, 1, &bytes[16..32])).unwrap();
    wait(reopened.put_part(&tenant, &resumed.id, 2, &bytes[32..])).unwrap();
    wait(reopened.complete_upload(&tenant, &resumed.id)).unwrap();
    assert_eq!(
        wait(reopened.read_range(&tenant, &digest, 0, 39)).unwrap(),
        bytes
    );
    let slots: Vec<_> = std::fs::read_dir(dir.path().join("tenant-a/content/uploads"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(
        slots.len(),
        1,
        "the completed slot stays for a record to cite"
    );
    let parts: Vec<_> = std::fs::read_dir(&slots[0])
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(parts, vec![std::ffi::OsString::from("note")]);
}

/// What cannot be read is an error, not an absence: a run, a slot's note
/// and the uploads directory that are there and unreadable are each
/// reported, where the same thing missing is answered as missing. Treating
/// every failure to read as "not there" turns this red.
#[test]
fn what_cannot_be_read_is_an_error_not_an_absence() {
    use std::os::unix::fs::PermissionsExt;
    let (content, dir) = fresh();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let locked = |path: &std::path::Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };

    let stored = b"bytes that are stored";
    let hex = engram_data::record::sha256_hex(stored);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    wait(content.put(&tenant, &digest, stored)).unwrap();
    let file = blob_file(dir.path());
    locked(&file, 0o000);
    let verified = wait(content.verify(&tenant, &digest));
    locked(&file, 0o644);
    assert!(matches!(verified, Err(ContentError::Io(_))), "{verified:?}");

    let sending = b"bytes that are being sent in parts, three of them";
    let sending_hex = engram_data::record::sha256_hex(sending);
    let sending_digest = Digest::try_from(format!("sha256:{sending_hex}")).unwrap();
    let size = u64::try_from(sending.len()).unwrap();
    let Begun::InProgress(upload) =
        wait(content.begin_upload(&tenant, &sending_digest, size)).unwrap()
    else {
        panic!("nothing was stored yet");
    };
    let uploads = dir.path().join("tenant-a/content/uploads");
    let notes: Vec<_> = std::fs::read_dir(&uploads)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("note"))
        .collect();
    for note in &notes {
        locked(note, 0o000);
    }
    let asked = wait(content.upload(&tenant, &upload.id));
    for note in &notes {
        locked(note, 0o644);
    }
    assert!(matches!(asked, Err(ContentError::Io(_))), "{asked:?}");

    // A part that is there and cannot be read is not taken for a part that
    // has not arrived: it is not written over.
    wait(content.put_part(&tenant, &upload.id, 0, &sending[..16])).unwrap();
    let part = std::fs::read_dir(&uploads)
        .unwrap()
        .map(|entry| entry.unwrap().path().join("part-0"))
        .find(|path| path.is_file())
        .unwrap();
    locked(&part, 0o000);
    let resent = wait(content.put_part(&tenant, &upload.id, 0, &sending[..16]));
    locked(&part, 0o644);
    assert!(matches!(resent, Err(ContentError::Io(_))), "{resent:?}");

    locked(&uploads, 0o000);
    let far = std::time::SystemTime::now() + Duration::from_secs(1 << 32);
    let swept = wait(content.expire_uploads(&tenant, far));
    locked(&uploads, 0o755);
    assert!(matches!(swept, Err(ContentError::Io(_))), "{swept:?}");
    // A file among the uploads is nobody's upload: the sweep leaves it.
    std::fs::write(uploads.join("stray"), b"not an upload").unwrap();
    assert_eq!(wait(content.expire_uploads(&tenant, far)).unwrap(), 1);
    assert!(uploads.join("stray").is_file());
}

/// A store told to keep uploads for longer than a clock can count keeps
/// them: the sweep neither drops them nor fails. Adding the time to keep to
/// the time last touched without a bound turns this red, by a panic.
#[test]
fn uploads_kept_for_ever_are_never_swept() {
    let dir = tempfile::tempdir().unwrap();
    let limits = UploadLimits {
        part_bytes: 16,
        total_bytes: 4096,
        kept_for: Duration::MAX,
    };
    let content = facade(dir.path(), limits);
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"bytes of an upload that is never finished";
    let digest =
        Digest::try_from(format!("sha256:{}", engram_data::record::sha256_hex(bytes))).unwrap();
    let size = u64::try_from(bytes.len()).unwrap();
    let Begun::InProgress(upload) = wait(content.begin_upload(&tenant, &digest, size)).unwrap()
    else {
        panic!("nothing was stored yet");
    };
    let far = std::time::SystemTime::now() + Duration::from_secs(1 << 32);
    assert_eq!(wait(content.expire_uploads(&tenant, far)).unwrap(), 0);
    assert_eq!(wait(content.upload(&tenant, &upload.id)).unwrap(), upload);
}

/// The bytes kept on disk are sealed runs: no clear stretch of the original
/// and no hex of its digest appears in the content directory or the upload
/// area after the upload completes.
#[test]
fn the_content_directory_holds_no_clear_bytes_and_no_digest() {
    let (content, dir) = fresh();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"a distinctive stretch of bytes that a scan would find in the clear";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let size = u64::try_from(bytes.len()).unwrap();
    let Begun::InProgress(upload) = wait(content.begin_upload(&tenant, &digest, size)).unwrap()
    else {
        panic!("nothing was stored yet");
    };
    // Send it in parts, checking the slot while it is still open.
    for (part, chunk) in bytes.chunks(16).enumerate() {
        let part = u64::try_from(part).unwrap();
        wait(content.put_part(&tenant, &upload.id, part, chunk)).unwrap();
        if part == 0 {
            let mid = dir.path().join("tenant-a/content/uploads");
            for entry in std::fs::read_dir(&mid).unwrap() {
                for file in std::fs::read_dir(entry.unwrap().path()).unwrap() {
                    let file = file.unwrap().path();
                    if file.is_file() {
                        let held = std::fs::read(&file).unwrap();
                        assert!(!contains(&held, bytes), "{}: clear bytes", file.display());
                        assert!(
                            !contains(&held, hex.as_bytes()),
                            "{}: digest",
                            file.display()
                        );
                    }
                }
            }
        }
    }
    wait(content.complete_upload(&tenant, &upload.id)).unwrap();
    let mut pending = vec![dir.path().join("tenant-a/content")];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let held = std::fs::read(&path).unwrap();
                assert!(!contains(&held, bytes), "{}: clear bytes", path.display());
                assert!(
                    !contains(&held, hex.as_bytes()),
                    "{}: digest",
                    path.display()
                );
                assert!(
                    !contains(&held, bytes[..16].as_ref()),
                    "{}: clear stretch",
                    path.display()
                );
            }
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// A run of `chunks` chunks plus a short tail, stored in a fresh directory
/// that keeps objects up to a megabyte.
fn multi_chunk(chunks: usize) -> (Media, TempDir, TenantId, Digest, PathBuf, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let media = facade(
        dir.path(),
        UploadLimits {
            part_bytes: 65_536,
            total_bytes: 1 << 22,
            kept_for: Duration::from_secs(3600),
        },
    );
    let one_chunk = usize::try_from(CHUNK_BYTES).unwrap();
    let size = one_chunk * chunks + 100;
    let bytes: Vec<u8> = (0..size)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let digest = Digest::try_from(format!(
        "sha256:{}",
        engram_data::record::sha256_hex(&bytes)
    ))
    .unwrap();
    wait(media.put(&tenant, &digest, &bytes)).unwrap();
    let file = blob_file(dir.path());
    (media, dir, tenant, digest, file, bytes)
}

/// One byte changed inside a chunk fails that chunk when it is opened; the
/// other chunks still read, and the whole check fails. Opening the whole
/// run for a range, or trusting the stored bytes, turns this red.
#[test]
fn a_changed_byte_fails_only_the_chunk_it_lies_in() {
    let (media, _dir, tenant, digest, file, bytes) = multi_chunk(3);
    let size = u64::try_from(bytes.len()).unwrap();
    wait(media.verify(&tenant, &digest)).unwrap();
    let all = wait(media.read_range(&tenant, &digest, 0, size - 1)).unwrap();
    assert_eq!(all, bytes);

    let mut stored = std::fs::read(&file).unwrap();
    let header = usize::try_from(HEADER_BYTES).unwrap();
    let one_chunk = usize::try_from(CHUNK_BYTES + TAG_BYTES).unwrap();
    let chunk = header + one_chunk + 5;
    stored[chunk] ^= 1;
    std::fs::write(&file, &stored).unwrap();

    let first = CHUNK_BYTES;
    assert_eq!(
        wait(media.read_range(&tenant, &digest, 0, first - 1)).unwrap(),
        bytes[..usize::try_from(first).unwrap()]
    );
    let last_start = 2 * CHUNK_BYTES;
    assert_eq!(
        wait(media.read_range(&tenant, &digest, last_start, size - 1)).unwrap(),
        bytes[usize::try_from(last_start).unwrap()..]
    );
    let broken = wait(media.read_range(&tenant, &digest, first, first + 10));
    assert!(
        matches!(broken, Err(ContentError::Corrupt(_))),
        "{broken:?}"
    );
    let verified = wait(media.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Corrupt(_))),
        "{verified:?}"
    );
}

/// A run cut short at its end fails to open the chunks that lost bytes, by
/// name; the earlier chunks still read. Reading what is there, or checking
/// only the header, turns this red.
#[test]
fn a_run_cut_short_at_its_end_fails_to_open_its_tail() {
    let (media, _dir, tenant, digest, file, bytes) = multi_chunk(2);
    let size = u64::try_from(bytes.len()).unwrap();
    let stored = std::fs::read(&file).unwrap();
    std::fs::write(&file, &stored[..stored.len() - 1]).unwrap();

    let first_end = CHUNK_BYTES - 1;
    assert_eq!(
        wait(media.read_range(&tenant, &digest, 0, first_end)).unwrap(),
        bytes[..usize::try_from(CHUNK_BYTES).unwrap()]
    );
    let tail = wait(media.read_range(&tenant, &digest, CHUNK_BYTES, size - 1));
    assert!(matches!(tail, Err(ContentError::Corrupt(_))), "{tail:?}");
    let verified = wait(media.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Corrupt(_))),
        "{verified:?}"
    );
}

/// Two chunks of one run swapped fail to open either of them, by name; a
/// third chunk still reads, and the whole check fails. Taking a chunk by
/// its place without checking the nonce and binding turns this red.
#[test]
fn two_swapped_chunks_fail_to_open() {
    let (media, _dir, tenant, digest, file, bytes) = multi_chunk(3);
    let size = u64::try_from(bytes.len()).unwrap();
    let mut stored = std::fs::read(&file).unwrap();
    let chunk = usize::try_from(CHUNK_BYTES + TAG_BYTES).unwrap();
    let header = usize::try_from(HEADER_BYTES).unwrap();
    let first: Vec<u8> = stored[header..header + chunk].to_vec();
    let second: Vec<u8> = stored[header + chunk..header + 2 * chunk].to_vec();
    stored[header..header + chunk].copy_from_slice(&second);
    stored[header + chunk..header + 2 * chunk].copy_from_slice(&first);
    std::fs::write(&file, &stored).unwrap();

    let one = wait(media.read_range(&tenant, &digest, 0, 10));
    assert!(matches!(one, Err(ContentError::Corrupt(_))), "{one:?}");
    let two = wait(media.read_range(&tenant, &digest, CHUNK_BYTES, CHUNK_BYTES + 10));
    assert!(matches!(two, Err(ContentError::Corrupt(_))), "{two:?}");
    let three_start = 2 * CHUNK_BYTES;
    assert_eq!(
        wait(media.read_range(&tenant, &digest, three_start, size - 1)).unwrap(),
        bytes[usize::try_from(three_start).unwrap()..]
    );
    let verified = wait(media.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Corrupt(_))),
        "{verified:?}"
    );
}

async fn send_all(
    content: &Media,
    tenant: &TenantId,
    digest: &Digest,
    bytes: &[u8],
) -> Result<(), ContentError> {
    let size = u64::try_from(bytes.len()).unwrap();
    let Begun::InProgress(upload) = content.begin_upload(tenant, digest, size).await? else {
        return Ok(());
    };
    for (part, chunk) in bytes.chunks(16).enumerate() {
        let part = u64::try_from(part).unwrap();
        content.put_part(tenant, &upload.id, part, chunk).await?;
    }
    content.complete_upload(tenant, &upload.id).await
}

/// Two uploads of the same bytes at the same time end in one run that reads
/// back whole. One upload's note or parts overwriting or locking out the
/// other's turns this red.
#[test]
fn two_uploads_of_the_same_bytes_at_once_end_with_one_run() {
    let (content, dir) = fresh();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"the same bytes sent twice at once, more than three parts";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let (one, two) = std::thread::scope(|scope| {
        let first = scope.spawn(|| wait(send_all(&content, &tenant, &digest, bytes)));
        let second = scope.spawn(|| wait(send_all(&content, &tenant, &digest, bytes)));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(one.is_ok(), "{one:?}");
    assert!(two.is_ok(), "{two:?}");
    let end = u64::try_from(bytes.len() - 1).unwrap();
    assert_eq!(
        wait(content.read_range(&tenant, &digest, 0, end)).unwrap(),
        bytes
    );
    let blobs = std::fs::read_dir(dir.path().join("tenant-a/content/blobs"))
        .unwrap()
        .count();
    assert_eq!(blobs, 1, "one run holds the bytes");
}

/// Bytes an earlier program kept in the clear under their digest read as
/// they always did: size, verify, ranges, the whole put, and no run named.
#[test]
fn an_earlier_clear_run_reads_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"the bytes an earlier program kept in the clear";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let legacy = dir.path().join("tenant-a/content/sha256");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join(&hex), bytes).unwrap();

    let content = facade(dir.path(), limits(16));
    let size = u64::try_from(bytes.len()).unwrap();
    assert_eq!(wait(content.size(&tenant, &digest)).unwrap(), Some(size));
    assert!(wait(content.has(&tenant, &digest, size)).unwrap());
    wait(content.verify(&tenant, &digest)).unwrap();
    assert_eq!(
        wait(content.read_range(&tenant, &digest, 3, size - 1)).unwrap(),
        &bytes[3..]
    );
    assert_eq!(wait(content.blob_of(&tenant, &digest)).unwrap(), None);
    assert_eq!(
        wait(content.begin_upload(&tenant, &digest, size)).unwrap(),
        Begun::Exists
    );
    wait(content.put(&tenant, &digest, bytes)).unwrap();
    assert_eq!(wait(content.size(&tenant, &digest)).unwrap(), Some(size));
}

/// Legacy bytes changed on disk are named as corrupt by verify, by a range
/// read and by a put of the right bytes over them.
#[test]
fn a_changed_legacy_byte_is_named_as_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"the bytes an earlier program kept in the clear";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let legacy = dir.path().join("tenant-a/content/sha256");
    std::fs::create_dir_all(&legacy).unwrap();
    let mut changed = bytes.to_vec();
    changed[0] ^= 1;
    std::fs::write(legacy.join(&hex), &changed).unwrap();

    let content = facade(dir.path(), limits(16));
    let size = u64::try_from(bytes.len()).unwrap();
    let verified = wait(content.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Corrupt(_))),
        "{verified:?}"
    );
    let range = wait(content.read_range(&tenant, &digest, 0, 5));
    assert!(matches!(range, Err(ContentError::Corrupt(_))), "{range:?}");
    let again = wait(content.put(&tenant, &digest, bytes));
    assert!(matches!(again, Err(ContentError::Corrupt(_))), "{again:?}");
    assert_eq!(wait(content.size(&tenant, &digest)).unwrap(), Some(size));
}

/// Current state names each committed digest's run, and only those: the
/// list of runs for commands that walk what is stored.
#[test]
fn blobs_by_digest_names_every_run_the_state_holds() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let states = std::sync::Arc::new(FileState::new(dir.path()));
    let digest_a = Digest::try_from(format!("sha256:{}", "aa".repeat(32))).unwrap();
    let digest_b = Digest::try_from(format!("sha256:{}", "bb".repeat(32))).unwrap();
    let entry = |blob: &str, size: u64| {
        serde_json::to_vec(&serde_json::json!({
            "blob": blob,
            "size": size,
        }))
        .unwrap()
    };
    let writes = vec![
        Write::Put(keys::raw(digest_a.as_str()), entry("bone", 10)),
        Write::Put(keys::raw(digest_b.as_str()), entry("btwo", 20)),
    ];
    wait(states.apply(
        &tenant,
        engram_contract::Position::from(1),
        engram_contract::Position::from(1),
        &writes,
    ))
    .unwrap();
    let media = Media::new(
        std::sync::Arc::new(FileContent::new(dir.path())),
        engram_conformance::master::keyring(std::sync::Arc::new(FileKeys::new(dir.path()))),
        states,
        limits(16),
    );
    let found = wait(blobs_by_digest(&media, &tenant)).unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[digest_a.as_str()].as_str(), "bone");
    assert_eq!(found[digest_b.as_str()].as_str(), "btwo");
}

/// An upload id with the right digest but another size names no upload:
/// its parts, completion and question all answer not found.
#[test]
fn an_upload_id_with_another_size_names_no_upload() {
    let (content, _dir) = fresh();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"an upload whose id is asked with other sizes than its own";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let size = u64::try_from(bytes.len()).unwrap();
    let Begun::InProgress(upload) = wait(content.begin_upload(&tenant, &digest, size)).unwrap()
    else {
        panic!("nothing was stored yet");
    };
    for (part, chunk) in bytes.chunks(16).enumerate() {
        let part = u64::try_from(part).unwrap();
        wait(content.put_part(&tenant, &upload.id, part, chunk)).unwrap();
    }
    for wrong in [
        UploadId::new(format!("{hex}-{}", size + 1)),
        UploadId::new(format!("{}-{size}", "00".repeat(32))),
    ] {
        let asked = wait(content.upload(&tenant, &wrong));
        assert!(
            matches!(asked, Err(ContentError::UploadNotFound)),
            "{asked:?}"
        );
        let part = wait(content.put_part(&tenant, &wrong, 0, &bytes[..16]));
        assert!(
            matches!(part, Err(ContentError::UploadNotFound)),
            "{part:?}"
        );
        let completed = wait(content.complete_upload(&tenant, &wrong));
        assert!(
            matches!(completed, Err(ContentError::UploadNotFound)),
            "{completed:?}"
        );
    }
}

/// An upload longer than one chunk seals every chunk it receives, and the
/// completed run reads back whole.
#[test]
fn an_upload_longer_than_a_chunk_keeps_every_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let media = facade(
        dir.path(),
        UploadLimits {
            part_bytes: CHUNK_BYTES,
            total_bytes: 1 << 22,
            kept_for: Duration::from_secs(3600),
        },
    );
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let size = usize::try_from(CHUNK_BYTES).unwrap() + 100;
    let bytes: Vec<u8> = (0..size)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    let digest = Digest::try_from(format!(
        "sha256:{}",
        engram_data::record::sha256_hex(&bytes)
    ))
    .unwrap();
    let len = u64::try_from(bytes.len()).unwrap();
    let Begun::InProgress(upload) = wait(media.begin_upload(&tenant, &digest, len)).unwrap() else {
        panic!("nothing was stored yet");
    };
    wait(media.put_part(&tenant, &upload.id, 0, &bytes[..size - 100])).unwrap();
    wait(media.put_part(&tenant, &upload.id, 1, &bytes[size - 100..])).unwrap();
    wait(media.complete_upload(&tenant, &upload.id)).unwrap();
    assert_eq!(
        wait(media.read_range(&tenant, &digest, 0, len - 1)).unwrap(),
        bytes
    );
    wait(media.verify(&tenant, &digest)).unwrap();
    assert!(wait(media.blob_of(&tenant, &digest)).unwrap().is_some());
}

/// A run with bytes beyond the length its chunks declare is corrupt, not a
/// valid run whose tail is ignored.
#[test]
fn a_run_with_bytes_beyond_its_length_is_corrupt() {
    let (media, _dir, tenant, digest, file, _bytes) = multi_chunk(1);
    let mut stored = std::fs::read(&file).unwrap();
    stored.push(0);
    std::fs::write(&file, &stored).unwrap();
    let verified = wait(media.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Corrupt(_))),
        "{verified:?}"
    );
}

/// An earlier clear run longer than one chunk is hashed whole, not checked
/// on its first chunk alone.
#[test]
fn an_earlier_clear_run_longer_than_a_chunk_verifies_whole() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let size = usize::try_from(CHUNK_BYTES).unwrap() + 100;
    let bytes: Vec<u8> = (0..size)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    let hex = engram_data::record::sha256_hex(&bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let legacy = dir.path().join("tenant-a/content/sha256");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join(&hex), &bytes).unwrap();
    let content = facade(dir.path(), limits(16));
    wait(content.verify(&tenant, &digest)).unwrap();
    let len = u64::try_from(bytes.len()).unwrap();
    assert_eq!(
        wait(content.read_range(&tenant, &digest, 0, len - 1)).unwrap(),
        bytes
    );
}

/// An earlier clear run holding bytes past the size its version cites is
/// corrupt to a restore's check, even when the bytes up to that size are
/// the ones the digest names.
#[test]
fn an_earlier_clear_run_longer_than_its_version_says_is_corrupt() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let size = usize::try_from(CHUNK_BYTES).unwrap();
    let bytes: Vec<u8> = (0..size)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect();
    let hex = engram_data::record::sha256_hex(&bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let legacy = dir.path().join("tenant-a/content/sha256");
    std::fs::create_dir_all(&legacy).unwrap();
    let mut stored = bytes.clone();
    stored.extend_from_slice(b"bytes past the run's end");
    std::fs::write(legacy.join(&hex), &stored).unwrap();
    let blobs = FileContent::new(dir.path());
    let keyring =
        engram_conformance::master::keyring(std::sync::Arc::new(FileKeys::new(dir.path())));
    let run = Run {
        item: ItemId::try_from("i1").unwrap(),
        version: 1,
        blob: None,
        digest,
        size: CHUNK_BYTES,
    };
    let checked = wait(check_run(&blobs, &keyring, &tenant, &run));
    assert!(
        matches!(checked, Err(CheckError::ContentCorrupt(_))),
        "{checked:?}"
    );
    std::fs::write(legacy.join(&hex), &bytes).unwrap();
    wait(check_run(&blobs, &keyring, &tenant, &run)).unwrap();
}

/// A run current state names is found without its upload note, and its blob
/// is the one current state gives.
#[test]
fn a_committed_run_is_found_after_its_upload_note_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"a run whose upload note has gone";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    let blobs = std::sync::Arc::new(FileContent::new(dir.path()));
    let states = std::sync::Arc::new(FileState::new(dir.path()));
    let keyring =
        engram_conformance::master::keyring(std::sync::Arc::new(FileKeys::new(dir.path())));
    let first_blobs = std::sync::Arc::clone(&blobs);
    let first_states = std::sync::Arc::clone(&states);
    let media = Media::new(
        first_blobs,
        std::sync::Arc::clone(&keyring),
        first_states,
        limits(16),
    );
    wait(media.put(&tenant, &digest, bytes)).unwrap();
    let file = blob_file(dir.path());
    let blob = BlobId::new(file.file_name().unwrap().to_str().unwrap()).unwrap();
    std::fs::remove_dir_all(dir.path().join("tenant-a/content/uploads")).unwrap();
    let raw = serde_json::to_vec(&serde_json::json!({
        "blob": blob.as_str(),
        "size": u64::try_from(bytes.len()).unwrap(),
    }))
    .unwrap();
    wait(states.apply(
        &tenant,
        Position::from(1u64),
        Position::from(1u64),
        &[Write::Put(keys::raw(digest.as_str()), raw)],
    ))
    .unwrap();
    let fresh = Media::new(blobs, keyring, states, limits(16));
    let size = u64::try_from(bytes.len()).unwrap();
    assert_eq!(wait(fresh.size(&tenant, &digest)).unwrap(), Some(size));
    assert_eq!(
        wait(fresh.read_range(&tenant, &digest, 0, size - 1)).unwrap(),
        bytes
    );
    assert_eq!(
        wait(fresh.blob_of(&tenant, &digest)).unwrap().as_ref(),
        Some(&blob)
    );
}

/// A media facade prints its limits and not its keys or bytes.
#[test]
fn a_media_facade_prints_its_limits() {
    let (media, _dir) = fresh();
    let shown = format!("{media:?}");
    assert!(
        shown.contains("Media") && shown.contains("part_bytes"),
        "{shown}"
    );
}

/// `media::read_into` streams a multi-chunk sealed run into a sink, refuses
/// a wrong size or missing digest, and handles an empty object.
#[test]
fn read_into_streams_sealed_media_and_checks_integrity() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let blobs = std::sync::Arc::new(FileContent::new(dir.path()));
    let states = std::sync::Arc::new(FileState::new(dir.path()));
    let keyring =
        engram_conformance::master::keyring(std::sync::Arc::new(FileKeys::new(dir.path())));
    let first_blobs = std::sync::Arc::clone(&blobs);
    let first_states = std::sync::Arc::clone(&states);
    let media = Media::new(
        first_blobs,
        std::sync::Arc::clone(&keyring),
        first_states,
        UploadLimits {
            part_bytes: 16,
            total_bytes: 256 * 1024,
            kept_for: Duration::from_secs(3600),
        },
    );

    let size = usize::try_from(CHUNK_BYTES).unwrap() + 123;
    let payload: Vec<u8> = (0..size).map(|i| u8::try_from(i % 251).unwrap()).collect();
    let digest = Digest::try_from(format!(
        "sha256:{}",
        engram_data::record::sha256_hex(&payload)
    ))
    .unwrap();
    wait(media.put(&tenant, &digest, &payload)).unwrap();
    let file = blob_file(dir.path());
    let blob = BlobId::new(file.file_name().unwrap().to_str().unwrap()).unwrap();
    let raw = serde_json::to_vec(&serde_json::json!({
        "blob": blob.as_str(),
        "size": u64::try_from(payload.len()).unwrap(),
    }))
    .unwrap();
    wait(states.apply(
        &tenant,
        Position::from(1u64),
        Position::from(1u64),
        &[Write::Put(keys::raw(digest.as_str()), raw)],
    ))
    .unwrap();

    let view = wait(states.view(&tenant)).unwrap();
    let mut out = Vec::new();
    wait(engram_data::media::read_into(
        blobs.as_ref(),
        keyring.as_ref(),
        view.as_ref(),
        &tenant,
        &digest,
        u64::try_from(payload.len()).unwrap(),
        &mut out,
    ))
    .unwrap();
    assert_eq!(out, payload);

    let mut bad_out = Vec::new();
    let wrong_size = wait(engram_data::media::read_into(
        blobs.as_ref(),
        keyring.as_ref(),
        view.as_ref(),
        &tenant,
        &digest,
        u64::try_from(payload.len() - 1).unwrap(),
        &mut bad_out,
    ));
    assert!(matches!(wrong_size, Err(ContentError::Corrupt(_))));

    let mut empty = Vec::new();
    wait(engram_data::media::read_into(
        blobs.as_ref(),
        keyring.as_ref(),
        view.as_ref(),
        &tenant,
        &digest,
        0,
        &mut empty,
    ))
    .unwrap();
    assert_eq!(empty, Vec::<u8>::new());

    let missing_digest = Digest::try_from(format!(
        "sha256:{}",
        engram_data::record::sha256_hex(b"absent")
    ))
    .unwrap();
    let mut absent_out = Vec::new();
    let missing = wait(engram_data::media::read_into(
        blobs.as_ref(),
        keyring.as_ref(),
        view.as_ref(),
        &tenant,
        &missing_digest,
        6,
        &mut absent_out,
    ));
    assert!(matches!(missing, Err(ContentError::Missing)));
}

/// `media::read_into` streams legacy clear runs and refuses tampered bytes.
#[test]
fn read_into_streams_legacy_media_and_refuses_tampering() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let blobs = FileContent::new(dir.path());
    let states = FileState::new(dir.path());
    let keyring =
        engram_conformance::master::keyring(std::sync::Arc::new(FileKeys::new(dir.path())));
    let view = wait(states.view(&tenant)).unwrap();

    let legacy_bytes = b"legacy clear bytes for export streaming";
    let legacy_hex = engram_data::record::sha256_hex(legacy_bytes);
    let legacy_digest = Digest::try_from(format!("sha256:{legacy_hex}")).unwrap();
    let legacy_dir = dir.path().join("tenant-a/content/sha256");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(legacy_dir.join(&legacy_hex), legacy_bytes).unwrap();

    let mut legacy_out = Vec::new();
    wait(engram_data::media::read_into(
        &blobs,
        keyring.as_ref(),
        view.as_ref(),
        &tenant,
        &legacy_digest,
        u64::try_from(legacy_bytes.len()).unwrap(),
        &mut legacy_out,
    ))
    .unwrap();
    assert_eq!(legacy_out, legacy_bytes);

    let mut tampered = legacy_bytes.to_vec();
    tampered[0] ^= 0xff;
    std::fs::write(legacy_dir.join(&legacy_hex), &tampered).unwrap();
    let mut tampered_out = Vec::new();
    let corrupt = wait(engram_data::media::read_into(
        &blobs,
        keyring.as_ref(),
        view.as_ref(),
        &tenant,
        &legacy_digest,
        u64::try_from(legacy_bytes.len()).unwrap(),
        &mut tampered_out,
    ));
    assert!(matches!(corrupt, Err(ContentError::Corrupt(_))));
}
