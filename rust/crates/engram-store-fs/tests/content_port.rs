//! The file backend takes the content role: it runs that role's conformance
//! suite, and one case about its own files.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_conformance::wait;
use engram_contract::{Digest, TenantId};
use engram_data::ports::{ContentError, ContentStore};
use engram_store_fs::FileContent;
use tempfile::TempDir;

/// A content store in a directory of its own, for one case.
fn fresh() -> (FileContent, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (FileContent::new(dir.path()), dir)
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
