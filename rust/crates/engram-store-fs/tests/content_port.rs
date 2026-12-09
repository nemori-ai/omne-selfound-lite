//! The file backend takes the content role: it runs that role's conformance
//! suite, and one case about its own files.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_conformance::wait;
use engram_contract::{Digest, TenantId};
use std::time::Duration;

use engram_data::ports::{Begun, ContentError, ContentStore, UploadId, UploadLimits};
use engram_store_fs::FileContent;
use tempfile::TempDir;

/// A content store in a directory of its own, for one case. Its parts are
/// small, so a case that sends three of them sends a few dozen bytes.
fn fresh() -> (FileContent, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let limits = UploadLimits {
        part_bytes: 16,
        total_bytes: 4096,
        kept_for: Duration::from_secs(3600),
    };
    (FileContent::with_limits(dir.path(), limits), dir)
}

engram_conformance::content_port!(tests; fresh());

/// Bytes changed on disk after they were stored are named as corrupt by
/// `verify`, and a `put` of the right bytes over them does not pass them
/// off as stored. Trusting the file name turns this red.
#[test]
fn bytes_changed_on_disk_are_named_as_corrupt() {
    let (content, dir) = fresh();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let bytes = b"the bytes as they were stored";
    let hex = engram_data::record::sha256_hex(bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();
    wait(content.put(&tenant, &digest, bytes)).unwrap();

    let file = dir.path().join("tenant-a/content/sha256").join(&hex);
    std::fs::write(&file, b"the bytes as someone changed them").unwrap();
    let verified = wait(content.verify(&tenant, &digest));
    assert!(
        matches!(verified, Err(ContentError::Corrupt(_))),
        "{verified:?}"
    );
    let again = wait(content.put(&tenant, &digest, bytes));
    assert!(matches!(again, Err(ContentError::Corrupt(_))), "{again:?}");
}

/// An upload id is a name this store made, and only such a name reaches
/// the disk. Any other string, whatever it looks like, names no upload:
/// nothing is read, written or removed for it. Using the id as a path
/// without checking it turns this red.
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
    // Something outside the uploads directory that a careless join reaches.
    let outside = dir.path().join("tenant-a/content/keep");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("upload.json"), br#"{"part_bytes":16}"#).unwrap();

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
    assert!(outside.join("upload.json").is_file(), "left alone");
    assert_eq!(wait(content.upload(&tenant, &upload.id)).unwrap(), upload);
}

/// An upload directory whose record of the cut is unusable is not an
/// upload: one that says parts are zero bytes long would never complete.
/// Dividing by what the file says without looking turns this red.
#[test]
fn an_upload_directory_with_an_unusable_record_is_no_upload() {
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
    let record = dir
        .path()
        .join("tenant-a/content/uploads")
        .join(upload.id.as_str())
        .join("upload.json");
    for unusable in [&br#"{"part_bytes":0}"#[..], b"not json"] {
        std::fs::write(&record, unusable).unwrap();
        let asked = wait(content.upload(&tenant, &upload.id));
        assert!(
            matches!(asked, Err(ContentError::UploadNotFound)),
            "{asked:?}"
        );
    }
    // Beginning again makes it an upload again, cut the store's way.
    let again = wait(content.begin_upload(&tenant, &digest, size)).unwrap();
    assert_eq!(again, Begun::InProgress(upload));
}

/// An upload keeps the cut it was begun with: a store reopened with
/// another part size goes on with the parts as they were declared.
/// Cutting a resumed upload by the current bound turns this red.
#[test]
fn a_resumed_upload_keeps_its_part_size() {
    let dir = tempfile::tempdir().unwrap();
    let tenant = TenantId::try_from("tenant-a").unwrap();
    let limits = |part_bytes| UploadLimits {
        part_bytes,
        total_bytes: 4096,
        kept_for: Duration::from_secs(3600),
    };
    let bytes: Vec<u8> = (0..40_u8).collect();
    let hex = engram_data::record::sha256_hex(&bytes);
    let digest = Digest::try_from(format!("sha256:{hex}")).unwrap();

    let first = FileContent::with_limits(dir.path(), limits(16));
    let Begun::InProgress(upload) = wait(first.begin_upload(&tenant, &digest, 40)).unwrap() else {
        panic!("nothing was stored yet");
    };
    wait(first.put_part(&tenant, &upload.id, 0, &bytes[..16])).unwrap();

    let reopened = FileContent::with_limits(dir.path(), limits(32));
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
    assert!(
        !dir.path()
            .join("tenant-a/content/uploads")
            .join(resumed.id.as_str())
            .exists(),
        "a completed upload leaves no parts behind"
    );
}

/// What cannot be read is an error, not an absence: bytes, an upload's
/// record and the uploads directory that are there and unreadable are each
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
    let file = dir.path().join("tenant-a/content/sha256").join(&hex);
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
    let record = uploads.join(upload.id.as_str()).join("upload.json");
    locked(&record, 0o000);
    let asked = wait(content.upload(&tenant, &upload.id));
    locked(&record, 0o644);
    assert!(matches!(asked, Err(ContentError::Io(_))), "{asked:?}");

    // A part that is there and cannot be read is not taken for a part that
    // has not arrived: it is not written over.
    wait(content.put_part(&tenant, &upload.id, 0, &sending[..16])).unwrap();
    let part = uploads.join(upload.id.as_str()).join("part-0");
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
    let content = FileContent::with_limits(dir.path(), limits);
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
