//! The content role's conformance cases: what the data plane's content
//! role must do for media bytes, over any content backend it is built on.
//! Every case runs through the digest-addressed facade, so the backend's
//! own port is exercised underneath without knowing a digest.
//!
//! Property guarded: bytes are stored under the digest of what they are,
//! once, per tenant, and come back as they went in. A digest that has no
//! bytes is named as missing, never answered with nothing.
//!
//! Bytes sent in parts are stored only when the whole of them hashes to the
//! digest. Until then nothing of them can be read or counts as stored, and
//! an upload that is given up, runs out or fails that check leaves nothing.
//! The cases from `begin_starts_an_upload` on walk the upload's table: what
//! each of begin, a part, complete, give up and run out does when there is
//! no upload, one in progress, a completed one and an abandoned one.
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
use std::time::{Duration, SystemTime};

use engram_data::ports::{Begun, ContentError, ContentStore, Upload};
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

// --- uploads in parts ---------------------------------------------------------

/// An object being sent in parts: its bytes, their digest, and the upload.
struct Sending {
    bytes: Vec<u8>,
    digest: Digest,
    upload: Upload,
}

impl Sending {
    /// The bytes cut the way the upload says: every part full but the last.
    fn parts(&self) -> Vec<&[u8]> {
        self.bytes
            .chunks(usize::try_from(self.upload.part_bytes).unwrap())
            .collect()
    }

    fn size(&self) -> u64 {
        u64::try_from(self.bytes.len()).unwrap()
    }

    async fn send(&self, content: &dyn ContentStore, part: u64) -> Result<(), ContentError> {
        let bytes = self.parts()[usize::try_from(part).unwrap()];
        content
            .put_part(&tenant(), &self.upload.id, part, bytes)
            .await
    }

    async fn received(&self, content: &dyn ContentStore) -> Vec<u64> {
        content
            .upload(&tenant(), &self.upload.id)
            .await
            .unwrap()
            .received
    }
}

/// Bytes that take three parts, the last one short, whatever the part size.
fn three_parts_of(part_bytes: u64) -> Vec<u8> {
    let length = usize::try_from(part_bytes).unwrap() * 2 + 3;
    (0..length)
        .map(|index| u8::try_from(index % 251).unwrap())
        .collect()
}

/// Begin an upload of three parts on a store that has none.
async fn sending(content: &dyn ContentStore) -> Sending {
    // The part size is the store's to say: ask with one byte first.
    let probe = digest_of(b"?");
    let Begun::InProgress(asked) = content.begin_upload(&tenant(), &probe, 1).await.unwrap() else {
        panic!("a store holding nothing says the probe's bytes exist");
    };
    content.abort_upload(&tenant(), &asked.id).await.unwrap();

    let bytes = three_parts_of(asked.part_bytes);
    let digest = digest_of(&bytes);
    let size = u64::try_from(bytes.len()).unwrap();
    let Begun::InProgress(upload) = content
        .begin_upload(&tenant(), &digest, size)
        .await
        .unwrap()
    else {
        panic!("bytes nobody sent are said to exist");
    };
    Sending {
        bytes,
        digest,
        upload,
    }
}

/// Nothing of these bytes can be read or counts as stored.
async fn assert_nothing_stored(content: &dyn ContentStore, sending: &Sending) {
    let (digest, size) = (&sending.digest, sending.size());
    assert_eq!(content.size(&tenant(), digest).await.unwrap(), None);
    assert!(!content.has(&tenant(), digest, size).await.unwrap());
    let unverified = content.verify(&tenant(), digest).await;
    assert!(
        matches!(unverified, Err(ContentError::Missing)),
        "{unverified:?}"
    );
    let unread = content.read_range(&tenant(), digest, 0, 0).await;
    assert!(matches!(unread, Err(ContentError::Missing)), "{unread:?}");
}

/// No upload goes by this id now: a part and a completion are refused as
/// not found, and giving it up changes nothing.
async fn assert_no_upload(content: &dyn ContentStore, sending: &Sending) {
    let part = sending.send(content, 0).await;
    assert!(
        matches!(part, Err(ContentError::UploadNotFound)),
        "{part:?}"
    );
    let completed = content.complete_upload(&tenant(), &sending.upload.id).await;
    assert!(
        matches!(completed, Err(ContentError::UploadNotFound)),
        "{completed:?}"
    );
    let asked = content.upload(&tenant(), &sending.upload.id).await;
    assert!(
        matches!(asked, Err(ContentError::UploadNotFound)),
        "{asked:?}"
    );
    assert!(
        content
            .abort_upload(&tenant(), &sending.upload.id)
            .await
            .is_ok()
    );
}

/// No upload, begin: an upload starts with no part received, cut into
/// parts of a size the store names. When the digest already has bytes of
/// that size there is nothing to send.
pub async fn begin_starts_an_upload_or_says_the_bytes_exist(content: &dyn ContentStore) {
    let sending = sending(content).await;
    assert!(sending.upload.part_bytes > 0);
    assert_eq!(sending.upload.received, Vec::<u64>::new());
    assert_nothing_stored(content, &sending).await;

    let digest = stored(content).await;
    let begun = content.begin_upload(&tenant(), &digest, length()).await;
    assert_eq!(begun.unwrap(), Begun::Exists);
    // The same digest cannot be the digest of bytes of another size.
    let other_size = content.begin_upload(&tenant(), &digest, length() + 1).await;
    assert!(other_size.is_err(), "{other_size:?}");
}

/// No upload, a part, complete, give up: an id nothing was begun under is
/// not found, and giving it up changes nothing. An upload belongs to the
/// tenant that began it, so to another tenant its id is such an id.
pub async fn without_an_upload_there_is_nothing_to_send_to(content: &dyn ContentStore) {
    let sending = sending(content).await;
    let other = TenantId::try_from("tenant-b").unwrap();
    let id = &sending.upload.id;
    let part = content.put_part(&other, id, 0, sending.parts()[0]).await;
    assert!(
        matches!(part, Err(ContentError::UploadNotFound)),
        "{part:?}"
    );
    let completed = content.complete_upload(&other, id).await;
    assert!(
        matches!(completed, Err(ContentError::UploadNotFound)),
        "{completed:?}"
    );
    assert!(content.abort_upload(&other, id).await.is_ok());
    // The tenant that began it still has it.
    sending.send(content, 0).await.unwrap();
    assert_eq!(sending.received(content).await, [0]);
}

/// In progress, begin: the same digest and size give the same upload with
/// the parts it has, so a sender that lost its connection goes on.
pub async fn beginning_again_goes_on_with_the_parts_received(content: &dyn ContentStore) {
    let sending = sending(content).await;
    sending.send(content, 2).await.unwrap();
    sending.send(content, 0).await.unwrap();
    let again = content
        .begin_upload(&tenant(), &sending.digest, sending.size())
        .await
        .unwrap();
    assert_eq!(
        again,
        Begun::InProgress(Upload {
            received: vec![0, 2],
            ..sending.upload.clone()
        })
    );
}

/// In progress, a part: it is received once. The same bytes again change
/// nothing; other bytes under the same number, a number past the last
/// part, and a part of another size than declared are each refused, and
/// what was received stays as it was.
pub async fn a_part_is_received_once_and_only_as_declared(content: &dyn ContentStore) {
    let sending = sending(content).await;
    let id = &sending.upload.id;
    let parts = sending.parts();
    sending.send(content, 0).await.unwrap();
    sending.send(content, 0).await.unwrap();
    assert_eq!(sending.received(content).await, [0]);

    let refused = |answer: Result<(), ContentError>, what: &str| {
        assert!(
            matches!(answer, Err(ContentError::PartRefused(_))),
            "{what}: {answer:?}"
        );
    };
    let mut other = parts[0].to_vec();
    other[0] ^= 0xff;
    refused(
        content.put_part(&tenant(), id, 0, &other).await,
        "other bytes under a number already received",
    );
    refused(
        content.put_part(&tenant(), id, 3, parts[2]).await,
        "a number past the last part",
    );
    refused(
        content.put_part(&tenant(), id, 1, &parts[1][1..]).await,
        "a short part that is not the last",
    );
    refused(
        content.put_part(&tenant(), id, 2, parts[1]).await,
        "a last part longer than what remains",
    );
    refused(
        content.put_part(&tenant(), id, 2, &[]).await,
        "an empty last part",
    );
    assert_eq!(sending.received(content).await, [0]);
    // What was received first is what completes.
    sending.send(content, 1).await.unwrap();
    sending.send(content, 2).await.unwrap();
    content.complete_upload(&tenant(), id).await.unwrap();
    assert!(content.verify(&tenant(), &sending.digest).await.is_ok());
}

/// In progress, complete, with parts missing: refused, naming the parts,
/// and the upload stays in progress with nothing readable.
pub async fn an_upload_with_parts_missing_stays_in_progress(content: &dyn ContentStore) {
    let sending = sending(content).await;
    sending.send(content, 1).await.unwrap();
    let early = content.complete_upload(&tenant(), &sending.upload.id).await;
    let Err(ContentError::UploadIncomplete { missing }) = early else {
        panic!("completed with parts missing: {early:?}");
    };
    assert_eq!(missing, [0, 2]);
    assert_eq!(sending.received(content).await, [1]);
    assert_nothing_stored(content, &sending).await;
}

/// In progress, complete, with every part: the bytes are stored under the
/// digest as if they had been put whole, and read back across the places
/// they were cut. Until that moment nothing of them is stored.
pub async fn a_completed_upload_is_stored_under_its_digest(content: &dyn ContentStore) {
    let sending = sending(content).await;
    for part in [2, 0, 1] {
        assert_nothing_stored(content, &sending).await;
        sending.send(content, part).await.unwrap();
    }
    assert_nothing_stored(content, &sending).await;
    content
        .complete_upload(&tenant(), &sending.upload.id)
        .await
        .unwrap();

    let (digest, size) = (&sending.digest, sending.size());
    assert_eq!(content.size(&tenant(), digest).await.unwrap(), Some(size));
    assert!(content.has(&tenant(), digest, size).await.unwrap());
    assert!(content.verify(&tenant(), digest).await.is_ok());
    let whole = content.read_range(&tenant(), digest, 0, size - 1).await;
    assert_eq!(whole.unwrap(), sending.bytes);
    let cut = sending.upload.part_bytes;
    let across = content
        .read_range(&tenant(), digest, cut - 1, cut)
        .await
        .unwrap();
    let at = usize::try_from(cut).unwrap();
    assert_eq!(across, &sending.bytes[at - 1..=at]);
}

/// In progress, complete, with bytes that do not hash to the digest:
/// refused as corrupt. The upload is over and nothing of it is left: no
/// bytes under the digest, no upload to send to, and beginning again starts
/// from no parts.
pub async fn bytes_that_do_not_hash_to_the_digest_end_the_upload(content: &dyn ContentStore) {
    let sending = sending(content).await;
    let id = &sending.upload.id;
    let parts = sending.parts();
    let mut wrong = parts[1].to_vec();
    wrong[0] ^= 0xff;
    sending.send(content, 0).await.unwrap();
    content.put_part(&tenant(), id, 1, &wrong).await.unwrap();
    sending.send(content, 2).await.unwrap();

    let refused = content.complete_upload(&tenant(), id).await;
    assert!(
        matches!(refused, Err(ContentError::Corrupt(_))),
        "{refused:?}"
    );
    assert_nothing_stored(content, &sending).await;
    assert_no_upload(content, &sending).await;
    let again = content
        .begin_upload(&tenant(), &sending.digest, sending.size())
        .await
        .unwrap();
    assert_eq!(again, Begun::InProgress(sending.upload.clone()));
}

/// In progress, give up; abandoned, everything: the parts are dropped,
/// there is no upload to send to any more, giving up again changes nothing,
/// and beginning again starts from no parts.
pub async fn an_abandoned_upload_leaves_nothing(content: &dyn ContentStore) {
    let sending = sending(content).await;
    sending.send(content, 0).await.unwrap();
    content
        .abort_upload(&tenant(), &sending.upload.id)
        .await
        .unwrap();
    assert_nothing_stored(content, &sending).await;
    assert_no_upload(content, &sending).await;
    let far = SystemTime::now() + Duration::from_secs(1 << 32);
    assert_eq!(content.expire_uploads(&tenant(), far).await.unwrap(), 0);

    let again = content
        .begin_upload(&tenant(), &sending.digest, sending.size())
        .await
        .unwrap();
    assert_eq!(again, Begun::InProgress(sending.upload.clone()));
}

/// In progress, run out: an upload nobody has touched for longer than the
/// store keeps it is dropped like one given up; before that it is kept.
/// Running out is by the time handed in, not by a clock of the store's.
pub async fn an_upload_nobody_touches_runs_out(content: &dyn ContentStore) {
    let sending = sending(content).await;
    sending.send(content, 0).await.unwrap();
    let before = SystemTime::now() - Duration::from_secs(60);
    assert_eq!(content.expire_uploads(&tenant(), before).await.unwrap(), 0);
    assert_eq!(sending.received(content).await, [0]);

    let other = TenantId::try_from("tenant-b").unwrap();
    let far = SystemTime::now() + Duration::from_secs(1 << 32);
    assert_eq!(content.expire_uploads(&other, far).await.unwrap(), 0);
    assert_eq!(
        sending.received(content).await,
        [0],
        "another tenant's sweep"
    );

    assert_eq!(content.expire_uploads(&tenant(), far).await.unwrap(), 1);
    assert_nothing_stored(content, &sending).await;
    assert_no_upload(content, &sending).await;
    assert_eq!(content.expire_uploads(&tenant(), far).await.unwrap(), 0);
}

/// Completed, everything: beginning again says the bytes exist; completing
/// again changes nothing; a part and giving up are refused as completed;
/// and it does not run out. The bytes stay as they are throughout.
pub async fn a_completed_upload_stays_as_it_is(content: &dyn ContentStore) {
    let sending = sending(content).await;
    let id = &sending.upload.id;
    for part in 0..3 {
        sending.send(content, part).await.unwrap();
    }
    content.complete_upload(&tenant(), id).await.unwrap();

    let begun = content
        .begin_upload(&tenant(), &sending.digest, sending.size())
        .await;
    assert_eq!(begun.unwrap(), Begun::Exists);
    assert!(content.complete_upload(&tenant(), id).await.is_ok());
    let part = sending.send(content, 0).await;
    assert!(
        matches!(part, Err(ContentError::UploadCompleted)),
        "{part:?}"
    );
    let given_up = content.abort_upload(&tenant(), id).await;
    assert!(
        matches!(given_up, Err(ContentError::UploadCompleted)),
        "{given_up:?}"
    );
    let far = SystemTime::now() + Duration::from_secs(1 << 32);
    assert_eq!(content.expire_uploads(&tenant(), far).await.unwrap(), 0);
    assert!(content.verify(&tenant(), &sending.digest).await.is_ok());
}

/// A declared size over what the store takes is refused when the upload
/// is begun, naming the bound, and begins nothing.
pub async fn an_upload_over_the_bound_is_refused_at_the_start(content: &dyn ContentStore) {
    let digest = digest_of(BYTES);
    let huge = u64::MAX / 2;
    let refused = content.begin_upload(&tenant(), &digest, huge).await;
    let Err(ContentError::TooLarge { limit }) = refused else {
        panic!("an upload of {huge} bytes was begun: {refused:?}");
    };
    assert!(limit < huge);
    // One byte over the bound is over; the bound itself is not.
    let over = content.begin_upload(&tenant(), &digest, limit + 1).await;
    assert!(
        matches!(over, Err(ContentError::TooLarge { .. })),
        "{over:?}"
    );
    let at = content.begin_upload(&tenant(), &digest, limit).await;
    assert!(matches!(at, Ok(Begun::InProgress(_))), "{at:?}");
}

/// An object of no bytes has no parts: it completes as soon as it is begun.
pub async fn an_empty_object_completes_with_no_parts(content: &dyn ContentStore) {
    let empty = digest_of(b"");
    let Begun::InProgress(upload) = content.begin_upload(&tenant(), &empty, 0).await.unwrap()
    else {
        panic!("no bytes were stored yet");
    };
    assert_eq!(content.size(&tenant(), &empty).await.unwrap(), None);
    content
        .complete_upload(&tenant(), &upload.id)
        .await
        .unwrap();
    assert_eq!(content.size(&tenant(), &empty).await.unwrap(), Some(0));
}
