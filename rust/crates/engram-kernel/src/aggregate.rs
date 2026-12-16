//! Violations grouped for an answer that stays readable however many
//! there are.
//!
//! Each violation falls into the bucket of its key: the aggregation key,
//! the rule, the layer and the severity. The counts of the buckets add up
//! to the number of violations; every key that occurs has a bucket with a
//! count above zero; and when the answer says it is not truncated, the
//! buckets it gives are all of them.

use std::collections::BTreeMap;

use crate::constraint::Severity;

/// What violations of one rule on one target have in common.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BucketKey {
    pub severity: Severity,
    pub rule: String,
    pub layer: u64,
    pub aggregation_key: String,
}

/// The violations of one key: how many, and the first few as samples.
#[derive(Debug, PartialEq)]
pub struct Bucket<'a, T> {
    pub key: BucketKey,
    pub count: u64,
    pub samples: Vec<&'a T>,
}

/// The buckets of a list of violations, and whether some were left out.
#[derive(Debug, PartialEq)]
pub struct Aggregated<'a, T> {
    pub buckets: Vec<Bucket<'a, T>>,
    pub truncated: bool,
}

/// Group `items` by the key `key_of` gives each. Buckets come errors first,
/// then warnings, then notes; within a severity the larger first; between
/// equal counts by key. A bucket keeps at most `samples` of its items, the
/// first in the order given. At most `at_most` buckets are given; when
/// there are more, `truncated` says so.
pub fn aggregate<'a, T>(
    items: &'a [T],
    key_of: impl Fn(&T) -> BucketKey,
    samples: usize,
    at_most: usize,
) -> Aggregated<'a, T> {
    let mut grouped: BTreeMap<BucketKey, (u64, Vec<&'a T>)> = BTreeMap::new();
    for item in items {
        let (count, kept) = grouped.entry(key_of(item)).or_default();
        *count += 1;
        if kept.len() < samples {
            kept.push(item);
        }
    }
    let mut buckets: Vec<Bucket<'a, T>> = grouped
        .into_iter()
        .map(|(key, (count, samples))| Bucket {
            key,
            count,
            samples,
        })
        .collect();
    buckets.sort_by(|a, b| {
        a.key
            .severity
            .cmp(&b.key.severity)
            .then(b.count.cmp(&a.count))
            .then(a.key.cmp(&b.key))
    });
    let truncated = buckets.len() > at_most;
    buckets.truncate(at_most);
    Aggregated { buckets, truncated }
}
