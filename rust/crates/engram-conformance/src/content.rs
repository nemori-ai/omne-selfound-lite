//! The content port's conformance cases: what any backend that holds media
//! bytes must do, whatever it is built on.
//!
//! Property guarded: bytes are stored under the digest of what they are,
//! once, per tenant, and come back as they went in. A digest that has no
//! bytes is named as missing, never answered with nothing.
//!
//! Each case is a function over the port and gets a backend of its own,
//! holding nothing.

#![expect(
    clippy::unwrap_used,
    reason = "in a test helper a failed unwrap is the failing assertion"
)]
#![expect(
    clippy::missing_assert_message,
    reason = "each case is one test: its name and the two values shown say what failed"
)]

use engram_contract::{Digest, TenantId};
use engram_data::ports::{ContentError, ContentStore};
use engram_data::record::sha256_hex;

fn tenant() -> TenantId {
    TenantId::try_from("tenant-a").unwrap()
}

fn digest_of(bytes: &[u8]) -> Digest {
    Digest::try_from(format!("sha256:{}", sha256_hex(bytes))).unwrap()
}

const BYTES: &[u8] = b"0123456789 the bytes of one media item";

/// Store [`BYTES`] and give their digest.
async fn stored(content: &dyn ContentStore) -> Digest {
    let digest = digest_of(BYTES);
    content.put(&tenant(), &digest, BYTES).await.unwrap();
    digest
}

fn length() -> u64 {
    u64::try_from(BYTES.len()).unwrap()
}

/// `put` stores bytes under their own digest and nothing under another's:
/// bytes that are not what the digest says are refused and leave nothing.
/// Putting the same bytes again changes nothing.
pub async fn put_stores_bytes_under_their_own_digest(content: &dyn ContentStore) {
    let digest = stored(content).await;
    assert!(content.put(&tenant(), &digest, BYTES).await.is_ok());
    assert_eq!(
        content.size(&tenant(), &digest).await.unwrap(),
        Some(length())
    );

    let other = digest_of(b"other bytes");
    let refused = content.put(&tenant(), &other, BYTES).await;
    assert!(
        matches!(refused, Err(ContentError::Corrupt(_))),
        "{refused:?}"
    );
    assert_eq!(content.size(&tenant(), &other).await.unwrap(), None);
    // The empty value is a value.
    let empty = digest_of(b"");
    content.put(&tenant(), &empty, b"").await.unwrap();
    assert_eq!(content.size(&tenant(), &empty).await.unwrap(), Some(0));
}

/// `has` is true only for a digest with bytes of exactly the size asked.
pub async fn has_is_true_only_for_bytes_of_that_size(content: &dyn ContentStore) {
    let absent = digest_of(BYTES);
    assert!(!content.has(&tenant(), &absent, length()).await.unwrap());
    let digest = stored(content).await;
    assert!(content.has(&tenant(), &digest, length()).await.unwrap());
    assert!(!content.has(&tenant(), &digest, length() + 1).await.unwrap());
    assert!(!content.has(&tenant(), &digest, 0).await.unwrap());
}

/// `size` is the stored byte count, and nothing for a digest without bytes.
pub async fn size_is_the_stored_byte_count(content: &dyn ContentStore) {
    assert_eq!(
        content.size(&tenant(), &digest_of(BYTES)).await.unwrap(),
        None
    );
    let digest = stored(content).await;
    assert_eq!(
        content.size(&tenant(), &digest).await.unwrap(),
        Some(length())
    );
}

/// `verify` passes for bytes that are what their digest says and names a
/// digest without bytes as missing.
pub async fn verify_passes_stored_bytes_and_names_missing_ones(content: &dyn ContentStore) {
    let missing = content.verify(&tenant(), &digest_of(BYTES)).await;
    assert!(matches!(missing, Err(ContentError::Missing)), "{missing:?}");
    let digest = stored(content).await;
    assert!(content.verify(&tenant(), &digest).await.is_ok());
}

/// `read_range` gives the bytes from `start` through `end`, both included;
/// a range that runs backwards is refused, and a digest without bytes is
/// missing.
pub async fn read_range_gives_the_bytes_between_both_ends(content: &dyn ContentStore) {
    let missing = content.read_range(&tenant(), &digest_of(BYTES), 0, 0).await;
    assert!(matches!(missing, Err(ContentError::Missing)), "{missing:?}");
    let digest = stored(content).await;
    let last = length() - 1;
    for (start, end) in [(0, 0), (0, 9), (3, 7), (last, last), (0, last)] {
        let bytes = content.read_range(&tenant(), &digest, start, end).await;
        let expected = &BYTES[usize::try_from(start).unwrap()..=usize::try_from(end).unwrap()];
        assert_eq!(bytes.unwrap(), expected, "{start}..={end}");
    }
    let backwards = content.read_range(&tenant(), &digest, 5, 4).await;
    assert!(
        matches!(backwards, Err(ContentError::InvalidRange(_))),
        "{backwards:?}"
    );
    let past = content.read_range(&tenant(), &digest, 0, length()).await;
    assert!(past.is_err(), "a range past the last byte is not padded");
}

/// Each tenant has content of its own: what one stored, another has not.
pub async fn tenants_hold_separate_content(content: &dyn ContentStore) {
    let other = TenantId::try_from("tenant-b").unwrap();
    let digest = stored(content).await;
    assert!(!content.has(&other, &digest, length()).await.unwrap());
    assert_eq!(content.size(&other, &digest).await.unwrap(), None);
    let missing = content.verify(&other, &digest).await;
    assert!(matches!(missing, Err(ContentError::Missing)), "{missing:?}");
    let unread = content.read_range(&other, &digest, 0, 0).await;
    assert!(matches!(unread, Err(ContentError::Missing)), "{unread:?}");
}
