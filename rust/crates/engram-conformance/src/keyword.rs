//! The keyword port's conformance cases: what any backend that holds the
//! keyword side-band must do, whatever it is built on.
//!
//! Property guarded: the index holds, per tenant, the passages it was last
//! given for each item and the mark it was given with them, and a search
//! sees those and no others.
//!
//! Each case is a function over the port and gets an index of its own,
//! holding nothing.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]
#![expect(
    clippy::missing_assert_message,
    reason = "each case is one test: its name and the two values shown say what failed"
)]

use engram_contract::{ItemId, Origin, Path, Position, TenantId, Version};
use engram_data::ports::{
    Area, IndexError, IndexMark, IndexOp, KeywordIndex, KeywordQuery, PassageDoc, Seen,
};

fn tenant(name: &str) -> TenantId {
    TenantId::try_from(name).unwrap()
}

fn mark(watermark: u64) -> IndexMark {
    IndexMark {
        watermark: Position::from(watermark),
        fingerprint: "test".to_owned(),
        purged: Position::from(0u64),
    }
}

/// Replace an item's passages with one passage holding `text`.
fn op(item: &str, path: &str, text: &str) -> IndexOp {
    IndexOp::ReplaceItem {
        item_id: ItemId::try_from(item).unwrap(),
        passages: vec![PassageDoc {
            domain: "default".to_owned(),
            path: Path::try_from(path).unwrap(),
            version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
            start: 0,
            end: u64::try_from(text.len()).unwrap() - 1,
            text: text.to_owned(),
            origin: Origin::Original,
            // The cases that use this helper do not depend on the order of
            // equal scores; the one that does builds its own passages.
            written_at: Position::from(1u64),
            effect_index: 0,
        }],
    }
}

/// Replace an item's passages with one passage holding `text`, written by
/// the record at `position` and the effect `effect_index` of it.
fn written(item: &str, path: &str, text: &str, position: u64, effect_index: u64) -> IndexOp {
    let mut made = op(item, path, text);
    let IndexOp::ReplaceItem { passages, .. } = &mut made else {
        unreachable!("the helper makes a replacement")
    };
    passages[0].written_at = Position::from(position);
    passages[0].effect_index = effect_index;
    made
}

fn query(text: &str) -> KeywordQuery {
    KeywordQuery {
        domain: "default".to_owned(),
        text: text.to_owned(),
        all_terms: true,
        prefix: None,
        seen: Seen::Everything,
        origin: None,
        offset: 0,
        limit: 10,
    }
}

async fn total(index: &dyn KeywordIndex, tenant: &TenantId, text: &str) -> u64 {
    index.search(tenant, &query(text)).await.unwrap().total
}

async fn watermark(index: &dyn KeywordIndex, tenant: &TenantId) -> Option<u64> {
    index
        .mark(tenant)
        .await
        .unwrap()
        .map(|mark| mark.watermark.0)
}

/// Two tenants never see each other's passages or marks.
pub async fn two_tenants_do_not_see_each_other(index: &dyn KeywordIndex) {
    let (a, b) = (tenant("tenant-a"), tenant("tenant-b"));
    index
        .apply(&a, &[op("i1", "a.md", "shared secret alpha")], &mark(1))
        .await
        .unwrap();
    index
        .apply(&b, &[op("i2", "b.md", "other beta")], &mark(4))
        .await
        .unwrap();

    let found = index.search(&a, &query("alpha")).await.unwrap();
    assert_eq!(found.total, 1);
    assert_eq!(found.candidates[0].item_id.to_string(), "i1");
    assert_eq!(total(index, &b, "alpha").await, 0);
    assert_eq!(watermark(index, &a).await, Some(1));
    assert_eq!(watermark(index, &b).await, Some(4));
}

/// Replacing an item's passages drops its old terms, and the mark given
/// with the change is the mark the index has.
pub async fn replacing_an_item_drops_its_old_terms(index: &dyn KeywordIndex) {
    let a = tenant("tenant-a");
    index
        .apply(&a, &[op("i1", "a.md", "old alpha")], &mark(1))
        .await
        .unwrap();
    index
        .apply(&a, &[op("i1", "a.md", "new beta")], &mark(2))
        .await
        .unwrap();
    assert_eq!(total(index, &a, "alpha").await, 0);
    assert_eq!(total(index, &a, "beta").await, 1);
    assert_eq!(watermark(index, &a).await, Some(2));
}

/// A reset leaves an empty index at watermark 0 under the fingerprint it
/// was given.
pub async fn reset_leaves_an_empty_index_at_zero(index: &dyn KeywordIndex) {
    let a = tenant("tenant-a");
    index
        .apply(&a, &[op("i1", "a.md", "alpha")], &mark(1))
        .await
        .unwrap();
    index.reset(&a, "other").await.unwrap();
    assert_eq!(total(index, &a, "alpha").await, 0);
    let mark = index.mark(&a).await.unwrap().unwrap();
    assert_eq!(mark.watermark.0, 0);
    assert_eq!(mark.fingerprint, "other");
}

/// A query with no term in it is refused by name, not answered emptily.
pub async fn a_query_without_terms_is_refused(index: &dyn KeywordIndex) {
    let refused = index.search(&tenant("tenant-a"), &query("   ")).await;
    assert!(matches!(refused, Err(IndexError::NoTerms)), "{refused:?}");
}

/// An empty passage list only drops: the item leaves no passage behind, the
/// other items stay, and the mark still advances. Treating an empty list as
/// nothing to do fails this.
pub async fn an_empty_passage_list_only_drops_the_item(index: &dyn KeywordIndex) {
    let a = tenant("tenant-a");
    index
        .apply(
            &a,
            &[
                op("i1", "a.md", "needle in the first"),
                op("i2", "b.md", "needle in the second"),
            ],
            &mark(2),
        )
        .await
        .unwrap();
    assert_eq!(total(index, &a, "needle").await, 2);

    let drop_first = IndexOp::ReplaceItem {
        item_id: ItemId::try_from("i1").unwrap(),
        passages: Vec::new(),
    };
    index.apply(&a, &[drop_first], &mark(3)).await.unwrap();

    let found = index.search(&a, &query("needle")).await.unwrap();
    assert_eq!(found.total, 1);
    assert_eq!(found.candidates[0].item_id.to_string(), "i2");
    assert_eq!(total(index, &a, "first").await, 0);
    assert_eq!(watermark(index, &a).await, Some(3));
}

/// Where the reader sees is part of the query: a passage is matched and
/// counted only when its path lies, for every party, in one of that
/// party's areas, a prefix less the prefixes cut out of it. A party with no
/// area sees nothing.
pub async fn only_what_the_reader_sees_is_matched_and_counted(index: &dyn KeywordIndex) {
    let a = tenant("tenant-a");
    let ops = [
        op("i1", "notes/a.md", "tide table"),
        op("i2", "notes/secret/b.md", "tide table"),
        op("i3", "plans/c.md", "tide table"),
        op("i4", "other/d.md", "tide table"),
    ];
    index.apply(&a, &ops, &mark(4)).await.unwrap();
    let area = |prefix: &str, except: &[&str]| Area {
        prefix: prefix.to_owned(),
        except: except.iter().map(|cut| (*cut).to_owned()).collect(),
    };
    let seen_by = |parties: Vec<Vec<Area>>| KeywordQuery {
        seen: Seen::Parties(parties),
        ..query("tide")
    };
    let page = index
        .search(
            &a,
            &seen_by(vec![vec![
                area("notes/", &["notes/secret/"]),
                area("plans/", &[]),
            ]]),
        )
        .await
        .unwrap();
    let mut found: Vec<String> = page
        .candidates
        .iter()
        .map(|candidate| candidate.item_id.to_string())
        .collect();
    found.sort();
    assert_eq!(
        (page.total, found),
        (2, vec!["i1".to_owned(), "i3".to_owned()])
    );
    let both = seen_by(vec![vec![area("", &[])], vec![area("notes/secret/", &[])]]);
    assert_eq!(index.search(&a, &both).await.unwrap().total, 1);
    let nobody = seen_by(vec![vec![area("", &[])], Vec::new()]);
    assert_eq!(index.search(&a, &nobody).await.unwrap().total, 0);
    assert_eq!(total(index, &a, "tide").await, 4);

    // A prefix is literal, and only the paths that start with it are in
    // its area: not a neighbour just after it, not one a pattern would
    // match.
    let b = tenant("tenant-b");
    let near = [
        op("j1", "a.b/x.md", "tide table"),
        op("j2", "axb/y.md", "tide table"),
        op("j3", "a.b0.md", "tide table"),
        op("j4", "a.b", "tide table"),
        op("j5", "a.b/é/z.md", "tide table"),
    ];
    index.apply(&b, &near, &mark(5)).await.unwrap();
    for (prefix, except, wanted) in [
        ("a.b/", &[][..], &["j1", "j5"][..]),
        ("a.b", &[][..], &["j1", "j3", "j4", "j5"][..]),
        ("a.b/", &["a.b/é/"][..], &["j1"][..]),
    ] {
        let page = index
            .search(&b, &seen_by(vec![vec![area(prefix, except)]]))
            .await
            .unwrap();
        let mut found: Vec<String> = page
            .candidates
            .iter()
            .map(|candidate| candidate.item_id.to_string())
            .collect();
        found.sort();
        assert_eq!(found, wanted, "{prefix:?} less {except:?}");
    }
}

/// A search is in one domain: the same path in two domains is two items,
/// and each domain's search matches and counts only its own.
pub async fn a_search_matches_only_in_its_domain(index: &dyn KeywordIndex) {
    let a = tenant("tenant-a");
    let in_domain = |item: &str, domain: &str| {
        let mut made = op(item, "notes/a.md", "tide table");
        let IndexOp::ReplaceItem { passages, .. } = &mut made else {
            unreachable!("the helper makes a replacement")
        };
        domain.clone_into(&mut passages[0].domain);
        made
    };
    let ops = [in_domain("d1", "default"), in_domain("r1", "research")];
    index.apply(&a, &ops, &mark(2)).await.unwrap();
    for (domain, item) in [("default", "d1"), ("research", "r1")] {
        let page = index
            .search(
                &a,
                &KeywordQuery {
                    domain: domain.to_owned(),
                    ..query("tide")
                },
            )
            .await
            .unwrap();
        let found: Vec<String> = page
            .candidates
            .iter()
            .map(|candidate| candidate.item_id.to_string())
            .collect();
        assert_eq!((page.total, found), (1, vec![item.to_owned()]), "{domain}");
    }
    let elsewhere = KeywordQuery {
        domain: "other".to_owned(),
        ..query("tide")
    };
    assert_eq!(index.search(&a, &elsewhere).await.unwrap().total, 0);
}

/// A search for any of its terms still needs one of them in a passage when
/// the reader's areas or a prefix narrow it: a filter does not make the
/// terms optional.
pub async fn a_filter_does_not_make_the_terms_optional(index: &dyn KeywordIndex) {
    let a = tenant("tenant-a");
    let ops = [
        op("i1", "notes/a.md", "tide table"),
        op("i2", "notes/b.md", "harbor crane"),
    ];
    index.apply(&a, &ops, &mark(2)).await.unwrap();
    let any = |seen: Seen, prefix: Option<&str>| KeywordQuery {
        all_terms: false,
        seen,
        prefix: prefix.map(|at| Path::try_from(at.to_owned()).unwrap()),
        ..query("tide")
    };
    let area = Area {
        prefix: "notes/".to_owned(),
        except: Vec::new(),
    };
    for asked in [
        any(Seen::Everything, None),
        any(Seen::Parties(vec![vec![area]]), None),
        any(Seen::Everything, Some("notes/")),
    ] {
        let page = index.search(&a, &asked).await.unwrap();
        let found: Vec<String> = page
            .candidates
            .iter()
            .map(|candidate| candidate.item_id.to_string())
            .collect();
        assert_eq!((page.total, found), (1, vec!["i1".to_owned()]), "{asked:?}");
    }
}

/// Passages of equal score are answered in the order they were written: by
/// the record that wrote them, then by the effect in that record, then by
/// where the passage starts in the body. The backend may be given them in
/// any order and over any number of commits, and a page taken at an offset
/// goes on in that order. Ordering equal scores by the backend's own layout
/// turns this red.
pub async fn equal_scores_are_answered_in_written_order(index: &dyn KeywordIndex) {
    let a = tenant("tenant-a");
    let text = "tide table";
    // One commit, the later passage first. `i3` is the second effect of its
    // record and `i4` the first of a later one, so the record decides before
    // the effect does.
    index
        .apply(
            &a,
            &[
                written("i3", "notes/c.md", text, 3, 1),
                written("i1", "notes/a.md", text, 1, 0),
            ],
            &mark(3),
        )
        .await
        .unwrap();
    // Two effects of one record, the later one given first: a backend that
    // answers what it was given in order has them backwards, so the effect
    // index is what puts them right.
    index
        .apply(
            &a,
            &[
                written("i5", "notes/e.md", text, 5, 1),
                written("i4", "notes/d.md", text, 5, 0),
            ],
            &mark(6),
        )
        .await
        .unwrap();
    // One effect with two passages of equal score, the later one first.
    let mut two = written("i2", "notes/b.md", text, 2, 0);
    let IndexOp::ReplaceItem { passages, .. } = &mut two else {
        unreachable!("the helper makes a replacement")
    };
    let later = PassageDoc {
        start: 11,
        end: 20,
        ..passages[0].clone()
    };
    passages.insert(0, later);
    index.apply(&a, &[two], &mark(7)).await.unwrap();

    let page = async |offset: u64| {
        let asked = KeywordQuery {
            offset,
            limit: 1,
            ..query(text)
        };
        let found = index.search(&a, &asked).await.unwrap();
        (
            found.total,
            found
                .candidates
                .iter()
                .map(|candidate| (candidate.item_id.to_string(), candidate.start))
                .collect::<Vec<_>>(),
        )
    };
    for (offset, wanted) in [
        (0, ("i1", 0)),
        (1, ("i2", 0)),
        (2, ("i2", 11)),
        (3, ("i3", 0)),
        (4, ("i4", 0)),
        (5, ("i5", 0)),
    ] {
        assert_eq!(
            page(offset).await,
            (6, vec![(wanted.0.to_owned(), wanted.1)]),
            "the page at offset {offset}"
        );
    }

    // A version written again stands where the new record wrote it.
    index
        .apply(&a, &[written("i1", "notes/a.md", text, 9, 0)], &mark(8))
        .await
        .unwrap();
    let all = KeywordQuery {
        limit: 10,
        ..query(text)
    };
    let found = index.search(&a, &all).await.unwrap();
    let order: Vec<String> = found
        .candidates
        .iter()
        .map(|candidate| candidate.item_id.to_string())
        .collect();
    assert_eq!(found.total, 6);
    assert_eq!(order, ["i2", "i2", "i3", "i4", "i5", "i1"]);
}
