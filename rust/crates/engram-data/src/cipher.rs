//! Key material and the one way a key is wrapped by a master key.
//!
//! Two kinds of key live in this program. A [`ContentKey`] seals what one
//! item, one run of media bytes or the tenant itself writes. A [`MasterKey`]
//! wraps content keys, and comes from the deployment's master-key source
//! (see [`crate::ports::MasterKeys`]). Both are 32 bytes, cleared when they
//! are dropped, never printed and never serialized: the only way their
//! bytes leave this module is [`MasterKey::secret_bytes`], for the source
//! that keeps a master key in a file.
//!
//! Wrapping is AES-KW (RFC 3394) with AES-256: deterministic, no nonce, and
//! a wrapped key that was not wrapped by this master key fails to unwrap.
//! Sealing is AES-256-GCM under a content key, with a random 96-bit nonce
//! per sealed piece and the caller's associated data bound into the tag.

use aes_gcm::aead::inout::InOutBuf;
use aes_gcm::aead::{Aead, AeadInOut, Generate, Payload};
use aes_gcm::{Aes256Gcm, Key, KeyInit};
use aes_kw::KwAes256;
use sha2::Digest as _;
use zeroize::{Zeroize, Zeroizing};

/// The length of every key here.
pub const KEY_BYTES: usize = 32;

/// The length of a content key once it is wrapped.
pub const WRAPPED_BYTES: usize = KEY_BYTES + 8;

/// The length of the nonce each sealed piece carries.
pub const NONCE_BYTES: usize = 12;

/// A key that seals content. Cleared when dropped; it has no `Clone`, no
/// `Serialize`, and its `Debug` says only what it is.
pub struct ContentKey(Zeroizing<[u8; KEY_BYTES]>);

/// A key that wraps content keys. Cleared when dropped; it has no `Clone`,
/// no `Serialize`, and its `Debug` says only what it is.
pub struct MasterKey(Zeroizing<[u8; KEY_BYTES]>);

impl std::fmt::Debug for ContentKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ContentKey(32 bytes)")
    }
}

impl std::fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MasterKey(32 bytes)")
    }
}

/// 32 bytes from the operating system's random source.
fn random_key() -> Zeroizing<[u8; KEY_BYTES]> {
    let mut generated = Key::<Aes256Gcm>::generate();
    let mut bytes = Zeroizing::new([0u8; KEY_BYTES]);
    bytes.copy_from_slice(generated.as_slice());
    generated.as_mut_slice().zeroize();
    bytes
}

impl ContentKey {
    /// A new key from the operating system's random source.
    pub fn generate() -> Self {
        Self(random_key())
    }

    pub(crate) fn bytes(&self) -> &[u8; KEY_BYTES] {
        &self.0
    }

    /// A second copy, for a cache that keeps one: it is cleared when it is
    /// dropped, as this one is.
    pub(crate) fn copy(&self) -> Self {
        Self(Zeroizing::new(*self.0))
    }

    /// `plain` sealed under this key, with `bound` authenticated beside it:
    /// a fresh nonce and the ciphertext with its tag.
    pub fn seal(&self, plain: &[u8], bound: &[u8]) -> ([u8; NONCE_BYTES], Vec<u8>) {
        let fresh = aes_gcm::Nonce::<aes_gcm::aead::consts::U12>::generate();
        let mut nonce = [0u8; NONCE_BYTES];
        nonce.copy_from_slice(fresh.as_slice());
        self.seal_with(plain, bound, nonce)
    }

    /// `plain` sealed under this key with a nonce the caller chose, and
    /// `bound` authenticated beside it. The caller keeps every nonce it
    /// seals under this key distinct.
    pub fn seal_with(
        &self,
        plain: &[u8],
        bound: &[u8],
        nonce: [u8; NONCE_BYTES],
    ) -> ([u8; NONCE_BYTES], Vec<u8>) {
        let nonce = aes_gcm::Nonce::<aes_gcm::aead::consts::U12>::from(nonce);
        let sealed = Aes256Gcm::new(&(*self.0).into())
            .encrypt(
                &nonce,
                Payload {
                    msg: plain,
                    aad: bound,
                },
            )
            .expect("AES-GCM seals any message under 64 GiB");
        let mut kept = [0u8; NONCE_BYTES];
        kept.copy_from_slice(nonce.as_slice());
        (kept, sealed)
    }

    /// `plain` sealed under this key with a fresh nonce, in one buffer: the
    /// nonce followed by the ciphertext with its tag.
    pub fn seal_joined(&self, plain: &[u8], bound: &[u8]) -> Vec<u8> {
        let fresh = aes_gcm::Nonce::<aes_gcm::aead::consts::U12>::generate();
        let mut joined = Vec::with_capacity(NONCE_BYTES + plain.len() + 16);
        joined.extend_from_slice(fresh.as_slice());
        joined.extend_from_slice(plain);
        let tag = Aes256Gcm::new(&(*self.0).into())
            .encrypt_inout_detached(&fresh, bound, InOutBuf::from(&mut joined[NONCE_BYTES..]))
            .expect("AES-GCM seals any message under 64 GiB");
        joined.extend_from_slice(tag.as_slice());
        joined
    }

    /// A name derived from this key that reveals nothing of `label` to
    /// one who does not hold the key: HMAC-SHA256 (RFC 2104) with the key
    /// as the HMAC key, in lowercase hex.
    pub fn tag(&self, label: &[u8]) -> String {
        hmac_sha256(self.0.as_slice(), label)
    }

    /// What `sealed` holds, when this key sealed it under `nonce` with
    /// `bound` beside it.
    ///
    /// # Errors
    /// [`Unseal`] when any of the four differs from what was sealed: another
    /// key, another nonce, other associated data, or a changed byte.
    pub fn open(
        &self,
        nonce: &[u8; NONCE_BYTES],
        sealed: &[u8],
        bound: &[u8],
    ) -> Result<Vec<u8>, Unseal> {
        Aes256Gcm::new(&(*self.0).into())
            .decrypt(
                &(*nonce).into(),
                Payload {
                    msg: sealed,
                    aad: bound,
                },
            )
            .map_err(|_| Unseal)
    }
}

/// HMAC-SHA256 of `label` under `key`, in lowercase hex.
fn hmac_sha256(key: &[u8], label: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut padded = Zeroizing::new([0u8; BLOCK]);
    if key.len() > BLOCK {
        let hashed = sha2::Sha256::digest(key);
        padded[..hashed.len()].copy_from_slice(&hashed);
    } else {
        padded[..key.len()].copy_from_slice(key);
    }
    let mut inner = <sha2::Sha256 as sha2::Digest>::new();
    let mut pad = Zeroizing::new([0u8; BLOCK]);
    for (at, byte) in padded.iter().enumerate() {
        pad[at] = byte ^ 0x36;
    }
    inner.update(pad.as_slice());
    inner.update(label);
    let inner = inner.finalize();
    let mut outer = <sha2::Sha256 as sha2::Digest>::new();
    for (at, byte) in padded.iter().enumerate() {
        pad[at] = byte ^ 0x5c;
    }
    outer.update(pad.as_slice());
    outer.update(inner);
    format!("{:x}", outer.finalize())
}

impl MasterKey {
    /// A new key from the operating system's random source.
    pub fn generate() -> Self {
        Self(random_key())
    }

    /// The key a source kept, from its 32 bytes.
    ///
    /// # Errors
    /// The length the bytes have, when it is not 32.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, usize> {
        let array: [u8; KEY_BYTES] = bytes.try_into().map_err(|_| bytes.len())?;
        Ok(Self(Zeroizing::new(array)))
    }

    /// The key's bytes, for the source that keeps it in a file. Nothing else
    /// reads them.
    pub fn secret_bytes(&self) -> &[u8; KEY_BYTES] {
        &self.0
    }

    /// `key`, wrapped by this master key.
    pub fn wrap(&self, key: &ContentKey) -> Vec<u8> {
        let mut wrapped = vec![0u8; WRAPPED_BYTES];
        KwAes256::new(&(*self.0).into())
            .wrap_key(key.bytes(), &mut wrapped)
            .expect("a 32-byte key wraps into 40 bytes");
        wrapped
    }

    /// The content key `wrapped` holds, when this master key wrapped it.
    ///
    /// # Errors
    /// [`Unwrap`] when `wrapped` is not a key this master key wrapped: the
    /// wrong master key, a wrong length, or damaged bytes.
    pub fn unwrap(&self, wrapped: &[u8]) -> Result<ContentKey, Unwrap> {
        if wrapped.len() != WRAPPED_BYTES {
            return Err(Unwrap);
        }
        let mut key = Zeroizing::new([0u8; KEY_BYTES]);
        KwAes256::new(&(*self.0).into())
            .unwrap_key(wrapped, key.as_mut_slice())
            .map_err(|_| Unwrap)?;
        Ok(ContentKey(key))
    }
}

/// Wrapped bytes this master key did not wrap, or that were damaged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unwrap;

impl std::fmt::Display for Unwrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the wrapped key does not unwrap under this master key")
    }
}

impl std::error::Error for Unwrap {}

/// Sealed bytes that this key, this nonce and this associated data did not
/// seal, or that were changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unseal;

impl std::fmt::Display for Unseal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the sealed bytes do not open under this key")
    }
}

impl std::error::Error for Unseal {}

#[cfg(test)]
mod tests {
    use super::{ContentKey, MasterKey, Unseal, Unwrap, WRAPPED_BYTES, hmac_sha256};

    #[test]
    fn a_sealed_piece_opens_under_its_key_nonce_and_bound_only() {
        let key = ContentKey::generate();
        let (nonce, sealed) = key.seal(b"the plain words", b"bound");
        assert!(
            !sealed.windows(5).any(|window| window == b"plain"),
            "the words are not in the sealed bytes"
        );
        assert_eq!(
            key.open(&nonce, &sealed, b"bound"),
            Ok(b"the plain words".to_vec())
        );
        assert_eq!(
            key.open(&nonce, &sealed, b"other"),
            Err(Unseal),
            "other bound data"
        );
        let other = ContentKey::generate();
        assert_eq!(
            other.open(&nonce, &sealed, b"bound"),
            Err(Unseal),
            "another key"
        );
        let mut changed = sealed.clone();
        changed[0] ^= 1;
        assert_eq!(
            key.open(&nonce, &changed, b"bound"),
            Err(Unseal),
            "a changed byte"
        );
        let mut moved = nonce;
        moved[0] ^= 1;
        assert_eq!(
            key.open(&moved, &sealed, b"bound"),
            Err(Unseal),
            "another nonce"
        );
        let (again, _) = key.seal(b"the plain words", b"bound");
        assert_ne!(again, nonce, "each piece takes a fresh nonce");
    }

    #[test]
    fn a_wrapped_key_unwraps_under_its_master_only() {
        let master = MasterKey::generate();
        let other = MasterKey::generate();
        let key = ContentKey::generate();
        let wrapped = master.wrap(&key);
        assert_eq!(wrapped.len(), WRAPPED_BYTES, "AES-KW adds eight bytes");
        let back = master.unwrap(&wrapped).expect("its own master unwraps it");
        assert_eq!(back.bytes(), key.bytes(), "the key comes back as it was");
        assert!(other.unwrap(&wrapped).is_err(), "another master is refused");
        let mut damaged = wrapped.clone();
        damaged[3] ^= 1;
        assert!(
            master.unwrap(&damaged).is_err(),
            "a damaged byte is refused"
        );
        assert!(
            master.unwrap(&wrapped[..39]).is_err(),
            "a short key is refused"
        );
    }

    #[test]
    fn generated_keys_differ_and_never_print_their_bytes() {
        let first = ContentKey::generate();
        let second = ContentKey::generate();
        assert_ne!(first.bytes(), second.bytes(), "two keys are not the same");
        assert_eq!(
            format!("{first:?}"),
            "ContentKey(32 bytes)",
            "Debug says what it is"
        );
        let master = MasterKey::generate();
        assert_eq!(
            format!("{master:?}"),
            "MasterKey(32 bytes)",
            "Debug says what it is"
        );
    }

    #[test]
    fn a_master_key_is_restored_from_its_bytes_only() {
        let master = MasterKey::generate();
        let restored = MasterKey::from_bytes(master.secret_bytes()).expect("32 bytes restore");
        let key = ContentKey::generate();
        let wrapped = master.wrap(&key);
        assert!(
            restored.unwrap(&wrapped).is_ok(),
            "the restored key is the same key"
        );
        assert_eq!(
            MasterKey::from_bytes(&[0; 31]).err(),
            Some(31),
            "a wrong length is named"
        );
    }

    /// The examples of RFC 4231 that use SHA-256, with the key as written.
    #[test]
    fn a_tag_is_hmac_sha256_of_rfc_4231() {
        for (key, label, tag) in [
            (
                vec![0x0b_u8; 20],
                b"Hi There".as_slice(),
                "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
            ),
            (
                b"Jefe".to_vec(),
                b"what do ya want for nothing?".as_slice(),
                "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
            ),
            (
                (1..=25_u8).collect(),
                &[0xcd_u8; 50],
                "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b",
            ),
            (
                vec![0xaa_u8; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First".as_slice(),
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
        ] {
            assert_eq!(hmac_sha256(&key, label), tag);
        }
    }

    #[test]
    fn a_keyed_tag_names_a_label_for_the_key_alone() {
        let key = ContentKey::generate();
        let other = ContentKey::generate();
        let tag = key.tag(b"sha256:abc-12");
        assert_eq!(tag, key.tag(b"sha256:abc-12"), "the same name twice");
        assert_eq!(tag.len(), 64);
        assert!(!tag.contains("abc"));
        assert_ne!(tag, key.tag(b"sha256:abc-13"));
        assert_ne!(tag, other.tag(b"sha256:abc-12"));
        let (nonce, sealed) = key.seal_with(b"words", b"bound", [7u8; 12]);
        assert_eq!(nonce, [7u8; 12]);
        assert_eq!(key.open(&nonce, &sealed, b"bound"), Ok(b"words".to_vec()));
        assert_eq!(key.open(&nonce, &sealed, b"other"), Err(Unseal));
    }

    /// HMAC pads a key of exactly the block size as the key itself, and
    /// hashes only a longer one.
    #[test]
    fn a_key_longer_than_the_block_is_hashed_before_padding() {
        let at_block: Vec<u8> = vec![b'k'; 64];
        let past_block: Vec<u8> = vec![b'k'; 65];
        assert_eq!(
            hmac_sha256(&at_block, b"label"),
            "9b8b0451a127854a0850d0f9e530936dd1be01f5e22276a7952743ac3ed19f5a"
        );
        assert_eq!(
            hmac_sha256(&past_block, b"label"),
            "747405417908a5124736919a6c91613c30d7c59ceef957aa2f56172e3746d718"
        );
    }

    #[test]
    fn the_unwrap_failures_say_what_did_not_open() {
        assert_eq!(
            Unwrap.to_string(),
            "the wrapped key does not unwrap under this master key"
        );
        assert_eq!(
            Unseal.to_string(),
            "the sealed bytes do not open under this key"
        );
    }
}
