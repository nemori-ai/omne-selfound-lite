//! The key layout: what the bytes of a key promise to every reader.
//!
//! Property guarded: a key parses back to the parts it was built from; the
//! range of a family holds that family's keys and no other's; an item's
//! versions sort in numeric order, so a scan newest first is a scan in
//! descending key order; a cursor range starts just after its cursor. One
//! key that sorts where its range does not look, and a read misses it on
//! every backend alike.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]

mod common;

use common::mem::{item_id, path};
use engram_data::keys::{self, DEFAULT_DOMAIN};
use engram_data::ports::KeyRange;

fn holds(range: &KeyRange, key: &[u8]) -> bool {
    range.start.as_slice() <= key && key < range.end.as_slice()
}

#[test]
fn a_key_parses_back_to_its_parts() {
    let id = item_id("0190aaaa-item");
    let other = item_id("0190bbbb-item");
    assert_eq!(keys::item_of(&keys::item(&id)), Some(id.clone()));
    assert_eq!(
        keys::path_of(
            DEFAULT_DOMAIN,
            &keys::path(DEFAULT_DOMAIN, &path("dir/a.md"))
        ),
        Some(path("dir/a.md"))
    );
    assert_eq!(
        keys::version_of(&keys::version(&id, 513)),
        Some((id.clone(), 513))
    );
    assert_eq!(
        keys::cited_of(&keys::cited(&id, &other)),
        Some((id.clone(), other))
    );
}

/// A parser answers only for keys of its own family, and a path parser only
/// for its own domain: a key of another family is not mistaken for one.
#[test]
fn a_parser_refuses_a_key_of_another_family() {
    let id = item_id("0190aaaa-item");
    let item = keys::item(&id);
    let body = keys::body(&id);
    let at = keys::path(DEFAULT_DOMAIN, &path("a.md"));
    let row = keys::version(&id, 1);
    let cited = keys::cited(&id, &id);
    assert_eq!(keys::item_of(&body), None);
    assert_eq!(keys::item_of(&row), None);
    assert_eq!(keys::path_of(DEFAULT_DOMAIN, &item), None);
    assert_eq!(keys::path_of("other", &at), None);
    assert_eq!(keys::path_of("def", &at), None);
    assert_eq!(keys::version_of(&item), None);
    assert_eq!(keys::version_of(&cited), None);
    assert_eq!(keys::cited_of(&row), None);
    assert_eq!(keys::cited_of(&at), None);
}

#[test]
fn a_family_range_holds_its_keys_and_no_others() {
    let id = item_id("0190aaaa-item");
    let every = [
        keys::item(&id),
        keys::body(&id),
        keys::path(DEFAULT_DOMAIN, &path("a.md")),
        keys::version(&id, 1),
        keys::cited(&id, &id),
    ];
    let ranges = [
        (keys::items(), 0),
        (keys::all_paths(DEFAULT_DOMAIN), 2),
        (keys::all_versions(), 3),
        (keys::all_cited(), 4),
    ];
    for (range, own) in ranges {
        for (index, key) in every.iter().enumerate() {
            assert_eq!(holds(&range, key), index == own, "range {own}, key {index}");
        }
    }
    assert!(!holds(
        &keys::all_paths(DEFAULT_DOMAIN),
        &keys::path("default2", &path("a.md"))
    ));
}

/// The range of one digest's references holds that digest's keys and no
/// other's, and no key of any other family.
#[test]
fn a_digest_range_holds_its_references_and_no_others() {
    let one = "sha256:aa";
    let two = "sha256:ab";
    let id = item_id("0190aaaa-item");
    let mine = [
        keys::refs(one, &id),
        keys::refs(one, &item_id("0190bbbb-item")),
    ];
    let range = keys::refs_of_digest(one);
    for key in &mine {
        assert!(holds(&range, key));
        assert_eq!(
            keys::refs_of(key).map(|(digest, _)| digest),
            Some(one.to_owned())
        );
    }
    for key in [
        keys::refs(two, &id),
        keys::raw(one),
        keys::erased(&id),
        keys::item(&id),
    ] {
        assert!(!holds(&range, &key));
    }
}

/// Versions are eight bytes big-endian: 2 sorts before 10 and 255 before
/// 256, which their decimal or little-endian spellings would not.
#[test]
fn versions_sort_in_numeric_order_within_their_item() {
    let id = item_id("0190aaaa-item");
    let longer = item_id("0190aaaa-item-2");
    let numbers = [1u64, 2, 9, 10, 255, 256, 65_536, u64::MAX];
    let rows: Vec<Vec<u8>> = numbers.iter().map(|n| keys::version(&id, *n)).collect();
    assert!(rows.is_sorted(), "numeric order is byte order");

    let all = keys::versions(&id, None);
    let below_256 = keys::versions(&id, Some(256));
    for (number, row) in numbers.iter().zip(&rows) {
        assert!(holds(&all, row), "version {number}");
        assert_eq!(holds(&below_256, row), *number < 256, "version {number}");
    }
    // An item whose id starts with this one's is another item.
    assert!(!holds(&all, &keys::version(&longer, 1)));
    assert!(!holds(&keys::versions(&longer, None), &rows[0]));
}

#[test]
fn a_path_range_is_a_prefix_and_resumes_just_after_its_cursor() {
    let key = |at: &str| keys::path(DEFAULT_DOMAIN, &path(at));
    let under = keys::paths(DEFAULT_DOMAIN, "dir/", None);
    assert!(holds(&under, &key("dir/a.md")));
    assert!(holds(&under, &key("dir/sub/b.md")));
    assert!(!holds(&under, &key("dir0.md")));
    assert!(!holds(&under, &key("di.md")));
    assert!(holds(&keys::paths(DEFAULT_DOMAIN, "", None), &key("z.md")));

    let resumed = keys::paths(DEFAULT_DOMAIN, "dir/", Some(&path("dir/b.md")));
    assert!(!holds(&resumed, &key("dir/a.md")));
    assert!(
        !holds(&resumed, &key("dir/b.md")),
        "the cursor itself is past"
    );
    assert!(holds(&resumed, &key("dir/b.md2")));
    assert!(holds(&resumed, &key("dir/c.md")));
    assert_eq!(resumed.end, under.end);

    // A cursor that sorts before the prefix does not let earlier paths in.
    let early = keys::paths(DEFAULT_DOMAIN, "dir/", Some(&path("a.md")));
    assert_eq!(early, under);
}

#[test]
fn a_citer_range_is_one_source_and_resumes_just_after_its_cursor() {
    let source = item_id("0190aaaa-source");
    let other = item_id("0190aaaa-source-2");
    let (a, b, c) = (item_id("citer-a"), item_id("citer-b"), item_id("citer-c"));
    let all = keys::citers(&source, None);
    assert!(holds(&all, &keys::cited(&source, &a)));
    assert!(!holds(&all, &keys::cited(&other, &a)));
    let resumed = keys::citers(&source, Some(&b));
    assert!(!holds(&resumed, &keys::cited(&source, &a)));
    assert!(!holds(&resumed, &keys::cited(&source, &b)));
    assert!(holds(&resumed, &keys::cited(&source, &c)));
}

/// The erasure keys, and the key a reclaim records its reach under, are the
/// bytes an existing copy of the store already holds: a changed family byte
/// would make every copy lose the erasures it records, report a different
/// "last erasure" position, or read history from before a reclaim.
#[test]
fn the_erasure_keys_keep_the_bytes_they_were_committed_as() {
    let id = item_id("0190aaaa-item");
    assert_eq!(keys::last_erasure(), b"q".to_vec());
    assert_eq!(keys::earliest(), b"x".to_vec());
    let mut erased = vec![b'z', 0];
    erased.extend_from_slice(id.as_bytes());
    assert_eq!(keys::erased(&id), erased);
    assert_eq!(keys::erased_of(&keys::erased(&id)), Some(id.clone()));
    assert_eq!(keys::erased_of(&keys::last_erasure()), None);
    assert_eq!(keys::erased_of(&keys::item(&id)), None);
}
