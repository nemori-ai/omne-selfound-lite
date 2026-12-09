//! Commit coordination, current state and the read face.
//!
//! Every port takes the tenant first: there is no tenant-less read or write.
//! The kernel decides; this crate owns order and durability.

pub mod commit;
pub mod current;
pub mod describe;
pub mod lineage;
pub mod locate;
pub mod offset;
pub mod passage;
pub mod ports;
pub mod project;
pub mod read;
pub mod record;
pub mod seal;
pub mod search;

pub use commit::{Committer, IdSource, UuidIds};
pub use current::{
    Change, CurrentState, ItemHistory, ItemKind, ItemRef, StoredItem, StoredMedia, StoredReceipt,
    VersionRow, load,
};
pub use locate::{Address, Located, locate};
pub use passage::{MAX_PASSAGE_BYTES, Passage, passages};
pub use ports::{
    Candidate, CandidatePage, Fingerprint, IndexError, IndexMark, IndexOp, KeywordIndex,
    KeywordQuery, LoadError, LogError, LogStore, PassageDoc, StateError, StateStore, WriteLock,
};
pub use project::{PROJECT_BATCH, Projector, Readiness, readiness};
pub use read::{
    ReadError, Source, list_items, list_versions, past_value, read_media_range, read_text,
    read_text_range, stat_media,
};
pub use record::{CanonicalEnvelope, CanonicalPayload, LogRecord, RecordedEffect, RecordedValue};
pub use seal::{SealError, SealedRecord, seal};
pub use search::{
    KeywordRequest, LiteralQuery, MAX_BACKFILL_ROUNDS, search_keyword, search_literal,
};
