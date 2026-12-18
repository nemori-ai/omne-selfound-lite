//! The file backend takes the content backend port: it runs that port's
//! conformance suite.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_store_fs::FileContent;
use tempfile::TempDir;

/// A store in a directory of its own, for one case.
fn fresh() -> (FileContent, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (FileContent::new(dir.path()), dir)
}

engram_conformance::blob_port!(tests; fresh());
