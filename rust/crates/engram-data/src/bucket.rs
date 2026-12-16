//! A rejection as the tools give it: the violations in buckets, the first
//! of them flat, and how many there were.
//!
//! Buckets are by rule and target, so there are as many as the rules a
//! batch broke on the types it wrote: few, and all of them are given. The
//! flat list is cut after its first [`FLAT`]; a caller that read only
//! `violations` before still reads the first of them.

use engram_contract::{
    Violation, ViolationBucket, ViolationBucketAggregationKey, ViolationBucketRule,
    ViolationBucketSeverity, ViolationSeverity,
};
use engram_kernel::aggregate::{BucketKey, aggregate};
use engram_kernel::constraint::Severity;

/// How many violations a rejection gives flat.
pub const FLAT: usize = 50;
/// How many violations a bucket gives as samples.
pub const SAMPLES: usize = 3;

/// A rejection's violations, ready for the wire.
#[derive(Debug)]
pub struct Rejection {
    /// The first [`FLAT`] violations, in the order found.
    pub violations: Vec<Violation>,
    pub buckets: Vec<ViolationBucket>,
    /// How many violations there were.
    pub total: u64,
}

/// The key a violation is counted under. One that names no rule is a
/// layer-1 error of its code; its target is the first segment of its path,
/// when it has one.
fn key_of(violation: &Violation) -> BucketKey {
    let code = violation.code.to_string();
    let rule = violation
        .rule
        .as_ref()
        .map_or_else(|| code.clone(), |rule| rule.as_str().to_owned());
    let aggregation_key = violation.aggregation_key.as_ref().map_or_else(
        || match &violation.path {
            Some(path) => {
                let first = path.as_str().split('/').next().unwrap_or_default();
                format!("{rule} @ {first}")
            }
            None => rule.clone(),
        },
        |key| key.as_str().to_owned(),
    );
    BucketKey {
        severity: match violation.severity {
            None | Some(ViolationSeverity::Error) => Severity::Error,
            Some(ViolationSeverity::Warning) => Severity::Warning,
            Some(ViolationSeverity::Info) => Severity::Info,
        },
        rule,
        layer: violation.layer.map_or(1, std::num::NonZeroU64::get),
        aggregation_key,
    }
}

impl From<Vec<Violation>> for Rejection {
    fn from(violations: Vec<Violation>) -> Self {
        let total = u64::try_from(violations.len()).unwrap_or(u64::MAX);
        let buckets = aggregate(&violations, key_of, SAMPLES, usize::MAX)
            .buckets
            .into_iter()
            .map(|bucket| {
                let BucketKey {
                    severity,
                    rule,
                    layer,
                    aggregation_key,
                } = bucket.key;
                // Each part is what the contract asks: a rule is a code or a
                // rule's name, a key holds the rule, a layer runs from 1 and a
                // bucket counts at least the one violation that made it.
                ViolationBucket {
                    rule: ViolationBucketRule::try_from(rule).expect("a rule is never empty"),
                    layer: std::num::NonZeroU64::new(layer).expect("layers run from 1"),
                    severity: match severity {
                        Severity::Error => ViolationBucketSeverity::Error,
                        Severity::Warning => ViolationBucketSeverity::Warning,
                        Severity::Info => ViolationBucketSeverity::Info,
                    },
                    aggregation_key: ViolationBucketAggregationKey::try_from(aggregation_key)
                        .expect("a key holds its rule"),
                    count: std::num::NonZeroU64::new(bucket.count)
                        .expect("a bucket holds a violation"),
                    samples: bucket.samples.into_iter().cloned().collect(),
                }
            })
            .collect();
        let mut violations = violations;
        violations.truncate(FLAT);
        Self {
            violations,
            buckets,
            total,
        }
    }
}
