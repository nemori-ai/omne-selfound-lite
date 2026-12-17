//! The key role's conformance cases: what any backend that keeps wrapped
//! keys must do, whatever it is built on.
//!
//! Property guarded: a subject's key is absent, live or destroyed, and the
//! three are told apart. Making a key keeps one that is there and never
//! makes one that was destroyed. Destroying leaves a permanent mark. A
//! rewrap replaces a key only when it is still under the master key named.
//! One case per cell of the key role's table (make, get, destroy and rewrap
//! against absent, live and destroyed), and three more: a group is made all
//! or none, a scan is ordered and bounded, tenants are apart.
//!
//! The negative control is in `engram-data`'s tests: an in-memory backend
//! with one defect at a time (a make that overwrites, a destroy that
//! forgets, a rewrap that does not compare) is caught by name.
//!
//! Each case is a function over the port and gets a key role of its own,
//! empty.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]
#![expect(
    clippy::missing_assert_message,
    reason = "each case is one test: its name and the two values shown say what failed"
)]

use engram_contract::{ItemId, Position, TenantId};
use engram_data::ports::{
    KeyError, KeyState, KeyStore, KeySubject, MasterKeyId, Rewrapped, WrappedKey,
};

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn other_tenant() -> TenantId {
    TenantId::try_from("tenant-b").unwrap()
}

fn item(name: &str) -> KeySubject {
    KeySubject::Item(ItemId::try_from(name).unwrap())
}

fn master(name: &str) -> MasterKeyId {
    MasterKeyId::new(name).unwrap()
}

/// A wrapped key: forty bytes that say which case made them.
fn wrapped(fill: u8, under: &str) -> WrappedKey {
    WrappedKey {
        bytes: vec![fill; 40],
        under: master(under),
    }
}

async fn get(keys: &dyn KeyStore, subject: &KeySubject) -> KeyState {
    keys.get(&tenant(), subject).await.unwrap()
}

async fn make_one(keys: &dyn KeyStore, subject: &KeySubject, key: WrappedKey) -> WrappedKey {
    let made = keys
        .make(&tenant(), &[(subject.clone(), key)])
        .await
        .unwrap();
    assert_eq!(made.len(), 1);
    made.into_iter().next().unwrap()
}

async fn destroy(keys: &dyn KeyStore, subject: &KeySubject, at: u64) {
    keys.destroy(&tenant(), std::slice::from_ref(subject), Position::from(at))
        .await
        .unwrap();
}

// --- make ---------------------------------------------------------------------------

pub async fn making_an_absent_key_stores_it_durably(keys: &dyn KeyStore) {
    let subject = item("item-1");
    let made = make_one(keys, &subject, wrapped(1, "mk-a")).await;
    assert_eq!(made, wrapped(1, "mk-a"));
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Live(wrapped(1, "mk-a"))
    );
}

pub async fn making_a_live_key_answers_the_one_there(keys: &dyn KeyStore) {
    let subject = item("item-1");
    make_one(keys, &subject, wrapped(1, "mk-a")).await;
    // A second writer's key never replaces the first: content sealed under
    // the first would be lost for good.
    let again = make_one(keys, &subject, wrapped(2, "mk-a")).await;
    assert_eq!(again, wrapped(1, "mk-a"));
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Live(wrapped(1, "mk-a"))
    );
}

pub async fn making_a_destroyed_key_is_refused(keys: &dyn KeyStore) {
    let subject = item("item-1");
    make_one(keys, &subject, wrapped(1, "mk-a")).await;
    destroy(keys, &subject, 7).await;
    let refused = keys
        .make(&tenant(), &[(subject.clone(), wrapped(2, "mk-a"))])
        .await;
    match refused {
        Err(KeyError::Destroyed { subject: named, at }) => {
            assert_eq!(named, subject);
            assert_eq!(at.0, 7);
        }
        other => panic!("making a destroyed key answered {other:?}"),
    }
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Destroyed {
            at: Position::from(7),
            under: Some(master("mk-a"))
        }
    );
}

// --- get ----------------------------------------------------------------------------

pub async fn getting_an_absent_key_answers_absent(keys: &dyn KeyStore) {
    assert_eq!(get(keys, &item("never-made")).await, KeyState::Absent);
    assert_eq!(get(keys, &KeySubject::Tenant).await, KeyState::Absent);
}

pub async fn getting_a_live_key_answers_its_bytes_and_master(keys: &dyn KeyStore) {
    make_one(keys, &KeySubject::Tenant, wrapped(3, "mk-a")).await;
    make_one(keys, &item("item-1"), wrapped(4, "mk-b")).await;
    assert_eq!(
        get(keys, &KeySubject::Tenant).await,
        KeyState::Live(wrapped(3, "mk-a"))
    );
    assert_eq!(
        get(keys, &item("item-1")).await,
        KeyState::Live(wrapped(4, "mk-b"))
    );
}

pub async fn getting_a_destroyed_key_answers_its_position(keys: &dyn KeyStore) {
    let subject = item("item-1");
    make_one(keys, &subject, wrapped(1, "mk-a")).await;
    destroy(keys, &subject, 42).await;
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Destroyed {
            at: Position::from(42),
            under: Some(master("mk-a")),
        }
    );
}

// --- destroy ------------------------------------------------------------------------

pub async fn destroying_an_absent_key_leaves_a_mark(keys: &dyn KeyStore) {
    let subject = item("never-made");
    destroy(keys, &subject, 5).await;
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Destroyed {
            at: Position::from(5),
            under: None,
        }
    );
}

pub async fn destroying_a_live_key_leaves_a_mark_in_its_place(keys: &dyn KeyStore) {
    let subject = item("item-1");
    let kept = item("item-2");
    make_one(keys, &subject, wrapped(1, "mk-a")).await;
    make_one(keys, &kept, wrapped(2, "mk-a")).await;
    destroy(keys, &subject, 9).await;
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Destroyed {
            at: Position::from(9),
            under: Some(master("mk-a")),
        }
    );
    assert_eq!(get(keys, &kept).await, KeyState::Live(wrapped(2, "mk-a")));
}

pub async fn destroying_a_destroyed_key_is_idempotent(keys: &dyn KeyStore) {
    let subject = item("item-1");
    make_one(keys, &subject, wrapped(1, "mk-a")).await;
    destroy(keys, &subject, 9).await;
    // The second erasure does not move the mark: it says when the key went.
    destroy(keys, &subject, 12).await;
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Destroyed {
            at: Position::from(9),
            under: Some(master("mk-a")),
        }
    );
}

pub async fn keeping_a_mark_names_its_master(keys: &dyn KeyStore) {
    let subject = item("item-1");
    keys.mark_destroyed(
        &tenant(),
        &subject,
        Position::from(7),
        Some(&master("mk-old")),
    )
    .await
    .unwrap();
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Destroyed {
            at: Position::from(7),
            under: Some(master("mk-old")),
        }
    );
    // A live key in its place is replaced by the mark; one destroyed before
    // keeps its own.
    let live = item("item-2");
    make_one(keys, &live, wrapped(3, "mk-new")).await;
    keys.mark_destroyed(&tenant(), &live, Position::from(8), Some(&master("mk-old")))
        .await
        .unwrap();
    assert_eq!(
        get(keys, &live).await,
        KeyState::Destroyed {
            at: Position::from(8),
            under: Some(master("mk-old")),
        }
    );
    keys.mark_destroyed(&tenant(), &subject, Position::from(12), None)
        .await
        .unwrap();
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Destroyed {
            at: Position::from(7),
            under: Some(master("mk-old")),
        }
    );
}

// --- rewrap -------------------------------------------------------------------------

pub async fn rewrapping_an_absent_key_does_nothing(keys: &dyn KeyStore) {
    let subject = item("never-made");
    let done = keys
        .rewrap(&tenant(), &subject, &master("mk-a"), wrapped(5, "mk-b"))
        .await
        .unwrap();
    assert_eq!(done, Rewrapped::Unchanged);
    assert_eq!(get(keys, &subject).await, KeyState::Absent);
}

pub async fn rewrapping_a_key_under_the_old_master_replaces_it(keys: &dyn KeyStore) {
    let subject = item("item-1");
    make_one(keys, &subject, wrapped(1, "mk-a")).await;
    let done = keys
        .rewrap(&tenant(), &subject, &master("mk-a"), wrapped(6, "mk-b"))
        .await
        .unwrap();
    assert_eq!(done, Rewrapped::Rewrapped);
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Live(wrapped(6, "mk-b"))
    );
}

pub async fn rewrapping_a_key_already_under_the_new_master_does_nothing(keys: &dyn KeyStore) {
    let subject = item("item-1");
    make_one(keys, &subject, wrapped(6, "mk-b")).await;
    // Asked again after a rotation that got this far: the key is not under
    // the old master any more, so it is left as it is.
    let done = keys
        .rewrap(&tenant(), &subject, &master("mk-a"), wrapped(7, "mk-b"))
        .await
        .unwrap();
    assert_eq!(done, Rewrapped::Unchanged);
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Live(wrapped(6, "mk-b"))
    );
}

pub async fn rewrapping_a_destroyed_key_does_nothing(keys: &dyn KeyStore) {
    let subject = item("item-1");
    make_one(keys, &subject, wrapped(1, "mk-a")).await;
    destroy(keys, &subject, 3).await;
    let done = keys
        .rewrap(&tenant(), &subject, &master("mk-a"), wrapped(6, "mk-b"))
        .await
        .unwrap();
    assert_eq!(done, Rewrapped::Unchanged);
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Destroyed {
            at: Position::from(3),
            under: Some(master("mk-a")),
        }
    );
}

// --- groups, scans, tenants ---------------------------------------------------------

pub async fn a_group_is_made_together(keys: &dyn KeyStore) {
    make_one(keys, &item("item-2"), wrapped(2, "mk-a")).await;
    let made = keys
        .make(
            &tenant(),
            &[
                (item("item-1"), wrapped(1, "mk-a")),
                (item("item-2"), wrapped(9, "mk-a")),
                (item("item-3"), wrapped(3, "mk-a")),
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        made,
        vec![wrapped(1, "mk-a"), wrapped(2, "mk-a"), wrapped(3, "mk-a")]
    );
    // A group with one destroyed subject makes nothing at all.
    destroy(keys, &item("item-4"), 8).await;
    let refused = keys
        .make(
            &tenant(),
            &[
                (item("item-5"), wrapped(5, "mk-a")),
                (item("item-4"), wrapped(4, "mk-a")),
            ],
        )
        .await;
    assert!(
        matches!(refused, Err(KeyError::Destroyed { .. })),
        "{refused:?}"
    );
    assert_eq!(get(keys, &item("item-5")).await, KeyState::Absent);
}

pub async fn a_scan_runs_in_subject_order_and_is_bounded(keys: &dyn KeyStore) {
    for (name, fill) in [("item-c", 3), ("item-a", 1), ("item-b", 2)] {
        make_one(keys, &item(name), wrapped(fill, "mk-a")).await;
    }
    make_one(keys, &KeySubject::Tenant, wrapped(9, "mk-a")).await;
    destroy(keys, &item("item-b"), 4).await;
    let names = |page: &[(KeySubject, KeyState)]| -> Vec<String> {
        page.iter().map(|(subject, _)| subject.name()).collect()
    };
    let first = keys.scan(&tenant(), None, 2).await.unwrap();
    assert_eq!(names(&first), vec!["item:item-a", "item:item-b"]);
    assert_eq!(
        first[1].1,
        KeyState::Destroyed {
            at: Position::from(4),
            under: Some(master("mk-a"))
        }
    );
    let rest = keys.scan(&tenant(), Some(&first[1].0), 10).await.unwrap();
    assert_eq!(names(&rest), vec!["item:item-c", "tenant"]);
    assert_eq!(rest[1].1, KeyState::Live(wrapped(9, "mk-a")));
    let past_the_end = keys
        .scan(&tenant(), Some(&KeySubject::Tenant), 10)
        .await
        .unwrap();
    assert_eq!(past_the_end, Vec::new());
}

pub async fn tenants_hold_separate_keys(keys: &dyn KeyStore) {
    let subject = item("item-1");
    make_one(keys, &subject, wrapped(1, "mk-a")).await;
    assert_eq!(
        keys.get(&other_tenant(), &subject).await.unwrap(),
        KeyState::Absent
    );
    keys.destroy(
        &other_tenant(),
        std::slice::from_ref(&subject),
        Position::from(2),
    )
    .await
    .unwrap();
    assert_eq!(
        get(keys, &subject).await,
        KeyState::Live(wrapped(1, "mk-a"))
    );
    let other = keys.scan(&other_tenant(), None, 10).await.unwrap();
    assert_eq!(
        other,
        vec![(
            subject,
            KeyState::Destroyed {
                at: Position::from(2),
                under: None
            }
        )]
    );
}
