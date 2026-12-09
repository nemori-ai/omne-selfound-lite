//! SQLite implementations of the log and state ports.
//!
//! One database file holds the logs and the current states of every tenant.
//! SQLite is compiled into the program, so every build runs the same
//! version.

/// The version of the SQLite library compiled in.
pub fn sqlite_version() -> &'static str {
    rusqlite::version()
}
