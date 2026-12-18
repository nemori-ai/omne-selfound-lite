//! Places where a debug build can be told to stop, for good or for a
//! while, so a test can kill the process exactly there, or hold a commit up
//! in the middle the way a stalled host would, and see what comes of it.
//!
//! The module is compiled into debug builds only. A release build has none
//! of these points and reads none of the variables.

use std::path::Path;
use std::time::Duration;

/// The environment variable that names the point to stop at.
const VARIABLE: &str = "ENGRAM_CRASH_AT";

/// Never return when the environment names this point: the caller stays
/// where it is, holding what it holds, until the process is killed.
pub(crate) async fn hold_at(point: &str) {
    if std::env::var(VARIABLE).is_ok_and(|named| named == point) {
        std::future::pending::<()>().await;
    }
}

/// Stay here while the file `ENGRAM_PAUSE_WHILE` names exists, when
/// `ENGRAM_PAUSE_AT` names this point. The caller keeps what it holds and
/// goes on as if nothing had happened once the file is gone.
pub(crate) async fn pause_at(point: &str) {
    if !std::env::var("ENGRAM_PAUSE_AT").is_ok_and(|named| named == point) {
        return;
    }
    let Ok(flag) = std::env::var("ENGRAM_PAUSE_WHILE") else {
        return;
    };
    while Path::new(&flag).exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The exit code a process ends with at a point it was told to stop at.
pub(crate) const STOPPED: i32 = 86;

/// End the process here when the environment names this point, the way a
/// kill would: nothing after it runs. What was written before it is on disk,
/// since every step before a point syncs what it writes.
pub(crate) fn stop_at(point: &str) {
    if std::env::var(VARIABLE).is_ok_and(|named| named == point) {
        std::process::exit(STOPPED);
    }
}
