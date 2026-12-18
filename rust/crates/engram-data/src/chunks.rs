//! Media bytes sealed in chunks, so that a range is read by opening only
//! the chunks it touches.
//!
//! One run of bytes is stored as a header and its chunks. The header is the
//! format's four bytes, which name the algorithm, and seven random bytes
//! that begin every chunk's nonce. Each chunk is [`CHUNK_BYTES`] of the
//! plain bytes -- the last one what remains, and an empty run one empty
//! chunk -- sealed with AES-256-GCM under the run's own key. A chunk's
//! nonce is the seven bytes, its number and whether it is the last
//! (the STREAM construction), and its associated data binds the format,
//! the tenant, the run's name, the digest of the whole and its length. So a
//! changed byte, a chunk moved to another place, a run cut short or a chunk
//! taken from another run fails when that chunk is opened, by name.

use engram_contract::{Digest, TenantId};

use crate::cipher::{ContentKey, NONCE_BYTES};
use crate::ports::BlobId;

/// How many plain bytes a chunk holds; the last chunk holds what remains.
pub const CHUNK_BYTES: u64 = 64 * 1024;

/// What a chunk adds to the bytes it seals: its tag.
pub const TAG_BYTES: u64 = 16;

/// The format, which names the algorithm: AES-256-GCM over 64 KiB chunks.
pub(crate) const FORMAT: [u8; 4] = *b"EMB1";

/// The random bytes every nonce of one run begins with.
const PREFIX_BYTES: usize = 7;

/// The header before the first chunk: the format and the prefix.
pub const HEADER_BYTES: u64 = 4 + 7;

/// Why sealed media bytes do not give back what was sealed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChunkError {
    /// The stored bytes are not the ones sealed: the header, or the chunk
    /// named.
    Corrupt(String),
}

impl std::fmt::Display for ChunkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corrupt(detail) => f.write_str(detail),
        }
    }
}

/// What every chunk of one run is bound to: whose it is, its name, and
/// the whole it is part of.
#[derive(Clone, Copy, Debug)]
pub struct Binding<'a> {
    pub tenant: &'a TenantId,
    pub blob: &'a BlobId,
    pub digest: &'a Digest,
    pub size: u64,
}

impl Binding<'_> {
    fn bound(&self) -> Vec<u8> {
        format!(
            "{}|{}|{}|{}|{}",
            String::from_utf8_lossy(&FORMAT),
            self.tenant.as_str(),
            self.blob.as_str(),
            self.digest.as_str(),
            self.size
        )
        .into_bytes()
    }

    /// How many chunks the run has: one at least.
    pub fn chunks(&self) -> u64 {
        self.size.div_ceil(CHUNK_BYTES).max(1)
    }

    /// How many bytes the run takes as it is stored.
    pub fn stored_len(&self) -> u64 {
        HEADER_BYTES + self.size + self.chunks() * TAG_BYTES
    }
}

/// Whether a chunk is the last of its run: the last one holds the tail of
/// the plain bytes and is marked so in its nonce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Middle,
    Last,
}

impl End {
    fn mark(self) -> u8 {
        match self {
            Self::Middle => 0,
            Self::Last => 1,
        }
    }
}

fn nonce(prefix: [u8; PREFIX_BYTES], chunk: u64, end: End) -> [u8; NONCE_BYTES] {
    let number = u32::try_from(chunk).expect("a run has fewer than 2^32 chunks");
    let mut nonce = [0u8; NONCE_BYTES];
    nonce[..PREFIX_BYTES].copy_from_slice(&prefix);
    nonce[PREFIX_BYTES..NONCE_BYTES - 1].copy_from_slice(&number.to_be_bytes());
    nonce[NONCE_BYTES - 1] = end.mark();
    nonce
}

/// Seals a run's plain bytes as they arrive, chunk by chunk.
pub struct Sealer<'k> {
    key: &'k ContentKey,
    prefix: [u8; PREFIX_BYTES],
    bound: Vec<u8>,
    chunks: u64,
    size: u64,
    /// Plain bytes of the chunk not yet full.
    pending: Vec<u8>,
    /// The chunks sealed so far.
    sealed: u64,
    /// The plain bytes taken so far.
    taken: u64,
}

impl std::fmt::Debug for Sealer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sealer")
            .field("sealed", &self.sealed)
            .field("taken", &self.taken)
            .finish_non_exhaustive()
    }
}

impl<'k> Sealer<'k> {
    /// A sealer for the run `binding` describes, and the header its stored
    /// bytes begin with.
    pub fn new(key: &'k ContentKey, binding: Binding<'_>) -> (Self, Vec<u8>) {
        let random = key.seal(&[], b"prefix").0;
        let mut prefix = [0u8; PREFIX_BYTES];
        prefix.copy_from_slice(&random[..PREFIX_BYTES]);
        let mut header = FORMAT.to_vec();
        header.extend_from_slice(&prefix);
        let sealer = Self {
            key,
            prefix,
            bound: binding.bound(),
            chunks: binding.chunks(),
            size: binding.size,
            pending: Vec::new(),
            sealed: 0,
            taken: 0,
        };
        (sealer, header)
    }

    /// Take the next plain bytes; the chunks they fill, sealed.
    ///
    /// # Errors
    /// [`ChunkError::Corrupt`] when the bytes run past the run's length.
    pub fn push(&mut self, plain: &[u8]) -> Result<Vec<u8>, ChunkError> {
        self.taken += crate::offset::wire(plain.len());
        if self.taken > self.size {
            return Err(ChunkError::Corrupt(format!(
                "the bytes run past the {} declared",
                self.size
            )));
        }
        let mut out = Vec::new();
        let full = usize::try_from(CHUNK_BYTES).expect("a chunk fits in memory");
        let mut rest = plain;
        while !rest.is_empty() {
            let room = full - self.pending.len();
            let (now, later) = rest.split_at(room.min(rest.len()));
            self.pending.extend_from_slice(now);
            rest = later;
            if self.pending.len() == full && self.sealed + 1 < self.chunks {
                self.seal_pending(&mut out);
            }
        }
        Ok(out)
    }

    /// The last chunk, sealed, once every byte has been taken.
    ///
    /// # Errors
    /// [`ChunkError::Corrupt`] when fewer bytes came than the run's length.
    pub fn finish(mut self) -> Result<Vec<u8>, ChunkError> {
        if self.taken != self.size {
            return Err(ChunkError::Corrupt(format!(
                "{} bytes came of the {} declared",
                self.taken, self.size
            )));
        }
        let mut out = Vec::new();
        self.seal_pending(&mut out);
        Ok(out)
    }

    fn seal_pending(&mut self, out: &mut Vec<u8>) {
        let last = self.sealed + 1 == self.chunks;
        let (_, sealed) = self.key.seal_with(
            &self.pending,
            &self.bound,
            nonce(
                self.prefix,
                self.sealed,
                if last { End::Last } else { End::Middle },
            ),
        );
        out.extend_from_slice(&sealed);
        self.pending.clear();
        self.sealed += 1;
    }
}

/// The stored bytes a read of plain bytes `start..=end` needs: the chunks
/// from `first` on, `len` bytes at `offset` from the start of the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub first: u64,
    pub offset: u64,
    pub len: u64,
}

/// Where the chunks holding plain bytes `start..=end` of the run are stored.
/// `start <= end < size`.
pub fn span(binding: Binding<'_>, start: u64, end: u64) -> Span {
    let first = start / CHUNK_BYTES;
    let last = end / CHUNK_BYTES;
    let offset = HEADER_BYTES + first * (CHUNK_BYTES + TAG_BYTES);
    let end_of_last = if last + 1 == binding.chunks() {
        binding.stored_len()
    } else {
        HEADER_BYTES + (last + 1) * (CHUNK_BYTES + TAG_BYTES)
    };
    Span {
        first,
        offset,
        len: end_of_last - offset,
    }
}

/// Opens the chunks of one stored run, given its header.
pub struct Opener<'k> {
    key: &'k ContentKey,
    prefix: [u8; PREFIX_BYTES],
    bound: Vec<u8>,
    chunks: u64,
    size: u64,
}

impl std::fmt::Debug for Opener<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opener")
            .field("chunks", &self.chunks)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl<'k> Opener<'k> {
    /// An opener for the run `binding` describes, whose stored bytes begin
    /// with `header`.
    ///
    /// # Errors
    /// [`ChunkError::Corrupt`] for a header of another format or length.
    pub fn new(
        key: &'k ContentKey,
        binding: Binding<'_>,
        header: &[u8],
    ) -> Result<Self, ChunkError> {
        let Some((format, prefix)) = header.split_first_chunk::<4>() else {
            return Err(ChunkError::Corrupt("the header is cut short".to_owned()));
        };
        if *format != FORMAT {
            return Err(ChunkError::Corrupt(
                "the header names a format this program does not read".to_owned(),
            ));
        }
        let prefix = prefix
            .try_into()
            .map_err(|_| ChunkError::Corrupt("the header is cut short".to_owned()))?;
        Ok(Self {
            key,
            prefix,
            bound: binding.bound(),
            chunks: binding.chunks(),
            size: binding.size,
        })
    }

    /// How many plain bytes chunk `chunk` holds.
    fn plain_len(&self, chunk: u64) -> u64 {
        if chunk + 1 == self.chunks {
            self.size - chunk * CHUNK_BYTES
        } else {
            CHUNK_BYTES
        }
    }

    /// The plain bytes of chunk `chunk`, from its stored bytes.
    ///
    /// # Errors
    /// [`ChunkError::Corrupt`] when the stored bytes are not that chunk as
    /// it was sealed.
    pub fn open(&self, chunk: u64, stored: &[u8]) -> Result<Vec<u8>, ChunkError> {
        let want = self.plain_len(chunk) + TAG_BYTES;
        if chunk >= self.chunks || crate::offset::wire(stored.len()) != want {
            return Err(ChunkError::Corrupt(format!("chunk {chunk} is cut short")));
        }
        self.key
            .open(
                &nonce(
                    self.prefix,
                    chunk,
                    if chunk + 1 == self.chunks {
                        End::Last
                    } else {
                        End::Middle
                    },
                ),
                stored,
                &self.bound,
            )
            .map_err(|_| ChunkError::Corrupt(format!("chunk {chunk} does not open")))
    }

    /// Plain bytes `start..=end` from `stored`, the chunks [`span`] names
    /// for that range. Each chunk is opened and checked.
    ///
    /// # Errors
    /// As [`Opener::open`], naming the first chunk that fails, or stored
    /// bytes longer than the chunks take.
    pub fn range(&self, stored: &[u8], start: u64, end: u64) -> Result<Vec<u8>, ChunkError> {
        let first = start / CHUNK_BYTES;
        let mut plain = Vec::new();
        let mut rest = stored;
        for chunk in first..=end / CHUNK_BYTES {
            let len =
                usize::try_from(self.plain_len(chunk) + TAG_BYTES).expect("a chunk fits in memory");
            let (this, later) = rest.split_at(len.min(rest.len()));
            plain.extend(self.open(chunk, this)?);
            rest = later;
        }
        if !rest.is_empty() {
            return Err(ChunkError::Corrupt(format!(
                "{} stored bytes follow the chunks asked for",
                rest.len()
            )));
        }
        let skip = usize::try_from(start - first * CHUNK_BYTES).expect("a range fits in memory");
        let len = usize::try_from(end - start + 1).expect("a range fits in memory");
        Ok(plain[skip..skip + len].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::{Binding, CHUNK_BYTES, ChunkError, HEADER_BYTES, Opener, Sealer, TAG_BYTES, span};
    use crate::cipher::ContentKey;
    use crate::offset::wire;
    use crate::ports::BlobId;
    use engram_contract::{Digest, TenantId};

    fn tenant() -> TenantId {
        TenantId::try_from("tenant-a").expect("a tenant id")
    }

    fn digest(pair: &str) -> Digest {
        Digest::try_from(format!("sha256:{}", pair.repeat(32))).expect("a digest")
    }

    fn plain(size: u64) -> Vec<u8> {
        (0..size)
            .map(|at| u8::try_from(at % 251).expect("under 251"))
            .collect()
    }

    fn at(offset: u64) -> usize {
        usize::try_from(offset).expect("small")
    }

    /// The run of `size` bytes sealed, its plain bytes given `cut` at a time.
    fn sealed(key: &ContentKey, binding: Binding<'_>, cut: usize) -> Vec<u8> {
        let (mut sealer, mut stored) = Sealer::new(key, binding);
        assert_eq!(wire(stored.len()), HEADER_BYTES);
        for piece in plain(binding.size).chunks(cut) {
            stored.extend(sealer.push(piece).expect("within the size"));
        }
        stored.extend(sealer.finish().expect("every byte"));
        assert_eq!(wire(stored.len()), binding.stored_len());
        stored
    }

    /// Plain bytes `start..=end` read as a reader reads them: the header,
    /// then the span of chunks.
    fn read(
        key: &ContentKey,
        binding: Binding<'_>,
        stored: &[u8],
        start: u64,
        end: u64,
    ) -> Result<Vec<u8>, ChunkError> {
        let opener = Opener::new(key, binding, &stored[..at(HEADER_BYTES)])?;
        let span = span(binding, start, end);
        let bytes = stored
            .get(at(span.offset)..at(span.offset + span.len))
            .unwrap_or(&stored[at(span.offset).min(stored.len())..]);
        opener.range(bytes, start, end)
    }

    #[test]
    fn any_cut_and_any_range_give_the_bytes_back() {
        let key = ContentKey::generate();
        let blob = BlobId::new("b1").expect("a name");
        let digest = digest("ab");
        let tenant = tenant();
        for size in [
            1,
            17,
            CHUNK_BYTES - 1,
            CHUNK_BYTES,
            CHUNK_BYTES + 1,
            2 * CHUNK_BYTES,
            2 * CHUNK_BYTES + 5,
        ] {
            let binding = Binding {
                tenant: &tenant,
                blob: &blob,
                digest: &digest,
                size,
            };
            let whole = plain(size);
            for cut in [1, 1000, 65_536, 70_000] {
                if cut == 1 && size > CHUNK_BYTES {
                    continue;
                }
                let stored = sealed(&key, binding, cut);
                let ends = [
                    0,
                    1,
                    size / 2,
                    CHUNK_BYTES - 1,
                    CHUNK_BYTES,
                    size.saturating_sub(2),
                    size - 1,
                ];
                for start in ends {
                    for end in ends {
                        if start > end || end >= size {
                            continue;
                        }
                        assert_eq!(
                            read(&key, binding, &stored, start, end),
                            Ok(whole[at(start)..=at(end)].to_vec()),
                            "size {size}, cut {cut}, {start}..={end}"
                        );
                    }
                }
            }
        }
    }

    /// Every chunk of a whole stored run, opened in order.
    fn open_all(
        key: &ContentKey,
        binding: Binding<'_>,
        stored: &[u8],
        mut each: impl FnMut(&[u8]),
    ) -> Result<(), ChunkError> {
        let opener = Opener::new(key, binding, &stored[..at(HEADER_BYTES)])?;
        let mut rest = &stored[at(HEADER_BYTES)..];
        for chunk in 0..binding.chunks() {
            let len = at(opener.plain_len(chunk) + TAG_BYTES).min(rest.len());
            let (this, later) = rest.split_at(len);
            each(&opener.open(chunk, this)?);
            rest = later;
        }
        if rest.is_empty() {
            Ok(())
        } else {
            Err(ChunkError::Corrupt("bytes after the last chunk".to_owned()))
        }
    }

    #[test]
    fn an_empty_run_is_one_empty_last_chunk() {
        let key = ContentKey::generate();
        let blob = BlobId::new("b1").expect("a name");
        let binding = Binding {
            tenant: &tenant(),
            blob: &blob,
            digest: &digest("ab"),
            size: 0,
        };
        let stored = sealed(&key, binding, 10);
        assert_eq!(wire(stored.len()), HEADER_BYTES + TAG_BYTES);
        let mut seen = Vec::new();
        open_all(&key, binding, &stored, |chunk| seen.push(chunk.len())).expect("it opens");
        assert_eq!(seen, [0]);
    }

    #[test]
    fn opening_the_whole_run_gives_every_chunk_in_order() {
        let key = ContentKey::generate();
        let blob = BlobId::new("b1").expect("a name");
        let size = 2 * CHUNK_BYTES + 7;
        let binding = Binding {
            tenant: &tenant(),
            blob: &blob,
            digest: &digest("ab"),
            size,
        };
        let stored = sealed(&key, binding, 5000);
        let mut whole = Vec::new();
        open_all(&key, binding, &stored, |chunk| {
            whole.extend_from_slice(chunk);
        })
        .expect("it opens");
        assert_eq!(whole, plain(size));
        let mut longer = stored.clone();
        longer.push(0);
        assert!(
            open_all(&key, binding, &longer, |_| ()).is_err(),
            "a byte too many"
        );
        assert!(
            open_all(&key, binding, &stored[..stored.len() - 1], |_| ()).is_err(),
            "one too few"
        );
    }

    #[test]
    fn a_changed_byte_a_cut_end_or_swapped_chunks_do_not_open() {
        let key = ContentKey::generate();
        let blob = BlobId::new("b1").expect("a name");
        let digest = digest("ab");
        let tenant = tenant();
        let size = 2 * CHUNK_BYTES + 100;
        let binding = Binding {
            tenant: &tenant,
            blob: &blob,
            digest: &digest,
            size,
        };
        let stored = sealed(&key, binding, 1000);
        let width = at(CHUNK_BYTES + TAG_BYTES);
        let second = at(HEADER_BYTES) + width;

        let mut changed = stored.clone();
        changed[second + 10] ^= 1;
        assert!(
            read(&key, binding, &changed, 0, 10).is_ok(),
            "the first chunk is whole"
        );
        assert_eq!(
            read(&key, binding, &changed, CHUNK_BYTES, CHUNK_BYTES + 10),
            Err(ChunkError::Corrupt("chunk 1 does not open".to_owned()))
        );

        let cut = &stored[..stored.len() - 50];
        assert_eq!(
            read(&key, binding, cut, 2 * CHUNK_BYTES, size - 1),
            Err(ChunkError::Corrupt("chunk 2 is cut short".to_owned()))
        );

        let mut swapped = stored.clone();
        let (front, back) = swapped.split_at_mut(second);
        front[at(HEADER_BYTES)..].swap_with_slice(&mut back[..width]);
        assert_eq!(
            read(&key, binding, &swapped, 0, 10),
            Err(ChunkError::Corrupt("chunk 0 does not open".to_owned()))
        );

        // The last chunk read as one that is not: the run said to be longer.
        let other_digest = digest_value("cd");
        let other_tenant = TenantId::try_from("tenant-b").expect("a tenant id");
        let other_blob = BlobId::new("b2").expect("a name");
        for other in [
            Binding {
                blob: &other_blob,
                ..binding
            },
            Binding {
                digest: &other_digest,
                ..binding
            },
            Binding {
                tenant: &other_tenant,
                ..binding
            },
            Binding {
                size: size + CHUNK_BYTES,
                ..binding
            },
        ] {
            assert!(
                matches!(
                    read(&key, other, &stored, 0, 10),
                    Err(ChunkError::Corrupt(_))
                ),
                "{other:?}"
            );
        }
        assert!(read(&ContentKey::generate(), binding, &stored, 0, 10).is_err());

        let mut wrong = stored;
        wrong[0] = b'X';
        assert_eq!(
            read(&key, binding, &wrong, 0, 10),
            Err(ChunkError::Corrupt(
                "the header names a format this program does not read".to_owned()
            ))
        );
    }

    fn digest_value(pair: &str) -> Digest {
        digest(pair)
    }

    #[test]
    fn a_sealer_refuses_more_or_fewer_bytes_than_declared() {
        let key = ContentKey::generate();
        let blob = BlobId::new("b1").expect("a name");
        let binding = Binding {
            tenant: &tenant(),
            blob: &blob,
            digest: &digest("ab"),
            size: 10,
        };
        let (mut sealer, _) = Sealer::new(&key, binding);
        assert!(matches!(
            sealer.push(&[0u8; 11]),
            Err(ChunkError::Corrupt(_))
        ));
        let (mut sealer, _) = Sealer::new(&key, binding);
        sealer.push(&[0u8; 4]).expect("within the size");
        assert!(matches!(sealer.finish(), Err(ChunkError::Corrupt(_))));
    }

    /// The stored format is fixed: a changed chunk size or nonce byte would
    /// produce bytes an existing reader cannot open.
    #[test]
    fn the_chunk_format_and_nonce_bytes_are_fixed() {
        use super::{End, nonce};
        assert_eq!(CHUNK_BYTES, 65_536);
        assert_eq!(TAG_BYTES, 16);
        assert_eq!(HEADER_BYTES, 11);
        let prefix = [1, 2, 3, 4, 5, 6, 7];
        assert_eq!(
            nonce(prefix, 3, End::Middle),
            [1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 3, 0]
        );
        assert_eq!(
            nonce(prefix, 3, End::Last),
            [1, 2, 3, 4, 5, 6, 7, 0, 0, 0, 3, 1]
        );
    }

    #[test]
    fn errors_and_streams_say_what_they_are() {
        assert_eq!(
            ChunkError::Corrupt("the tag at chunk 2 does not match".to_owned()).to_string(),
            "the tag at chunk 2 does not match"
        );
        let key = ContentKey::generate();
        let tenant = tenant();
        let blob = BlobId::new("b1").expect("a name");
        let binding = Binding {
            tenant: &tenant,
            blob: &blob,
            digest: &digest("ab"),
            size: 10,
        };
        let (sealer, stored) = Sealer::new(&key, binding);
        let shown = format!("{sealer:?}");
        assert!(
            shown.contains("Sealer") && shown.contains("taken"),
            "{shown}"
        );
        let opener =
            Opener::new(&key, binding, &stored[..at(HEADER_BYTES)]).expect("the header opens");
        let shown = format!("{opener:?}");
        assert!(
            shown.contains("Opener") && shown.contains("chunks") && shown.contains("size"),
            "{shown}"
        );
    }
}
