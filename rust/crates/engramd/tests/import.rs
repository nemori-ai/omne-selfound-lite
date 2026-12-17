//! Moving a tenant's log from the file backend into another backend.
//!
//! Property guarded: an import carries the records over as they are, at the
//! positions they had, and never rewrites a history. Every record is checked
//! before it is carried; what is already in the target must be the same
//! records; a target another process is writing to is left alone. The source
//! is only read.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use engram_conformance::writes::{MutationKind, Payload, Typed};
use engram_contract::{ItemId, Path as ItemPath, Position, SubmitResult, TenantId};
use engram_data::{LogStore, SealedRecord, Stores, UuidIds, Writer, WriterLimits, catch_up};
use engram_kernel::{ActiveModel, Attribution, Batch, Envelope, Limits};
use engram_store_fs::{FileKeys, FileLog, FileState};
use engram_store_sqlite::{Database, SqliteLog, SqliteState};
use engramd::import::{Copied, copy_keys, copy_log};

/// How many records a slice holds, as the log counts them.
fn count<T>(records: &[T]) -> u64 {
    u64::try_from(records.len()).expect("a count fits")
}

/// Lines as the file backend keeps them: each one ended.
fn as_log(lines: &[String]) -> String {
    let mut log = lines.join("\n");
    log.push('\n');
    log
}

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").expect("a tenant id")
}

/// A record line as an earlier program wrote it, taken from the data
/// directory the end-to-end suite keeps.
fn old_lines() -> Vec<String> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tests/e2e/fixtures/fifth-slice-data/data/tenant-a/log.jsonl");
    std::fs::read_to_string(fixture)
        .expect("the fixture log is there")
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A file-backend data root holding the first `count` records of the old log.
fn source(count: usize) -> (tempfile::TempDir, FileLog) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let tenant_dir = dir.path().join("tenant-a");
    std::fs::create_dir_all(&tenant_dir).expect("the tenant directory");
    let lines: Vec<String> = old_lines().into_iter().take(count).collect();
    std::fs::write(tenant_dir.join("log.jsonl"), as_log(&lines)).expect("the log");
    let log = FileLog::new(dir.path());
    (dir, log)
}

fn database(dir: &Path) -> (SqliteLog, SqliteState) {
    let database = Database::open(dir.join("engram.db")).expect("the database opens");
    (
        SqliteLog::new(Arc::clone(&database)),
        SqliteState::new(database),
    )
}

/// The keyring of the files under `root`: the old lines carry no sealed
/// part, so no key is ever asked of it.
fn keyring(root: &Path) -> Arc<engram_data::keyring::Keyring> {
    engram_conformance::master::keyring(Arc::new(engram_store_fs::FileKeys::new(root)))
}

async fn all(log: &dyn LogStore) -> Vec<SealedRecord> {
    log.read(&tenant(), Position::from(1), usize::MAX)
        .await
        .expect("the log reads")
}

fn bytes(records: &[SealedRecord]) -> Vec<&[u8]> {
    records.iter().map(SealedRecord::bytes).collect()
}

/// Every record arrives byte for byte at its own position, the operation
/// ids still find their records, the state folds from the imported log, and
/// the source file is what it was. Re-sealing a record on the way, or
/// renumbering, turns this red.
#[tokio::test]
async fn an_import_carries_every_record_as_it_is() {
    let lines = old_lines();
    assert!(lines.len() >= 20, "the fixture has a history worth moving");
    let (root, from) = source(lines.len());
    let before = std::fs::read(root.path().join("tenant-a/log.jsonl")).expect("the log");
    let (to, states) = database(root.path());

    let copied = copy_log(&tenant(), &from, &to).await.expect("the import");
    assert_eq!(
        copied,
        Copied {
            already: 0,
            copied: count(&lines)
        }
    );
    let moved = all(&to).await;
    let expected: Vec<&[u8]> = lines.iter().map(String::as_bytes).collect();
    assert_eq!(bytes(&moved), expected);
    for (record, position) in moved.iter().zip(1..) {
        assert_eq!(record.position().0, position);
        record
            .check()
            .expect("an imported record passes its checks");
    }
    let with_operation = moved.iter().find_map(|record| {
        record
            .operation()
            .cloned()
            .map(|id| (id, record.position().clone()))
    });
    if let Some((operation, position)) = with_operation {
        let found = to
            .position_of(&tenant(), &operation)
            .await
            .expect("the lookup");
        assert_eq!(found.map(|found| found.0), Some(position.0));
    }
    let head = catch_up(&tenant(), &to, &states, &keyring(root.path()))
        .await
        .expect("the state folds from the imported log");
    assert_eq!(head.0, count(&lines));
    assert_eq!(
        std::fs::read(root.path().join("tenant-a/log.jsonl")).expect("the log"),
        before,
        "the source is only read"
    );
    // The lease the import took is given up: a writer can start at once.
    to.acquire(&tenant(), "a writer", Duration::from_secs(10))
        .await
        .expect("the tenant is free after the import");
}

/// A log this program wrote, longer than the import carries at a time.
fn long_source(records: usize) -> (tempfile::TempDir, FileLog) {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let stores = Stores {
        log: Arc::new(FileLog::new(dir.path())),
        states: Arc::new(FileState::new(dir.path())),
        content: None,
        projector: None,
        keyring: engram_conformance::master::keyring(Arc::new(FileKeys::new(dir.path()))),
    };
    let model = ActiveModel {
        domain: "default".to_owned(),
        limits: Limits {
            text_body_bytes: 1 << 20,
            media_bytes: 1 << 20,
            sources_per_item: 16,
        },
        policy: engram_kernel::policy::Policy::default(),
        covenant: engram_kernel::constraint::Covenant::default(),
    };
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            let writer = Writer::start(
                tenant(),
                stores,
                model,
                Arc::new(UuidIds),
                WriterLimits::default(),
            )
            .await
            .expect("the writer starts");
            for index in 0..records {
                let envelope = Envelope::from(Typed {
                    kind: MutationKind::TextPut,
                    item_id: ItemId::try_from(writer.mint_item_id()).expect("an item id"),
                    path: ItemPath::try_from(format!("long/{index:04}.md")).expect("a path"),
                    payload: Payload::Text {
                        body: format!("record {index}"),
                        derivation: None,
                    },
                    based_on: None,
                    attribution: Attribution {
                        initiated_by: "agent-a".to_owned(),
                        intent: "tool:text_write".to_owned(),
                        occurred_at: "unix:1".to_owned(),
                        parent_tx: None,
                    },
                });
                let answer = writer
                    .submit(
                        None,
                        &Batch {
                            envelopes: vec![envelope],
                        },
                        &owner(),
                    )
                    .await;
                assert!(matches!(answer, SubmitResult::Applied { .. }), "{answer:?}");
            }
            writer.shutdown().await;
        });
    });
    let reopened = FileLog::new(dir.path());
    (dir, reopened)
}

/// A log longer than one page arrives whole and in order, and an import
/// stopped after its first page goes on from there, comparing what is
/// there page by page. Reading each page from the wrong position, or
/// comparing against the wrong part of the target, turns this red.
#[tokio::test(flavor = "multi_thread")]
async fn an_import_longer_than_a_page_arrives_whole() {
    const RECORDS: usize = 600;
    let (root, from) = long_source(RECORDS);
    let source = all(&from).await;
    assert_eq!(source.len(), RECORDS);

    let (to, states) = database(root.path());
    let copied = copy_log(&tenant(), &from, &to).await.expect("the import");
    assert_eq!((copied.already, copied.copied), (0, count(&source)));
    assert_eq!(bytes(&all(&to).await), bytes(&source));
    let head = catch_up(&tenant(), &to, &states, &keyring(root.path()))
        .await
        .expect("it folds");
    assert_eq!(head.0, count(&source));
    let again = copy_log(&tenant(), &from, &to).await.expect("once more");
    assert_eq!((again.already, again.copied), (count(&source), 0));

    // A target that got 300 of the records, part of the way into the
    // second page, gets the rest.
    let part = tempfile::tempdir().expect("a temporary directory");
    let (partial, _) = database(part.path());
    let lease = partial
        .acquire(&tenant(), "an import that stopped", Duration::from_secs(10))
        .await
        .expect("the lease");
    partial
        .append(&tenant(), &lease, Position::from(0), &source[..300])
        .await
        .expect("the first 300");
    partial.release(&tenant(), &lease).await.expect("released");
    let rest = copy_log(&tenant(), &from, &partial)
        .await
        .expect("the rest");
    assert_eq!((rest.already, rest.copied), (300, count(&source) - 300));
    assert_eq!(bytes(&all(&partial).await), bytes(&source));

    // A target whose 290th record is another one is refused there, though
    // its first page is the source's.
    let other = tempfile::tempdir().expect("a temporary directory");
    let (differing, _) = database(other.path());
    let lease = differing
        .acquire(&tenant(), "someone else", Duration::from_secs(10))
        .await
        .expect("the lease");
    let mut history = source[..300].to_vec();
    let mut own: serde_json::Value = serde_json::from_slice(source[400].bytes()).expect("a record");
    own["position"] = 290.into();
    history[289] =
        SealedRecord::headerless(serde_json::to_vec(&own).expect("json")).expect("a frame");
    differing
        .append(&tenant(), &lease, Position::from(0), &history)
        .await
        .expect("another history");
    differing
        .release(&tenant(), &lease)
        .await
        .expect("released");
    let refused = copy_log(&tenant(), &from, &differing).await.unwrap_err();
    assert!(refused.contains("position 290"), "{refused}");
    assert_eq!(all(&differing).await.len(), 300, "left as it was");
}

/// An import that is run again, or that was stopped half way, goes on from
/// what is there: nothing is written twice. Appending the whole source
/// again turns this red.
#[tokio::test]
async fn an_import_goes_on_from_what_is_there() {
    let lines = old_lines();
    let (root, half) = source(10);
    let (to, _) = database(root.path());
    let first = copy_log(&tenant(), &half, &to)
        .await
        .expect("the first part");
    assert_eq!((first.already, first.copied), (0, 10));

    let (_whole_root, whole) = source(lines.len());
    let rest = copy_log(&tenant(), &whole, &to).await.expect("the rest");
    assert_eq!((rest.already, rest.copied), (10, count(&lines) - 10));
    let again = copy_log(&tenant(), &whole, &to).await.expect("once more");
    assert_eq!((again.already, again.copied), (count(&lines), 0));
    assert_eq!(all(&to).await.len(), lines.len());
}

/// A target that holds another history is refused by the position where
/// the two part, and is left as it was. So is a target that is ahead of the
/// source. Overwriting, or appending after a history that is not the
/// source's, turns this red.
#[tokio::test]
async fn an_import_into_another_history_is_refused() {
    let lines = old_lines();
    let (root, from) = source(lines.len());
    let (to, _) = database(root.path());
    // The target got the source's first three records, then one of its own.
    let (_short_root, short) = source(3);
    copy_log(&tenant(), &short, &to)
        .await
        .expect("three records");
    let lease = to
        .acquire(&tenant(), "someone else", Duration::from_secs(10))
        .await
        .expect("the lease");
    let mut own: serde_json::Value = serde_json::from_str(&lines[4]).expect("a record");
    own["position"] = 4.into();
    let own = SealedRecord::headerless(serde_json::to_vec(&own).expect("json")).expect("a frame");
    to.append(&tenant(), &lease, Position::from(3), &[own])
        .await
        .expect("a record of its own");
    to.release(&tenant(), &lease).await.expect("released");

    let refused = copy_log(&tenant(), &from, &to).await.unwrap_err();
    assert!(refused.contains("position 4"), "{refused}");
    assert_eq!(all(&to).await.len(), 4, "the target is as it was");

    let (ahead_root, ahead) = source(2);
    let (target, _) = database(ahead_root.path());
    copy_log(&tenant(), &from, &target)
        .await
        .expect("the whole log");
    let refused = copy_log(&tenant(), &ahead, &target).await.unwrap_err();
    assert!(refused.contains("ahead"), "{refused}");
}

/// A damaged record stops the import, naming its position, and nothing at
/// or past it is carried. Carrying bytes nobody checked turns this red.
#[tokio::test]
async fn a_damaged_record_stops_the_import_where_it_is() {
    let mut lines = old_lines();
    lines.truncate(8);
    let damaged = lines[5].replacen("media/harbor.wav", "media/harbar.wav", 1);
    assert_ne!(damaged, lines[5], "the sixth record was changed");
    lines[5] = damaged;
    let dir = tempfile::tempdir().expect("a temporary directory");
    std::fs::create_dir_all(dir.path().join("tenant-a")).expect("the tenant directory");
    std::fs::write(dir.path().join("tenant-a/log.jsonl"), as_log(&lines)).expect("the log");
    let from = FileLog::new(dir.path());
    let (to, _) = database(dir.path());

    let refused = copy_log(&tenant(), &from, &to).await.unwrap_err();
    assert!(refused.contains("position 6"), "{refused}");
    assert!(all(&to).await.len() <= 5, "nothing at or past the damage");
}

/// A tenant a running process holds is not imported into.
#[tokio::test]
async fn a_tenant_that_is_being_written_is_left_alone() {
    let (root, from) = source(5);
    let (to, _) = database(root.path());
    let _held = to
        .acquire(&tenant(), "a running writer", Duration::from_secs(10))
        .await
        .expect("the lease");
    let refused = copy_log(&tenant(), &from, &to).await.unwrap_err();
    assert!(refused.contains("another process"), "{refused}");
    assert_eq!(all(&to).await.len(), 0);
}

/// Two imports of one tenant at once do not both get in: each run takes
/// the lease under a name of its own, so the second finds the tenant held.
/// One shared holder name turns this red: the log hands a lease back to
/// whoever asks under its holder's name.
#[tokio::test]
async fn a_second_run_of_a_command_does_not_share_the_firsts_lease() {
    use engramd::import::lease_holder;
    let one = lease_holder("import");
    tokio::time::sleep(Duration::from_millis(2)).await;
    let two = lease_holder("import");
    assert_ne!(one, two);
    assert!(one.starts_with("import-"));

    let (root, _from) = source(3);
    let (to, _) = database(root.path());
    to.acquire(&tenant(), &one, Duration::from_secs(10))
        .await
        .expect("the first run takes the tenant");
    let second = to.acquire(&tenant(), &two, Duration::from_secs(10)).await;
    assert!(second.is_err(), "the second run is kept out");
}

/// A destroyed mark copied to another key role keeps the master it
/// names: the count of erasures that are not yet permanent reads it.
#[tokio::test]
async fn copying_keys_carries_a_destroyed_mark_with_its_master() {
    use engram_data::ports::{KeyState, KeyStore, KeySubject, MasterKeyId, WrappedKey};
    let from_dir = tempfile::tempdir().expect("a temporary directory");
    let to_dir = tempfile::tempdir().expect("a temporary directory");
    let from = FileKeys::new(from_dir.path());
    let to = FileKeys::new(to_dir.path());
    let subject = KeySubject::Item(ItemId::try_from("item-1").expect("an item id"));
    let master = MasterKeyId::new("mk-a").expect("a master key name");
    from.make(
        &tenant(),
        &[(
            subject.clone(),
            WrappedKey {
                bytes: vec![7; 40],
                under: master.clone(),
            },
        )],
    )
    .await
    .expect("the key is made");
    from.destroy(&tenant(), std::slice::from_ref(&subject), Position::from(4))
        .await
        .expect("the key is destroyed");
    let carried = copy_keys(&tenant(), &from, &to).await.expect("the copy");
    assert_eq!(carried, 1);
    assert_eq!(
        to.get(&tenant(), &subject).await.expect("the target reads"),
        KeyState::Destroyed {
            at: Position::from(4),
            under: Some(master),
        }
    );
}

/// The tenant's owner: every verb on the whole tenant.
fn owner() -> engram_data::authorize::Caller {
    engram_data::authorize::Caller::owner(
        engram_contract::TenantId::try_from("owner").expect("a tenant id"),
    )
}
