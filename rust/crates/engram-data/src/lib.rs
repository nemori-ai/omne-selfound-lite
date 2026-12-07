//! Commit coordination, current state and the read face.
//!
//! Every port takes the tenant first: there is no tenant-less read or write.
//! The kernel decides; this crate owns order and durability.

pub mod commit;
pub mod current;
pub mod passage;
pub mod ports;
pub mod read;
pub mod record;
pub mod search;

pub use commit::{Committer, IdSource, UuidIds};
pub use current::{CurrentState, ItemKind, ItemRef, StoredItem, StoredMedia, StoredReceipt, load};
pub use passage::{MAX_PASSAGE_BYTES, Passage, passages};
pub use ports::{Fingerprint, LoadError, LogError, LogStore, StateError, StateStore, WriteLock};
pub use read::{ReadError, list_items, read_media_range, read_text, read_text_range, stat_media};
pub use record::{CanonicalEnvelope, CanonicalPayload, LogRecord, RecordedEffect, RecordedValue};
pub use search::{LiteralQuery, search_literal};
