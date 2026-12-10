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
use engram_data::ports::{IndexError, IndexMark, IndexOp, KeywordIndex, KeywordQuery, PassageDoc};

fn tenant(name: &str) -> TenantId {
    TenantId::try_from(name).unwrap()
}

fn mark(watermark: u64) -> IndexMark {
    IndexMark {
        watermark: Position::from(watermark),
        fingerprint: "test".to_owned(),
    }
}

/// Replace an item's passages with one passage holding `text`.
fn op(item: &str, path: &str, text: &str) -> IndexOp {
    IndexOp::ReplaceItem {
        item_id: ItemId::try_from(item).unwrap(),
        passages: vec![PassageDoc {
            path: Path::try_from(path).unwrap(),
            version: Version::from(std::num::NonZeroU64::new(1).unwrap()),
            start: 0,
            end: u64::try_from(text.len()).unwrap() - 1,
            text: text.to_owned(),
            origin: Origin::Original,
        }],
    }
}

fn query(text: &str) -> KeywordQuery {
    KeywordQuery {
        text: text.to_owned(),
        all_terms: true,
        prefix: None,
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
