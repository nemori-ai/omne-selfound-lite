//! Places where a debug build can be told to stop for good, so a test can
//! kill the process exactly there and see what a restart makes of it.
//!
//! The module is compiled into debug builds only. A release build has no
//! crash points and does not read the variable.

/// The environment variable that names the point to stop at.
const VARIABLE: &str = "ENGRAM_CRASH_AT";

/// Never return when the environment names this point: the caller stays
/// where it is, holding what it holds, until the process is killed.
pub(crate) async fn hold_at(point: &str) {
    if std::env::var(VARIABLE).is_ok_and(|named| named == point) {
        std::future::pending::<()>().await;
    }
}
