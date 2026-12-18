//! The file backend takes the key role: it runs that role's conformance
//! suite, and cases about its own file.
//!
//! Property guarded beyond the suite: a destroyed key's wrapped bytes are
//! not in the backend's files, and a rewrapped key's old bytes are not
//! either; what was made is still there for a handle that opens the files
//! afresh, and a handle that opens them afresh erases exactly the bytes it
//! is asked to; a line an append left torn is not read and does not spoil
//! the next one; a key file that is there and cannot be read is an error,
//! never an empty key role.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

use engram_conformance::wait;
use engram_contract::{ItemId, Position, TenantId};
use engram_data::ports::{KeyState, KeyStore, KeySubject, MasterKeyId, Rewrapped, WrappedKey};
use engram_store_fs::FileKeys;
use tempfile::TempDir;

fn fresh() -> (FileKeys, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (FileKeys::new(dir.path()), dir)
}

engram_conformance::keys_port!(tests; fresh());

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn item(name: &str) -> KeySubject {
    KeySubject::Item(ItemId::try_from(name).unwrap())
}

/// Forty bytes no other test writes, and the master that wrapped them.
fn key(fill: u8, under: &str) -> WrappedKey {
    WrappedKey {
        bytes: (0..40).map(|index| fill ^ index).collect(),
        under: MasterKeyId::new(under).unwrap(),
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Whether any file under `dir` holds `bytes`, as they are or as hex.
fn found(dir: &std::path::Path, bytes: &[u8]) -> bool {
    let spelled = hex(bytes).into_bytes();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let held = std::fs::read(&path).unwrap();
            let holds = |needle: &[u8]| held.windows(needle.len()).any(|window| window == needle);
            if holds(bytes) || holds(&spelled) {
                return true;
            }
        }
    }
    false
}

#[test]
fn a_destroyed_key_leaves_no_bytes_in_the_files() {
    let (keys, dir) = fresh();
    let gone = key(0x11, "mk-a");
    let kept = key(0x22, "mk-a");
    wait(keys.make(
        &tenant(),
        &[(item("gone"), gone.clone()), (item("kept"), kept.clone())],
    ))
    .unwrap();
    // The scan sees what it is about to be asked not to find.
    assert!(
        found(dir.path(), &gone.bytes),
        "the made key is in the file"
    );
    wait(keys.destroy(&tenant(), &[item("gone")], Position::from(4))).unwrap();
    assert!(
        !found(dir.path(), &gone.bytes),
        "the destroyed key's bytes are gone"
    );
    assert!(found(dir.path(), &kept.bytes), "another key stays");
    let reopened = FileKeys::new(dir.path());
    assert_eq!(
        wait(reopened.get(&tenant(), &item("gone"))).unwrap(),
        KeyState::Destroyed {
            at: Position::from(4),
            under: Some(gone.under),
        },
        "the mark is read back"
    );
    assert_eq!(
        wait(reopened.get(&tenant(), &item("kept"))).unwrap(),
        KeyState::Live(kept),
        "the other key is read back"
    );
}

#[test]
fn a_rewrapped_key_leaves_no_old_bytes_in_the_files() {
    let (keys, dir) = fresh();
    let old = key(0x33, "mk-a");
    let new = key(0x44, "mk-b");
    wait(keys.make(&tenant(), &[(item("one"), old.clone())])).unwrap();
    let done = wait(keys.rewrap(
        &tenant(),
        &item("one"),
        &MasterKeyId::new("mk-a").unwrap(),
        new.clone(),
    ))
    .unwrap();
    assert_eq!(done, Rewrapped::Rewrapped, "the key was under mk-a");
    assert!(!found(dir.path(), &old.bytes), "the old bytes are gone");
    let reopened = FileKeys::new(dir.path());
    assert_eq!(
        wait(reopened.get(&tenant(), &item("one"))).unwrap(),
        KeyState::Live(new),
        "the new key is read back"
    );
}

#[test]
fn a_torn_line_is_not_read_and_the_next_append_replaces_it() {
    let (keys, dir) = fresh();
    let first = key(0x55, "mk-a");
    wait(keys.make(&tenant(), &[(item("first"), first.clone())])).unwrap();
    let file = dir.path().join("tenant-a").join("keys.jsonl");
    let mut bytes = std::fs::read(&file).unwrap();
    // Longer than the line the next append writes, so a torn line that was
    // not cut off would outlast it.
    bytes.extend_from_slice(br#"{"subject":"item:torn","key":""#);
    bytes.extend_from_slice(&[b'a'; 512]);
    std::fs::write(&file, &bytes).unwrap();

    let reopened = FileKeys::new(dir.path());
    assert_eq!(
        wait(reopened.get(&tenant(), &item("torn"))).unwrap(),
        KeyState::Absent,
        "a torn line holds nothing"
    );
    let second = key(0x66, "mk-a");
    wait(reopened.make(&tenant(), &[(item("second"), second.clone())])).unwrap();
    let again = FileKeys::new(dir.path());
    assert_eq!(
        wait(again.get(&tenant(), &item("first"))).unwrap(),
        KeyState::Live(first),
        "first"
    );
    assert_eq!(
        wait(again.get(&tenant(), &item("second"))).unwrap(),
        KeyState::Live(second),
        "second"
    );
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        !text.contains("item:torn") && text.ends_with('\n'),
        "the torn line was cut off, and nothing of it outlasts the new line: {text}"
    );
}

#[test]
fn a_handle_opened_afresh_erases_the_right_bytes() {
    let (keys, dir) = fresh();
    let first = key(0x77, "mk-a");
    let second = key(0x88, "mk-a");
    wait(keys.make(&tenant(), &[(item("first"), first.clone())])).unwrap();
    wait(keys.make(&tenant(), &[(item("second"), second.clone())])).unwrap();
    let reopened = FileKeys::new(dir.path());
    wait(reopened.destroy(&tenant(), &[item("second")], Position::from(9))).unwrap();
    assert!(
        !found(dir.path(), &second.bytes),
        "the second line's key bytes are gone"
    );
    assert!(
        found(dir.path(), &first.bytes),
        "the first line is untouched"
    );
    assert_eq!(
        wait(FileKeys::new(dir.path()).get(&tenant(), &item("first"))).unwrap(),
        KeyState::Live(first),
        "the first key reads back"
    );
}

#[test]
fn a_key_file_that_cannot_be_read_is_an_error_not_an_empty_role() {
    let dir = tempfile::tempdir().unwrap();
    // A directory where the file goes: there, and not readable as a file.
    std::fs::create_dir_all(dir.path().join("tenant-a").join("keys.jsonl")).unwrap();
    let keys = FileKeys::new(dir.path());
    let read = wait(keys.get(&tenant(), &item("one")));
    assert!(
        matches!(read, Err(engram_data::ports::KeyError::Io(_))),
        "{read:?}"
    );
}
