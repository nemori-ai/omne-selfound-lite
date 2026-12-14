//! Violations in buckets: the three guarantees and the order.
//!
//! Guards C16 in the kernel: the counts of the buckets add up to the number
//! of violations, every key that occurs has a bucket with a positive count,
//! an answer that is not truncated gives every bucket, buckets come errors
//! first and then the larger first, and a bucket keeps the first of its
//! violations as samples. Counting a bucket once, keeping the last samples,
//! or truncating without saying so turns these red.

#![expect(
    clippy::unwrap_used,
    reason = "in a test a failed unwrap is the failing assertion"
)]

use std::collections::BTreeSet;

use engram_kernel::aggregate::{BucketKey, aggregate};
use engram_kernel::constraint::Severity;

/// A violation as far as aggregation sees it: its key and where it came.
#[derive(Debug, PartialEq)]
struct Seen {
    key: BucketKey,
    at: usize,
}

fn key(severity: Severity, rule: &str) -> BucketKey {
    BucketKey {
        severity,
        rule: rule.to_owned(),
        layer: 3,
        aggregation_key: format!("{rule} @ depends_on"),
    }
}

/// A small, seeded generator: the same seed gives the same list.
struct Choose(u64);

impl Choose {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % u64::try_from(bound).unwrap()).unwrap()
    }
}

#[test]
fn one_hundred_fifty_violations_of_two_rules_are_two_buckets() {
    let items: Vec<Seen> = (0..150)
        .map(|at| Seen {
            key: if at % 3 == 0 {
                key(Severity::Error, "topology.functional")
            } else {
                key(Severity::Error, "topology.acyclic")
            },
            at,
        })
        .collect();
    let grouped = aggregate(&items, |seen| seen.key.clone(), 3, 50);
    assert!(!grouped.truncated);
    let summary: Vec<(&str, u64, Vec<usize>)> = grouped
        .buckets
        .iter()
        .map(|bucket| {
            (
                bucket.key.rule.as_str(),
                bucket.count,
                bucket.samples.iter().map(|seen| seen.at).collect(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("topology.acyclic", 100, vec![1, 2, 4]),
            ("topology.functional", 50, vec![0, 3, 6]),
        ]
    );
}

#[test]
fn on_random_lists_the_buckets_keep_their_three_guarantees_and_their_order() {
    let rules = ["a", "b", "c", "d", "e", "f"];
    let severities = [Severity::Error, Severity::Warning, Severity::Info];
    for round in 0..200 {
        let mut choose = Choose(0x2545_f491_4f6c_dd1d ^ u64::try_from(round).unwrap());
        let items: Vec<Seen> = (0..choose.below(80))
            .map(|at| Seen {
                key: key(
                    severities[choose.below(3)],
                    rules[choose.below(rules.len())],
                ),
                at,
            })
            .collect();
        let at_most = 1 + choose.below(8);
        let grouped = aggregate(&items, |seen| seen.key.clone(), 3, at_most);
        let keys: BTreeSet<&BucketKey> = items.iter().map(|seen| &seen.key).collect();
        assert_eq!(grouped.truncated, keys.len() > at_most, "round {round}");
        assert!(grouped.buckets.len() <= at_most);
        if !grouped.truncated {
            let total: u64 = grouped.buckets.iter().map(|bucket| bucket.count).sum();
            assert_eq!(total, u64::try_from(items.len()).unwrap(), "round {round}");
            let given: BTreeSet<&BucketKey> =
                grouped.buckets.iter().map(|bucket| &bucket.key).collect();
            assert_eq!(given, keys, "round {round}");
        }
        for bucket in &grouped.buckets {
            let of_key: Vec<&Seen> = items.iter().filter(|seen| seen.key == bucket.key).collect();
            assert!(bucket.count > 0);
            assert_eq!(bucket.count, u64::try_from(of_key.len()).unwrap());
            let first: Vec<&Seen> = of_key.into_iter().take(3).collect();
            assert_eq!(bucket.samples, first, "round {round}");
        }
        for pair in grouped.buckets.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            assert!(
                (a.key.severity, std::cmp::Reverse(a.count), &a.key)
                    < (b.key.severity, std::cmp::Reverse(b.count), &b.key),
                "round {round}: {:?} before {:?}",
                a.key,
                b.key
            );
        }
    }
}
