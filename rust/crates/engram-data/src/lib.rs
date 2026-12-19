//! Commit coordination, the fold into current state and the read face.
//!
//! Every port takes the tenant first: there is no tenant-less read or write.
//! The kernel decides; this crate owns order and durability.

pub mod authorize;
pub mod backup;
pub mod bucket;
pub mod changes;
pub mod chunks;
pub mod cipher;
pub mod commit;
pub mod composition;
#[cfg(debug_assertions)]
mod crash;
pub mod describe;
pub mod domain;
pub mod fold;
pub mod graph;
pub mod keyring;
pub mod keys;
pub mod lineage;
pub mod locate;
pub mod media;
pub mod model;
pub mod offset;
pub mod overlay;
pub mod passage;
pub mod place;
pub mod ports;
pub mod project;
pub mod read;
pub mod reclaim;
pub mod record;
pub mod revision;
pub mod scope;
pub mod seal;
pub mod search;
pub mod state;
pub mod structure;
pub mod walk;
pub mod writer;

pub use commit::{Answer, IdSource, Landed, UuidIds};
pub use fold::{FoldError, catch_up, fold};
pub use locate::{Address, Located, locate};
pub use overlay::Overlay;
pub use passage::{MAX_PASSAGE_BYTES, Passage, passages};
pub use ports::{
    Candidate, CandidatePage, Fingerprint, IndexError, IndexMark, IndexOp, KeywordIndex,
    KeywordQuery, LoadError, LogError, LogStore, PassageDoc, Seen, StateError, StateStore,
    StateView, Write,
};
pub use project::{PROJECT_BATCH, Projector, Readiness, readiness};
pub use read::{
    ReadError, Source, list_items, list_versions, past_value, read_media_range, read_text,
    read_text_range, stat_media,
};
pub use record::{CanonicalEnvelope, LogRecord, RecordedEffect, RecordedValue};
pub use seal::{SealError, SealedRecord, seal};
pub use search::{
    KeywordRequest, LiteralQuery, MAX_BACKFILL_ROUNDS, search_keyword, search_literal,
};
pub use state::{Change, ItemEntry, ItemKind, PathEntry, StoredMedia, VersionRow};
pub use writer::{StartError, Stores, Writer, WriterLimits};
